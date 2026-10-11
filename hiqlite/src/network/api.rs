use crate::Node;
use crate::app_state::RaftType;
use crate::helpers::{deserialize, get_raft_metrics};
use crate::network::handshake::HandshakeSecret;
use crate::network::{AppStateExt, Error, serialize_network, validate_secret};
use axum::extract::Path;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use chrono::Utc;
use fastwebsockets::{FragmentCollectorRead, Frame, OpCode, Payload, upgrade};
use openraft::{ServerState, StoredMembership};
use serde::{Deserialize, Serialize};
use std::fmt::Debug;
use std::ops::{Deref, Sub};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::{task, time};
use tracing::{debug, error, info, warn};

#[cfg(feature = "cache")]
use crate::store::state_machine::memory::{
    kv_handler::CacheRequestHandler,
    state_machine::{CacheRequest, CacheResponse},
};

#[cfg(feature = "dlock")]
use crate::store::state_machine::memory::dlock_handler::{
    LockAwaitPayload, LockRequest, LockState,
};

#[cfg(feature = "sqlite")]
use crate::{
    migration::Migration,
    query::{query_consistent_local, query_owned_local, rows::RowOwned},
    store::state_machine::sqlite::state_machine::{Query, QueryWrite},
};

#[cfg(feature = "listen_notify")]
use crate::store::state_machine::memory::notify_handler::NotifyRequest;
#[cfg(feature = "listen_notify")]
use axum::response::sse;
#[cfg(feature = "listen_notify")]
use futures_util::stream::Stream;

pub async fn health(state: AppStateExt) -> Result<(), Error> {
    #[cfg(all(not(feature = "sqlite"), not(feature = "cache")))]
    panic!("neither `sqlite` nor `cache` feature enabled");

    #[cfg(any(feature = "sqlite", feature = "cache"))]
    {
        // A terminal failure is not something a retry three seconds later resolves.
        state.lifecycle.ensure_available()?;
        #[cfg(feature = "cache")]
        state.raft_cache.ensure_cache_compatible()?;
        // `037`: before the grace period below, which answers healthy unconditionally. A node
        // that has not applied the log it started with is up, and says so, but is not healthy.
        state.ensure_recovered()?;

        if check_health(&state).await.is_err() {
            // after at least 3 seconds, we should have a new leader
            time::sleep(Duration::from_secs(3)).await;
            check_health(&state).await?;
        }
    }

    Ok(())
}

#[cfg(any(feature = "sqlite", feature = "cache"))]
async fn check_health(state: &AppStateExt) -> Result<(), Error> {
    if Utc::now().sub(state.app_start).num_seconds() < state.health_check_delay_secs as i64 {
        info!("Early health check within the HQL_HEALTH_CHECK_DELAY timeframe - returning true");
        return Ok(());
    }

    #[cfg(feature = "sqlite")]
    {
        let metrics = state.raft_db.raft.metrics().borrow().clone();
        metrics.running_state?;
        if metrics.current_leader.is_none() {
            return Err(Error::LeaderChange(
                "The leader voting process has not finished yet for Raft DB".into(),
            ));
        }
    }
    #[cfg(feature = "cache")]
    {
        let metrics = state.raft_cache.raft.metrics().borrow().clone();
        metrics.running_state?;
        if metrics.current_leader.is_none() {
            return Err(Error::LeaderChange(
                "The leader voting process has not finished yet Raft Cache".into(),
            ));
        }
    }

    Ok(())
}

#[tracing::instrument(skip_all)]
pub async fn ready(state: AppStateExt) -> Result<(), Error> {
    #[cfg(all(not(feature = "sqlite"), not(feature = "cache")))]
    panic!("neither `sqlite` nor `cache` feature enabled");

    // First, and before any Raft metric is consulted. A node whose WAL writer has ended or
    // whose listener has stopped serving is not ready whatever its Raft state says, and
    // answering on the strength of Raft metrics alone is what let a failed node keep looking
    // healthy.
    state.lifecycle.ensure_available()?;
    #[cfg(feature = "cache")]
    state.raft_cache.ensure_cache_compatible()?;

    if state.is_shutting_down.load(Ordering::Relaxed) {
        return Err(Error::Error("Node is shutting down".into()));
    }
    // `034` B-4: not ready while a restore it applied is being finished.
    #[cfg(all(feature = "backup", feature = "sqlite"))]
    crate::app_state::ensure_not_restoring(&state.restore_hold)?;

    // `037`: ready means able to serve, and a node still applying the log it started with is not.
    state.ensure_recovered()?;

    let secs_since_start = Utc::now().sub(state.app_start).num_seconds();

    #[cfg(feature = "sqlite")]
    {
        if !state.raft_db.is_startup_finished.load(Ordering::Relaxed) {
            warn!("Node is still starting up (sqlite)");
            return Err(Error::Error("Node is still starting up (sqlite)".into()));
        }

        // to avoid a chicken-and-egg problem, a pristine node 1 should always return ready
        let is_pristine_node_1 =
            state.id == 1 && !state.raft_db.raft.is_initialized().await? && secs_since_start > 10;

        if !is_pristine_node_1 {
            if state.raft_db.is_raft_stopped.load(Ordering::Relaxed) {
                warn!("sqlite raft is not running");
                return Err(Error::Error("sqlite raft is not running".into()));
            }

            let metrics = get_raft_metrics(&state, &RaftType::Sqlite).await;
            ensure_ready_member(
                state.id,
                state.learner_only,
                metrics.state,
                &metrics.membership_config,
                "sqlite",
            )?;

            if metrics.current_leader.is_none() && (state.id != 1 || secs_since_start < 10) {
                warn!("sqlite raft leader vote in progress - secs_since_start: {secs_since_start}");
                return Err(Error::Error("sqlite raft leader vote in progress".into()));
            }
        }
    }

    #[cfg(feature = "cache")]
    {
        if !state.raft_cache.is_startup_finished.load(Ordering::Relaxed) {
            warn!("Node is still starting up (cache)");
            return Err(Error::Error("Node is still starting up (cache)".into()));
        }

        let is_pristine_node_1 = state.id == 1
            && !state.raft_cache.raft.is_initialized().await?
            && secs_since_start > 10;

        if !is_pristine_node_1 {
            if state.raft_cache.is_raft_stopped.load(Ordering::Relaxed) {
                warn!("cache raft is not running");
                return Err(Error::Error("cache raft is not running".into()));
            }

            let metrics = get_raft_metrics(&state, &RaftType::Cache).await;
            ensure_ready_member(
                state.id,
                state.learner_only,
                metrics.state,
                &metrics.membership_config,
                "cache",
            )?;

            if metrics.current_leader.is_none() && (state.id != 1 || secs_since_start < 10) {
                warn!("cache raft leader vote in progress");
                return Err(Error::Error(
                    "cache raft leader vote in progress - secs_since_start: {secs_since_start}"
                        .into(),
                ));
            }
        }
    }

    Ok(())
}

fn ensure_ready_member(
    id: u64,
    learner_only: bool,
    state: ServerState,
    membership_config: &StoredMembership<u64, Node>,
    raft_label: &'static str,
) -> Result<(), Error> {
    if state == ServerState::Shutdown {
        warn!("not yet a ready member of the {raft_label} raft");
        return Err(Error::Error(
            format!("not yet a ready member of the {raft_label} raft").into(),
        ));
    }

    if state != ServerState::Learner && membership_config.voter_ids().any(|voter_id| voter_id == id)
    {
        return Ok(());
    }

    if learner_only
        && state == ServerState::Learner
        && membership_config
            .nodes()
            .any(|(member_id, _)| *member_id == id)
    {
        return Ok(());
    }

    warn!("not yet a ready member of the {raft_label} raft");
    Err(Error::Error(
        format!("not yet a ready member of the {raft_label} raft").into(),
    ))
}

pub async fn post_create_backup(state: AppStateExt, headers: HeaderMap) -> Result<(), Error> {
    validate_secret(&state, &headers)?;

    #[cfg(all(feature = "backup", feature = "sqlite"))]
    {
        let mut leader = 0;
        for _ in 0..5 {
            match state.raft_db.raft.current_leader().await {
                None => {
                    time::sleep(Duration::from_secs(1)).await;
                }
                Some(current) => {
                    leader = current;
                    break;
                }
            }
        }
        if leader == 0 {
            return Err(Error::LeaderChange("Leader election ongoing".into()));
        }

        let now = Utc::now().timestamp();
        if leader == state.id {
            state
                .raft_db
                .raft
                .client_write(QueryWrite::Backup((state.id, now)))
                .await?;
        } else {
            let (ack, rx) = tokio::sync::oneshot::channel();
            state
                .tx_client_stream
                .send_async(crate::client::stream::ClientStreamReq::Backup(
                    crate::client::stream::ClientBackupPayload {
                        request_id: state.new_request_id(),
                        node_id: leader,
                        ts: now,
                        ack,
                    },
                ))
                .await
                .map_err(|err| Error::Error(err.to_string().into()))?;
            rx.await
                .map_err(|err| Error::Error(err.to_string().into()))??;
        }
    }

    Ok(())
}

pub async fn ping() {}

#[cfg(test)]
mod tests {
    use super::ensure_ready_member;
    use crate::Node;
    use openraft::{Membership, ServerState, StoredMembership};
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn learner_only_readiness_accepts_committed_learner_member() {
        let membership = membership_with_voters_and_learners([1, 2], [1, 2, 3]);

        assert!(ensure_ready_member(3, true, ServerState::Learner, &membership, "test").is_ok());
    }

    #[test]
    fn learner_only_readiness_rejects_non_member_learner() {
        let membership = membership_with_voters_and_learners([1, 2], [1, 2]);

        assert!(ensure_ready_member(3, true, ServerState::Learner, &membership, "test").is_err());
    }

    #[test]
    fn learner_only_readiness_rejects_learners_when_disabled() {
        let membership = membership_with_voters_and_learners([1, 2], [1, 2, 3]);

        assert!(ensure_ready_member(3, false, ServerState::Learner, &membership, "test").is_err());
    }

    #[test]
    fn member_readiness_rejects_learner_state_without_learner_only() {
        let membership = membership_with_voters_and_learners([1, 2, 3], [1, 2, 3]);

        assert!(ensure_ready_member(3, false, ServerState::Learner, &membership, "test").is_err());
    }

    #[test]
    fn member_readiness_accepts_voter_in_non_learner_state() {
        let membership = membership_with_voters_and_learners([1, 2, 3], [1, 2, 3]);

        assert!(ensure_ready_member(3, false, ServerState::Follower, &membership, "test").is_ok());
    }

    #[test]
    fn member_readiness_rejects_shutdown_voter() {
        let membership = membership_with_voters_and_learners([1, 2, 3], [1, 2, 3]);

        assert!(ensure_ready_member(3, false, ServerState::Shutdown, &membership, "test").is_err());
    }

    fn membership_with_voters_and_learners<const VOTERS: usize, const MEMBERS: usize>(
        voters: [u64; VOTERS],
        members: [u64; MEMBERS],
    ) -> StoredMembership<u64, Node> {
        let voters = BTreeSet::from(voters);
        let nodes = members
            .into_iter()
            .map(|id| {
                (
                    id,
                    Node {
                        id,
                        addr_raft: format!("localhost:{}", 8100 + id),
                        addr_api: format!("localhost:{}", 8200 + id),
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();

        StoredMembership::new(None, Membership::new(vec![voters], nodes))
    }
}

#[cfg(feature = "listen_notify")]
pub async fn listen(
    state: AppStateExt,
    headers: HeaderMap,
) -> Result<sse::Sse<impl Stream<Item = Result<sse::Event, Error>>>, Error> {
    validate_secret(&state, &headers)?;
    // `037`: an event stream is not opened before recovery; the remote listener reconnects.
    state.ensure_recovered()?;

    // F-117 (`044` B-8): this was `flume::bounded(1)`, and the notify handler forwards with the
    // blocking `send`, so a subscriber that had not drained its first event parked the OS thread
    // the handler runs on. Unbounded, as upstream 0.15.0 has it; the handler asserts it.
    let (tx, rx) = flume::unbounded();
    let (ack, ack_rx) = tokio::sync::oneshot::channel();
    state
        .raft_cache
        .tx_notify
        .send_async(NotifyRequest::Listen((tx, ack)))
        .await?;

    // F-051: the response is not sent until the subscription exists. A client that sees the
    // stream open can therefore rely on being subscribed, which is what makes the readiness
    // signal on the client side mean anything.
    ack_rx
        .await
        .map_err(|_| Error::Error("the notification handler is not running".into()))?;

    Ok(sse::Sse::new(rx.into_stream()).keep_alive(sse::KeepAlive::default()))
}

#[cfg(not(feature = "listen_notify"))]
pub async fn listen(state: AppStateExt, headers: HeaderMap) -> Result<(), Error> {
    validate_secret(&state, &headers)?;
    Err(Error::Config(
        "'listen_notify' feature is not active".into(),
    ))
}

/// This is the WebSocket stream a Raft client (Followers) connects to.
pub async fn stream(
    state: AppStateExt,
    Path(raft_type): Path<RaftType>,
    ws: upgrade::IncomingUpgrade,
) -> Result<impl IntoResponse, Error> {
    raft_type.selected()?;
    // `034` B-4: no client stream, and so no client write, while a restore is being finished.
    #[cfg(all(feature = "backup", feature = "sqlite"))]
    crate::app_state::ensure_not_restoring(&state.restore_hold)?;
    let (response, socket) = ws.upgrade()?;
    debug!("New Raft Stream for {:?}", raft_type);

    // `037`: a client stream carries reads and writes; none is served before recovery.
    if let Err(err) = state.ensure_recovered() {
        warn!("Rejecting client streaming connection: {err}");
        return Err(err);
    }

    #[cfg(feature = "cache")]
    {
        if !state.raft_cache.is_startup_finished.load(Ordering::Relaxed) {
            warn!("Cache Raft still starting up - rejecting client streaming connection");
            return Err(Error::BadRequest("Raft is still starting up".into()));
        }
        if state.raft_cache.is_raft_stopped.load(Ordering::Relaxed) {
            warn!("Cache Raft has been stopped - rejecting client streaming connection");
            return Err(Error::BadRequest("Raft has been stopped".into()));
        }
    }
    #[cfg(feature = "sqlite")]
    {
        if !state.raft_db.is_startup_finished.load(Ordering::Relaxed) {
            warn!("Sqlite Raft still starting up - rejecting client streaming connection");
            return Err(Error::BadRequest("Raft is still starting up".into()));
        }
        if state.raft_db.is_raft_stopped.load(Ordering::Relaxed) {
            warn!("Sqlite Raft has been stopped - rejecting client streaming connection");
            return Err(Error::BadRequest("Raft has been stopped".into()));
        }
    }

    tokio::task::spawn(async move {
        if let Err(err) = handle_socket_concurrent(state, socket).await {
            error!("Error in websocket connection: {}", err);
        }
    });

    Ok(response)
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ApiStreamRequest {
    pub(crate) request_id: usize,
    pub(crate) payload: ApiStreamRequestPayload,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum ApiStreamRequestPayload {
    #[cfg(feature = "sqlite")]
    Execute(Query),
    #[cfg(feature = "sqlite")]
    ExecuteReturning(Query),
    #[cfg(feature = "sqlite")]
    Transaction(Vec<Query>),
    #[cfg(feature = "sqlite")]
    QueryConsistent(Query),
    #[cfg(feature = "sqlite")]
    Batch(std::borrow::Cow<'static, str>),
    #[cfg(feature = "sqlite")]
    Migrate(Vec<Migration>),

    #[cfg(feature = "backup")]
    Backup((crate::NodeId, i64)),

    #[cfg(feature = "cache")]
    KV(CacheRequest),

    // remote-only clients
    #[cfg(feature = "sqlite")]
    Query(Query),
    #[cfg(feature = "cache")]
    KVGet(CacheRequest),
    #[cfg(feature = "dlock")]
    LockAwait(CacheRequest),
    #[cfg(feature = "listen_notify_local")]
    Notify(CacheRequest),
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ApiStreamResponse {
    pub(crate) request_id: usize,
    pub(crate) result: ApiStreamResponsePayload,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum ApiStreamResponsePayload {
    #[cfg(feature = "sqlite")]
    Execute(Result<usize, Error>),
    #[cfg(feature = "sqlite")]
    ExecuteReturning(Result<Vec<Result<RowOwned, Error>>, Error>),
    #[cfg(feature = "sqlite")]
    Transaction(Result<Vec<Result<usize, Error>>, Error>),
    #[cfg(feature = "sqlite")]
    Query(Result<Vec<RowOwned>, Error>),
    #[cfg(feature = "sqlite")]
    QueryConsistent(Result<Vec<RowOwned>, Error>),
    #[cfg(feature = "sqlite")]
    Batch(Result<Vec<Result<usize, Error>>, Error>),
    #[cfg(feature = "sqlite")]
    Migrate(Result<(), Error>),

    #[cfg(feature = "backup")]
    Backup(Result<(), Error>),

    #[cfg(feature = "cache")]
    KV(Result<CacheResponse, Error>),

    #[cfg(feature = "dlock")]
    Lock(Result<LockState, Error>),

    #[cfg(feature = "listen_notify_local")]
    Notify(Result<(), Error>),
}

#[derive(Debug)]
pub(crate) enum WsWriteMsg {
    Payload(ApiStreamResponse),
    Break,
}

async fn handle_socket_concurrent(
    state: AppStateExt,
    socket: upgrade::UpgradeFut,
) -> Result<(), fastwebsockets::WebSocketError> {
    let mut ws = socket.await?;
    ws.set_auto_close(true);

    let _client_id = match HandshakeSecret::server(&mut ws, state.secret_api.as_bytes()).await {
        Ok(id) => id,
        Err(err) => {
            error!("Error during WebSocket handshake: {}", err);
            ws.write_frame(Frame::close(1000, b"Invalid Handshake"))
                .await?;
            return Ok(());
        }
    };

    let (tx_write, rx_write) = flume::bounded::<WsWriteMsg>(1);
    // TODO splitting needs `unstable-split` feature right now but is about to be stabilized soon
    let (rx, mut write) = ws.split(tokio::io::split);
    // IMPORTANT: the reader is NOT CANCEL SAFE in v0.8!
    let mut read = FragmentCollectorRead::new(rx);

    let handle_write = task::spawn(async move {
        while let Ok(req) = rx_write.recv_async().await {
            match req {
                WsWriteMsg::Payload(resp) => {
                    let bytes = serialize_network(&resp);
                    let frame = Frame::binary(Payload::Borrowed(&bytes));
                    if let Err(err) = write.write_frame(frame).await {
                        error!("Error during WebSocket write: {}", err);
                        break;
                    }
                }
                WsWriteMsg::Break => {
                    // we ignore any errors here since it may be possible that the reader
                    // has closed already - we just try a graceful connection close
                    debug!("handle_socket_concurrent -> server stream break message");
                    break;
                }
            }
        }

        let _ = write
            .write_frame(Frame::close(1000, b"Invalid Request"))
            .await;

        debug!("handle_socket_concurrent -> server stream exiting");
    });

    while let Ok(frame) = read
        .read_frame(&mut |frame| async move {
            // TODO obligated sends should be auto ping / pong / close ? -> verify!
            debug!(
                "Received obligated send in stream client: OpCode: {:?}: {:?}",
                frame.opcode.clone(),
                frame.payload
            );
            Ok::<(), Error>(())
        })
        .await
    {
        let req = match frame.opcode {
            OpCode::Close => {
                debug!("received Close frame in server stream");
                break;
            }
            OpCode::Binary => {
                let bytes = frame.payload.deref();
                match deserialize::<ApiStreamRequest>(bytes) {
                    Ok(req) => req,
                    Err(err) => {
                        error!("Error deserializing ApiStreamRequest: {:?}", err);
                        let _ = tx_write.send_async(WsWriteMsg::Break).await;
                        break;
                    }
                }
            }
            _ => {
                let _ = tx_write.send_async(WsWriteMsg::Break).await;
                break;
            }
        };

        let state = state.clone();
        let tx_write = tx_write.clone();
        task::spawn(async move {
            let request_id = req.request_id;

            let res = match req.payload {
                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::Execute(sql) => {
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::Execute(sql))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let res = match resp {
                                crate::Response::Execute(res) => res.result,
                                _ => unreachable!(),
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::Execute(res),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Execute(Err(Error::from(err))),
                        },
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::ExecuteReturning(sql) => {
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::ExecuteReturning(sql))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let res = match resp {
                                crate::Response::ExecuteReturning(res) => res.result,
                                _ => unreachable!(),
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::ExecuteReturning(res),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::ExecuteReturning(Err(Error::from(
                                err,
                            ))),
                        },
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::Transaction(queries) => {
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::Transaction(queries))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let res = match resp {
                                crate::Response::Transaction(res) => res,
                                _ => unreachable!(),
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::Transaction(res),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Transaction(Err(Error::from(err))),
                        },
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::QueryConsistent(Query { sql, params }) => {
                    let res = query_consistent_local(
                        &state.raft_db.raft,
                        state.raft_db.log_statements,
                        state.raft_db.read_pool.clone(),
                        sql,
                        params,
                    )
                    .await;

                    ApiStreamResponse {
                        request_id,
                        result: ApiStreamResponsePayload::QueryConsistent(res),
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::Batch(sql) => {
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::Batch(sql))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let res = match resp {
                                crate::Response::Batch(res) => res,
                                _ => unreachable!(),
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::Batch(res.result),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Batch(Err(Error::from(err))),
                        },
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::Migrate(migrations) => {
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::Migration(migrations))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let res = match resp {
                                crate::Response::Migrate(res) => res,
                                _ => unreachable!(),
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::Migrate(res),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Migrate(Err(Error::from(err))),
                        },
                    }
                }

                #[cfg(feature = "backup")]
                ApiStreamRequestPayload::Backup((node_id, ts)) => {
                    match state
                        .raft_db
                        .raft
                        .client_write(QueryWrite::Backup((node_id, ts)))
                        .await
                    {
                        Ok(resp) => {
                            let resp: crate::Response = resp.data;
                            let res = match resp {
                                crate::Response::Backup(res) => res,
                                _ => unreachable!(),
                            };
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::Backup(res),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Backup(Err(Error::from(err))),
                        },
                    }
                }

                #[cfg(feature = "sqlite")]
                ApiStreamRequestPayload::Query(Query { sql, params }) => {
                    let res = query_owned_local(
                        state.raft_db.log_statements,
                        state.raft_db.read_pool.clone(),
                        sql,
                        params,
                    )
                    .await;

                    ApiStreamResponse {
                        request_id,
                        result: ApiStreamResponsePayload::Query(res),
                    }
                }

                #[cfg(feature = "cache")]
                ApiStreamRequestPayload::KV(cache_req) => {
                    match state.raft_cache.raft.client_write(cache_req).await {
                        Ok(resp) => {
                            let resp: CacheResponse = resp.data;
                            ApiStreamResponse {
                                request_id,
                                result: ApiStreamResponsePayload::KV(Ok(resp)),
                            }
                        }
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::KV(Err(Error::from(err))),
                        },
                    }
                }

                #[cfg(feature = "cache")]
                ApiStreamRequestPayload::KVGet(cache_req) => {
                    let result = 'get: {
                        let (cache_idx, key) = match cache_req {
                            CacheRequest::Get { cache_idx, key } => (cache_idx, key),
                            other => {
                                break 'get Err(Error::BadRequest(
                                    format!(
                                        "a KVGet stream request must carry CacheRequest::Get, \
                                         got {}",
                                        other.variant_name_public()
                                    )
                                    .into(),
                                ));
                            }
                        };

                        // A remote read is refused for the same reason a local one is: this
                        // node has stopped applying committed cache work, so answering would be
                        // a read from a state machine that is knowingly behind.
                        if let Err(err) = state.raft_cache.ensure_cache_compatible() {
                            break 'get Err(err);
                        }

                        let Some(tx) = state.raft_cache.tx_caches.get(cache_idx) else {
                            break 'get Err(Error::CacheIncompatible(
                                format!(
                                    "cache index {cache_idx} does not exist on this node, which \
                                     has {} cache(s); the caller was built against a different \
                                     cache definition",
                                    state.raft_cache.tx_caches.len()
                                )
                                .into(),
                            ));
                        };

                        let (ack, rx) = tokio::sync::oneshot::channel();
                        if let Err(err) = tx.send(CacheRequestHandler::Get((key, ack))) {
                            break 'get Err(Error::Channel(err.to_string()));
                        }
                        match rx.await {
                            Ok(value) => Ok(CacheResponse::Value(value)),
                            Err(err) => Err(Error::Channel(err.to_string())),
                        }
                    };

                    ApiStreamResponse {
                        request_id,
                        result: ApiStreamResponsePayload::KV(result),
                    }
                }

                #[cfg(feature = "dlock")]
                ApiStreamRequestPayload::LockAwait(cache_req) => {
                    let (key, id) = match cache_req {
                        CacheRequest::LockAwait((key, id)) => (key, id),
                        _ => unreachable!(),
                    };

                    let (ack, rx) = tokio::sync::oneshot::channel();
                    state
                        .raft_cache
                        .tx_dlock
                        .send(LockRequest::Await(LockAwaitPayload { key, id, ack }))
                        .expect("kv handler to always be running");
                    // A dropped answer channel is an error for this one request, never a panic:
                    // under `panic = "abort"` a panic here ends the whole node.
                    let lock_state = rx.await.unwrap_or_else(|_| {
                        error!("the lock handler dropped an await without answering it");
                        LockState::Released
                    });

                    ApiStreamResponse {
                        request_id,
                        result: ApiStreamResponsePayload::Lock(Ok(lock_state)),
                    }
                }

                #[cfg(feature = "listen_notify_local")]
                ApiStreamRequestPayload::Notify(cache_req) => {
                    let (ts, data) = match cache_req {
                        CacheRequest::Notify((ts, data)) => (ts, data),
                        _ => unreachable!(),
                    };

                    match state
                        .raft_cache
                        .raft
                        .client_write(CacheRequest::Notify((ts, data)))
                        .await
                    {
                        Ok(_) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Notify(Ok(())),
                        },
                        Err(err) => ApiStreamResponse {
                            request_id,
                            result: ApiStreamResponsePayload::Notify(Err(Error::from(err))),
                        },
                    }
                }
            };

            if let Err(err) = tx_write.send_async(WsWriteMsg::Payload(res)).await {
                error!("Error sending payload to tx_write - exiting: {}", err);
            }
        });
    }

    // ignore the result in case the writer has already exited and drop the channel
    // on purpose to make sure a maybe still running writer catches it
    let _ = tx_write.send_async(WsWriteMsg::Break).await;
    drop(tx_write);

    // may panic in a race condition during shutdown
    let _ = handle_write.await;

    debug!("handle_socket_concurrent exiting");

    Ok(())
}
