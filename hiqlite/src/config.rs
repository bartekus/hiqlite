use crate::tls::ServerTlsConfig;
use crate::{Error, Node, NodeId};
use openraft::SnapshotPolicy;
use std::borrow::Cow;
use std::env;
use std::time::Duration;
use tracing::{debug, error, warn};

#[cfg(feature = "backup")]
use crate::backup;

#[cfg(feature = "dashboard")]
use crate::dashboard::DashboardState;

pub use openraft::Config as RaftConfig;

#[derive(Debug)]
pub struct RateLimitConfig {
    pub rps: u32,
    pub burst: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            rps: 100_000,
            burst: 200_000,
        }
    }
}

/// The main Node config.
///
/// Most default values are good for internal, fast networks. If you have a slow or unstable
/// network, you might want to tune the `RaftConfig`. However, you should never adjust the
/// `max_in_snapshot_log_to_keep`, because this will play a crucial role if you need to restore
/// from a backup in case of disaster recovery.
#[derive(Debug)]
pub struct NodeConfig {
    /// The `node_id` defines which entry from the `nodes` is "this node"
    pub node_id: NodeId,
    /// All Raft member nodes
    pub nodes: Vec<Node>,
    /// Listen address for the API Server
    pub listen_addr_api: Cow<'static, str>,
    /// Listen address for the Raft Server
    pub listen_addr_raft: Cow<'static, str>,
    /// The directory where the replication log, database and snapshots should be stored.
    /// It must exist and be writable, unless you build with the `in-memory-snapshots`
    /// feature and run a pure cache-only node (no SQLite) with `cache_storage_disk = false`:
    /// that combination keeps everything in-memory and never touches `data_dir`.
    pub data_dir: Cow<'static, str>,
    /// If the SQLite should be written to disk, provide a filename here.
    /// It is recommended to leave it set to None if your DB size fits fully into memory, and
    /// you can afford this. No data will be lost with an in-memory DB because Raft logs and
    /// snapshots are always persisted and the in-memory DB can be rebuilt quickly after a restart.
    pub filename_db: Cow<'static, str>,
    /// Enables statement logging or the SQL writer
    pub log_statements: bool,
    /// The internal cache size for prepared statements. The default is `1024` which could be
    /// reduced in very heavily memory-constrained environments.
    pub prepared_statement_cache_capacity: usize,
    /// The size of the pooled connections for local database reads.
    ///
    /// Do not confuse this with a pool size for network databases, as it
    /// is much more efficient. You can't really translate between them,
    /// because it depends on many things, but assuming a factor of 10 is
    /// a good start. This means, if you needed a (read) pool size of 40
    /// connections for something like a postgres before, you should start
    /// at a `read_pool_size` of 4.
    ///
    /// Keep in mind that this pool is only used for reads and writes will
    /// travel through the Raft and have their own dedicated connection.
    ///
    /// default: 4
    pub read_pool_size: usize,
    /// When Raft logs should be synced to disk.
    ///
    /// - `Immediate` fsyncs the WAL before openraft is told the append finished, so an
    ///   acknowledged write is on disk.
    /// - `ImmediateAsync` (default) tells openraft the append finished after starting the
    ///   writeback without waiting for it (`sync_file_range` on Linux, `msync(MS_ASYNC)`
    ///   elsewhere). Entries are typically on disk within milliseconds, but there is no hard
    ///   bound, because the device write cache is not flushed.
    /// - `IntervalMillis(ms)` acknowledges the same way and flushes the WAL from a ticker every
    ///   `ms` milliseconds.
    ///
    /// The two async levels trade durability for throughput: a power loss or a kernel panic can
    /// drop entries the cluster already acknowledged, and that loss is not confined to the node
    /// that crashed. If a leader and one follower hold an entry in the page cache, the leader
    /// commits it and answers the client, and the leader then power-cycles without it, a third
    /// node whose log ends before that entry can win the next election and truncate it from the
    /// follower. The acknowledged write is gone cluster-wide, and no member can re-sync it.
    /// Pick `Immediate` when acknowledged writes have to survive a power loss.
    ///
    /// default: `ImmediateAsync`
    pub wal_sync: hiqlite_wal::LogSync,
    /// Maximum WAL size in bytes.
    pub wal_size: u32,
    /// Set to `true` to store the cache WAL + Snapshots on disk instead of keeping them in memory.
    /// The Caches themselves will always be in-memory only. The default is `true`, which will
    /// effectively reduce the total memory used, because otherwise the WAL + Snapshot in memory
    /// would be duplicate data. WAL + Snapshots on disk should basically always be used, because
    /// it does not require a complete cluster re-join and snapshot + WAL sync after a restart, and
    /// make the Cache persistent, as then in-memory Caches will be rebuilt from disk.
    ///
    /// Keep in mind that the in-memory WAL storage is roughly 4 times faster than the one on disk,
    /// even with memory mapped WAL files (depending on your disk of course).
    ///
    /// With the opt-in `in-memory-snapshots` feature, a pure cache-only deployment (no SQLite)
    /// using `false` additionally keeps Cache Snapshots in-memory, so `data_dir` is never used
    /// and does not need to exist. Without that feature, Snapshots are still written to
    /// `data_dir` (the default), which streams them efficiently but requires the directory.
    ///
    /// CAUTION: There is a known bug in the Raft that can lead to a Raft cluster lock up after
    /// a pure in-memory member (value set to `false`) crashes or is being force-killed, before it
    /// had a chance to leave the cluster cleanly before shutdown! This bug will be fixed in the
    /// future.
    #[cfg(feature = "cache")]
    pub cache_storage_disk: bool,
    /// The internal Raft config. This must be the same on each node.
    /// You will get good defaults with `NodeConfig::default_raft_config(_)`.
    pub raft_config: RaftConfig,
    /// Specific TLS certificates for the Raft traffic. Overwrites `tls_auto_certificates`.
    pub tls_raft: Option<ServerTlsConfig>,
    /// Specific TLS certificates for the API traffic. Overwrites `tls_auto_certificates`.
    pub tls_api: Option<ServerTlsConfig>,
    /// Secret for all Raft internal messages - at least 16 characters long
    pub secret_raft: String,
    /// Secret for Raft management and DB API - at least 16 characters long
    pub secret_api: String,
    /// The Encryption Keys used for Backups and Dashboard cookies
    #[cfg(any(feature = "s3", feature = "dashboard"))]
    pub enc_keys: cryptr::EncKeys,
    /// auto-backup configuration
    #[cfg(feature = "backup")]
    pub backup_config: backup::BackupConfig,
    #[cfg(feature = "backup")]
    pub backup_keep_days_local: u16,
    /// If an `S3Config` is given, it will be used to push backups to the S3 bucket. feature `s3`
    #[cfg(feature = "s3")]
    pub s3_config: Option<std::sync::Arc<crate::s3::S3Config>>,
    /// Set the password for the integrated dashboard. Must be given as argon2id hash. feature `dashboard`
    #[cfg(feature = "dashboard")]
    pub password_dashboard: Option<String>,
    /// If `true`, insecure cookies will be created for the Dashboard. NEVER use this in production,
    /// only for local testing!
    #[cfg(feature = "dashboard")]
    pub insecure_cookie: bool,
    /// The initial delay until which the "true" health will be returned. A delay at the start is
    /// necessary to solve a chicken-and-egg problem when cold starting cluster which depend on
    /// health checks.
    pub health_check_delay_secs: u32,
    /// If true, keep a newly joining node as a learner instead of promoting it to a voting member
    /// during startup reconciliation. This does not demote an existing voter.
    pub learner_only: bool,
    /// How long a node that is one of several members waits before it starts to shut down, in
    /// milliseconds, so that readiness checks see it leaving before it stops serving. Skipped
    /// when the node is the only member. `033` B-4: this was a fixed 9.5 s, and the default is
    /// that value, so leaving it unset changes nothing. `Client::shutdown` waits this much longer
    /// than its own 15 s for any value above the default.
    pub pre_shutdown_delay_ms: u32,
    /// How long a pristine node 1 in a configuration with peers waits for at least half of them
    /// (rounded down) to answer, authenticated, that their raft group is not initialized before
    /// it initializes one, in seconds. On expiry the start returns `Error::Startup` naming the
    /// peers it did not hear from; it never initializes without that evidence (`033` B-3).
    /// Unused at N=1 and by every other node. Default 120.
    pub init_peer_wait_secs: u32,
    /// To guarantee the stability of your Raft cluster no matter how high requests might spike,
    /// you can set rate-limits.
    #[cfg(feature = "cache")]
    pub rate_limit_cache: Option<RateLimitConfig>,
    /// To guarantee the stability of your Raft cluster no matter how high requests might spike,
    /// you can set rate-limits.
    #[cfg(feature = "sqlite")]
    pub rate_limit_db: Option<RateLimitConfig>,
}

/// `033` B-4: the pre-shutdown delay's default, the constant it replaced.
pub(crate) const DEFAULT_PRE_SHUTDOWN_DELAY_MS: u32 = 9_500;
/// `033` B-3: the default bound on a pristine node 1's wait for its peers' answers.
pub(crate) const DEFAULT_INIT_PEER_WAIT_SECS: u32 = 120;

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            node_id: 0,
            nodes: vec![],
            listen_addr_api: "0.0.0.0".into(),
            listen_addr_raft: "0.0.0.0".into(),
            data_dir: "data".into(),
            filename_db: "hiqlite.db".into(),
            log_statements: false,
            prepared_statement_cache_capacity: 1024,
            read_pool_size: 4,
            wal_sync: hiqlite_wal::LogSync::ImmediateAsync,
            // F-035 / the oversized-entry ceiling: a single raft entry cannot span WAL files,
            // so this is also the largest write this node can accept, and it had no
            // environment route at all.
            // `Default` cannot return an error, and this used to `expect`, so a malformed value
            // panicked in every consumer that built a configuration. It now leaves `0`, which
            // no WAL accepts, and `is_valid` refuses it by name at startup.
            wal_size: wal_size_from_env_value(env::var("HQL_WAL_SIZE").ok().as_deref()),
            #[cfg(feature = "cache")]
            cache_storage_disk: true,
            raft_config: Self::default_raft_config(10_000),
            tls_raft: None,
            tls_api: None,
            secret_raft: String::default(),
            secret_api: String::default(),
            #[cfg(any(feature = "s3", feature = "dashboard"))]
            enc_keys: Default::default(),
            #[cfg(feature = "backup")]
            backup_config: backup::BackupConfig::default(),
            #[cfg(feature = "backup")]
            backup_keep_days_local: 30,
            #[cfg(feature = "s3")]
            s3_config: None,
            #[cfg(feature = "dashboard")]
            password_dashboard: None,
            #[cfg(feature = "dashboard")]
            insecure_cookie: false,
            health_check_delay_secs: 30,
            learner_only: false,
            pre_shutdown_delay_ms: DEFAULT_PRE_SHUTDOWN_DELAY_MS,
            init_peer_wait_secs: DEFAULT_INIT_PEER_WAIT_SECS,
            #[cfg(feature = "cache")]
            rate_limit_cache: None,
            #[cfg(feature = "sqlite")]
            rate_limit_db: None,
        }
    }
}

impl NodeConfig {
    pub fn from_env() -> Self {
        dotenvy::dotenv().ok();
        Self::from_env_parse()
    }

    pub fn from_env_file(filename: &str) -> Self {
        dotenvy::from_filename(filename).expect("env file to parse does not exist");
        Self::from_env_parse()
    }

    /// Tries to build up the config from the following sources in order:
    /// 1. read from `./config`
    /// 2. read from given `filename`
    /// 3. read from env vars
    pub fn from_env_all(filename: &str) -> Self {
        if dotenvy::from_filename("hiqlite.env").is_err() {
            debug!("config file './hiqlite.env' not found");
        }
        if dotenvy::from_filename_override(filename).is_err() {
            debug!("config file '{filename}' not found");
        }
        dotenvy::dotenv_override().ok();
        Self::from_env_parse()
    }

    fn from_env_parse() -> Self {
        let env_from = env::var("HQL_NODE_ID_FROM").unwrap_or_else(|_| String::default());
        let node_id = if env_from == "k8s" {
            Self::node_id_from_hostname()
        } else {
            env::var("HQL_NODE_ID")
                .expect("Node ID not found")
                .parse::<u64>()
                .expect("Cannot parse HQL_NODE_ID to u64")
        };

        let listen_addr_api = Cow::from(
            env::var("HQL_LISTEN_ADDR_API")
                .as_deref()
                .unwrap_or("0.0.0.0")
                .to_string(),
        );
        let listen_addr_raft = Cow::from(
            env::var("HQL_LISTEN_ADDR_RAFT")
                .as_deref()
                .unwrap_or("0.0.0.0")
                .to_string(),
        );

        #[cfg(feature = "cache")]
        let cache_storage_disk = env::var("HQL_CACHE_STORAGE_DISK")
            .as_deref()
            .unwrap_or("true")
            .parse::<bool>()
            .expect("Cannot parse HQL_CACHE_STORAGE_DISK as bool");

        let logs_keep = env::var("HQL_LOGS_UNTIL_SNAPSHOT")
            .as_deref()
            .unwrap_or("10000")
            .parse::<u64>()
            .expect("Cannot parse HQL_LOGS_UNTIL_SNAPSHOT to u64");
        #[cfg(feature = "backup")]
        let backup_keep_days_local = env::var("HQL_BACKUP_KEEP_DAYS_LOCAL")
            .as_deref()
            .unwrap_or("30")
            .parse::<u16>()
            .expect("Cannot parse HQL_BACKUP_KEEP_DAYS_LOCAL as u16");

        #[cfg(feature = "dashboard")]
        let insecure_cookie = env::var("HQL_INSECURE_COOKIE")
            .as_deref()
            .unwrap_or("false")
            .parse::<bool>()
            .expect("Cannot parse HQL_INSECURE_COOKIE as bool");

        #[cfg(feature = "cache")]
        let rate_limit_cache = {
            if let Some(rps) = env::var("HQL_RL_CACHE_RPS").as_deref().ok().map(|v| {
                v.parse::<u32>()
                    .expect("Cannot parse HQL_RL_CACHE_RPS as u32")
            }) {
                let burst = env::var("HQL_RL_CACHE_BURST").as_deref().ok().map(|v| {
                    v.parse::<u32>()
                        .expect("Cannot parse HQL_RL_CACHE_BURST as u32")
                });
                Some(RateLimitConfig {
                    rps,
                    burst: burst.unwrap_or(rps),
                })
            } else {
                None
            }
        };

        #[cfg(feature = "sqlite")]
        let rate_limit_db = {
            if let Some(rps) = env::var("HQL_RL_DB_RPS")
                .as_deref()
                .ok()
                .map(|v| v.parse::<u32>().expect("Cannot parse HQL_RL_DB_RPS as u32"))
            {
                let burst = env::var("HQL_RL_DB_BURST").as_deref().ok().map(|v| {
                    v.parse::<u32>()
                        .expect("Cannot parse HQL_RL_DB_BURST as u32")
                });
                Some(RateLimitConfig {
                    rps,
                    burst: burst.unwrap_or(rps),
                })
            } else {
                None
            }
        };

        let slf = Self {
            node_id,
            nodes: Node::parse_from_env("HQL_NODES"),
            listen_addr_api,
            listen_addr_raft,
            data_dir: env::var("HQL_DATA_DIR")
                .unwrap_or_else(|_| "data".to_string())
                .into(),
            filename_db: env::var("HQL_FILENAME_DB")
                .unwrap_or_else(|_| "hiqlite.db".to_string())
                .into(),
            log_statements: env::var("HQL_LOG_STATEMENTS")
                .as_deref()
                .unwrap_or("false")
                .parse()
                .expect("Cannot parse HQL_LOG_STATEMENTS as bool"),
            prepared_statement_cache_capacity: 1024,
            read_pool_size: env::var("HQL_READ_POOL_SIZE")
                .as_deref()
                .unwrap_or("4")
                .parse()
                .expect("Cannot parse HQL_READ_POOL_SIZE as usize"),
            // F-035 (`044` B-9): the environment constructor hardcoded both, so a deployment
            // configured through it could not select the WAL durability mode, and did not get
            // the `HQL_WAL_SIZE` that `Default` reads either. A malformed value leaves a
            // sentinel `is_valid` refuses by name, the same policy as `HQL_WAL_SIZE`.
            wal_sync: log_sync_from_env_value(env::var("HQL_LOG_SYNC").ok().as_deref()),
            wal_size: wal_size_from_env_value(env::var("HQL_WAL_SIZE").ok().as_deref()),
            #[cfg(feature = "cache")]
            cache_storage_disk,
            raft_config: Self::default_raft_config(logs_keep),
            // The environment constructor is infallible, so a configuration error here still
            // has to be a panic; `027` KD-1 carries that. What changed is that it is now a
            // named `Error::Config` saying which variable is wrong, rather than an `expect`
            // for one of the two booleans and a silent plaintext downgrade for the other.
            tls_raft: ServerTlsConfig::from_env("RAFT")
                .unwrap_or_else(|err| panic!("Invalid RAFT TLS configuration: {err}")),
            tls_api: ServerTlsConfig::from_env("API")
                .unwrap_or_else(|err| panic!("Invalid API TLS configuration: {err}")),
            secret_raft: env::var("HQL_SECRET_RAFT").expect("HQL_SECRET_RAFT not found"),
            secret_api: env::var("HQL_SECRET_API").expect("HQL_SECRET_API not found"),
            #[cfg(any(feature = "s3", feature = "dashboard"))]
            enc_keys: cryptr::EncKeys::from_env().expect("Cannot parse ENC_KEYS from ENV"),
            #[cfg(feature = "backup")]
            backup_config: backup::BackupConfig::from_env(),
            #[cfg(feature = "s3")]
            s3_config: crate::s3::S3Config::try_from_env(),
            #[cfg(feature = "dashboard")]
            password_dashboard: DashboardState::from_env().password_dashboard,
            #[cfg(feature = "dashboard")]
            insecure_cookie,
            // `044` B-10: `HQL_HEALTH_CHECK_DELAY` (upstream 0.15.0's name and syntax) is
            // preferred; `HQL_HEALTH_CHECK_DELAY_SECS` still works and warns. Still a panic on a
            // bad value, like every other `expect` in this constructor (`027` KD-1).
            health_check_delay_secs: health_check_delay_secs_from_env()
                .unwrap_or_else(|err| panic!("{err}")),
            learner_only: env::var("HQL_LEARNER_ONLY")
                .as_deref()
                .unwrap_or("false")
                .parse::<bool>()
                .expect("Cannot parse HQL_LEARNER_ONLY as bool"),
            pre_shutdown_delay_ms: env::var("HQL_PRE_SHUTDOWN_DELAY_MS")
                .ok()
                .map(|v| {
                    v.parse()
                        .expect("Cannot parse HQL_PRE_SHUTDOWN_DELAY_MS as u32")
                })
                .unwrap_or(DEFAULT_PRE_SHUTDOWN_DELAY_MS),
            init_peer_wait_secs: env::var("HQL_INIT_PEER_WAIT_SECS")
                .ok()
                .map(|v| {
                    v.parse()
                        .expect("Cannot parse HQL_INIT_PEER_WAIT_SECS as u32")
                })
                .unwrap_or(DEFAULT_INIT_PEER_WAIT_SECS),
            #[cfg(feature = "backup")]
            backup_keep_days_local,
            #[cfg(feature = "cache")]
            rate_limit_cache,
            #[cfg(feature = "sqlite")]
            rate_limit_db,
        };

        slf.is_valid()
            .expect("NodeConfig parsed from env is invalid");
        slf
    }

    /// Provides good defaults for a `RaftConfig` inside a fast network.
    #[allow(deprecated)] // allow to not need ..Default::default() and miss config updates
    pub fn default_raft_config(logs_until_snapshot: u64) -> RaftConfig {
        RaftConfig {
            cluster_name: "hiqlite".to_string(),
            election_timeout_min: 1500,
            election_timeout_max: 3000,
            heartbeat_interval: 500,
            install_snapshot_timeout: 10_000,
            send_snapshot_timeout: 0,
            max_payload_entries: 128,
            replication_lag_threshold: logs_until_snapshot * 2,
            snapshot_policy: SnapshotPolicy::LogsSinceLast(logs_until_snapshot),
            snapshot_max_chunk_size: 3 * 1024 * 1024,
            // be careful when adjusting this because of `backup::restore_backup_cleanup_task()`
            max_in_snapshot_log_to_keep: 1,
            purge_batch_size: 1,
            enable_tick: true,
            enable_heartbeat: true,
            enable_elect: true,
            // ..Default::default()
        }
    }

    #[cfg(any(feature = "s3", feature = "dashboard"))]
    pub(crate) fn init_enc_keys(&self) {
        let cloned = cryptr::EncKeys {
            enc_key_active: self.enc_keys.enc_key_active.clone(),
            enc_keys: self.enc_keys.enc_keys.clone(),
        };
        if cloned.init().is_err() {
            debug!("Cannot initialize ENC_KEYS - already initialized");
        }
    }

    /// Validates the config
    pub fn is_valid(&self) -> Result<(), Error> {
        if self.nodes.is_empty() {
            return Err(Error::Config("'nodes' must not be empty".into()));
        }

        if self.node_id < 1 {
            return Err(Error::Config("'node_id' must be >= 1".into()));
        }

        // F-038 (`044` B-2): this bounded `node_id` by the length of `nodes`, so a list whose
        // ids are not `1..=n` was accepted with an id nothing carries, or refused with one it
        // does. The id is what the node is looked up by, so the id is what is checked.
        if !self.nodes.iter().any(|node| node.id == self.node_id) {
            return Err(Error::Config(
                format!("'node_id' {} not found in 'nodes'", self.node_id).into(),
            ));
        }

        // `hiqlite_wal`'s minimum, which it does not export. Below it the WAL panics in a debug
        // build and underflows a size calculation in a release one (found in review); `0` is
        // also what a malformed `HQL_WAL_SIZE` leaves.
        const MIN_WAL_SIZE: u32 = 8 * 1024;
        if self.wal_size < MIN_WAL_SIZE {
            return Err(Error::Config(
                format!(
                    "'wal_size' must be at least {MIN_WAL_SIZE} bytes, got {}; if \
                     'HQL_WAL_SIZE' is set, it must be an integer number of bytes",
                    self.wal_size
                )
                .into(),
            ));
        }

        // `044` B-9: a ticker of zero milliseconds panics the WAL's sync task, and `0` is also
        // what a malformed `HQL_LOG_SYNC` leaves.
        if self.wal_sync == hiqlite_wal::LogSync::IntervalMillis(0) {
            return Err(Error::Config(
                "'wal_sync' must not be an interval of 0 ms; if 'HQL_LOG_SYNC' is set, it must be \
                 'immediate', 'immediate_async' or 'interval_<ms>' with ms > 0"
                    .into(),
            ));
        }

        if self.secret_raft.len() < 16 || self.secret_api.len() < 16 {
            return Err(Error::Config(
                "'secret_raft' and 'secret_api' should be at least 16 characters long".into(),
            ));
        }

        #[cfg(any(feature = "dashboard", feature = "s3"))]
        {
            if self.enc_keys.enc_keys.is_empty() {
                return Err(Error::Config(
                    "'enc_keys.enc_keys' must not be empty".into(),
                ));
            }
            let active_valid = self
                .enc_keys
                .enc_keys
                .iter()
                .any(|(id, _)| id == &self.enc_keys.enc_key_active);
            if !active_valid {
                return Err(Error::Config(
                    "Invalid 'enc_keys.enc_key_active', does not point to an existing key".into(),
                ));
            }
        }

        #[cfg(feature = "dashboard")]
        if let Some(pwd) = &self.password_dashboard
            && pwd.len() < 16
        {
            return Err(Error::Config(
                "password_dashboard should be at least 14 characters long".into(),
            ));
        }

        if self.log_statements {
            warn!(
                r#"

!!! CAUTION !!!
Statement logging is activated - this can leak sensitive information into your logs,
as it will log query parameters as well. Be careful when using this in production and
clean up logs after debugging!
"#
            )
        }

        Ok(())
    }

    pub(crate) fn node_id_from_hostname() -> NodeId {
        let binding = hostname::get().expect("Cannot read hostname");
        let hostname = binding.to_str().expect("Invalid hostname format");
        match hostname.rsplit_once('-') {
            None => {
                panic!("Cannot split off the NODE_ID from the hostname {hostname}");
            }
            Some((_, id)) => {
                let id_hostname = id.parse::<u64>().expect("Cannot parse HQL_NODE_ID to u64");
                // the hostnames for k8s sts always start at 0, but we need to start at 1
                id_hostname + 1
            }
        }
    }
}

/// The environment variable for the health-check delay, in upstream 0.15.0's name and syntax.
pub(crate) const HEALTH_CHECK_DELAY_ENV: &str = "HQL_HEALTH_CHECK_DELAY";
/// The deprecated spelling, an integer number of seconds. Still read, with a warning.
pub(crate) const HEALTH_CHECK_DELAY_SECS_ENV: &str = "HQL_HEALTH_CHECK_DELAY_SECS";

/// Upstream 0.15.0's duration syntax: an integer is seconds; otherwise a whole number followed by
/// one unit of `s`, `m`, `h`, `d`, `w` or `y` (either case), e.g. `120s` or `2m`.
///
/// Upstream splits the unit off at `len - 1` bytes, which panics on a multi-byte last
/// character; this takes the last `char`, so any input is either a duration or `None`.
pub(crate) fn parse_duration(input: &str) -> Option<Duration> {
    let input = input.trim();
    let unit = input.chars().last()?;
    let mul: u64 = match unit {
        's' | 'S' => 1,
        'm' | 'M' => 60,
        'h' | 'H' => 60 * 60,
        'd' | 'D' => 60 * 60 * 24,
        'w' | 'W' => 60 * 60 * 24 * 7,
        'y' | 'Y' => 60 * 60 * 24 * 365,
        _ => return input.parse::<u64>().ok().map(Duration::from_secs),
    };
    input[..input.len() - unit.len_utf8()]
        .trim()
        .parse::<u32>()
        .ok()
        .map(|v| Duration::from_secs(u64::from(v).saturating_mul(mul)))
}

/// Parses a health-check delay in the preferred syntax into the whole seconds
/// `NodeConfig::health_check_delay_secs` holds. `name` is the key or variable it came from.
pub(crate) fn health_check_delay_secs_from_str(value: &str, name: &str) -> Result<u32, Error> {
    let delay = parse_duration(value).ok_or_else(|| {
        Error::Config(
            format!(
                "Cannot parse {name} '{value}' as a duration: an integer number of seconds, or a \
                 whole number with one unit of s, m, h, d, w, y (e.g. '120s', '2m')"
            )
            .into(),
        )
    })?;
    u32::try_from(delay.as_secs()).map_err(|_| {
        Error::Config(format!("{name} '{value}' is longer than {} seconds", u32::MAX).into())
    })
}

/// Chooses between the preferred and the deprecated spelling of the health-check delay.
///
/// `044` B-10: the preferred name wins wherever it is set, and a deprecated one that is also set
/// is ignored with a warning; a deprecated one on its own is used, with a warning naming its
/// replacement. A value that failed to parse is only an error if it is the one chosen.
pub(crate) fn pick_health_check_delay(
    preferred: Option<Result<u32, Error>>,
    preferred_name: &str,
    deprecated: Option<Result<u32, Error>>,
    deprecated_name: &str,
) -> Result<Option<u32>, Error> {
    match (preferred, deprecated) {
        (Some(value), Some(_)) => {
            warn!(
                "Both {preferred_name} and the deprecated {deprecated_name} are set: \
                 {preferred_name} wins and {deprecated_name} is ignored"
            );
            value.map(Some)
        }
        (Some(value), None) => value.map(Some),
        (None, Some(value)) => {
            warn!("{deprecated_name} is deprecated; use {preferred_name} instead");
            value.map(Some)
        }
        (None, None) => Ok(None),
    }
}

/// The environment constructor's health-check delay, in seconds.
fn health_check_delay_secs_from_env() -> Result<u32, Error> {
    let preferred = env::var(HEALTH_CHECK_DELAY_ENV)
        .ok()
        .map(|v| health_check_delay_secs_from_str(&v, HEALTH_CHECK_DELAY_ENV));
    let deprecated = env::var(HEALTH_CHECK_DELAY_SECS_ENV).ok().map(|v| {
        v.trim().parse::<u32>().map_err(|_| {
            Error::Config(format!("Cannot parse {HEALTH_CHECK_DELAY_SECS_ENV} as u32").into())
        })
    });
    Ok(pick_health_check_delay(
        preferred,
        HEALTH_CHECK_DELAY_ENV,
        deprecated,
        HEALTH_CHECK_DELAY_SECS_ENV,
    )?
    .unwrap_or(30))
}

/// `HQL_WAL_SIZE`, or the 2 MiB default when unset. A malformed value leaves `0`, which
/// `is_valid` refuses naming the variable (`029` B-5).
fn wal_size_from_env_value(value: Option<&str>) -> u32 {
    match value {
        None => 2 * 1024 * 1024,
        Some(v) => v.trim().parse().unwrap_or(0),
    }
}

/// `HQL_LOG_SYNC`, or `ImmediateAsync` when unset. A malformed value is logged and leaves
/// `IntervalMillis(0)`, which `is_valid` refuses naming the variable: the same policy as
/// `HQL_WAL_SIZE`, because the environment constructor cannot return an error.
fn log_sync_from_env_value(value: Option<&str>) -> hiqlite_wal::LogSync {
    match value {
        None => hiqlite_wal::LogSync::ImmediateAsync,
        Some(v) => hiqlite_wal::LogSync::try_from(v.trim()).unwrap_or_else(|err| {
            error!("Cannot parse HQL_LOG_SYNC '{v}': {err}");
            hiqlite_wal::LogSync::IntervalMillis(0)
        }),
    }
}

impl From<&str> for Node {
    fn from(s: &str) -> Self {
        let (id, rest) = s
            .trim()
            .split_once(' ')
            .expect("invalid format for HQL_NODES");
        let (addr_raft, addr_api) = rest.split_once(' ').expect("invalid format for HQL_NODES");

        let id = id
            .parse::<u64>()
            .expect("Cannot parse Node ID from HQL_NODES to u64");

        Self {
            id,
            addr_raft: addr_raft.trim().to_string(),
            addr_api: addr_api.trim().to_string(),
        }
    }
}

impl Node {
    pub fn parse_from_env(env_var: &str) -> Vec<Self> {
        let mut res = Vec::with_capacity(3);
        let value = env::var(env_var).unwrap_or_else(|_| panic!("{env_var} does not exist"));

        for line in value.lines() {
            if !line.is_empty() {
                res.push(Self::from(line))
            }
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Node, NodeConfig};
    use hiqlite_wal::LogSync;

    /// A malformed `HQL_WAL_SIZE` used to panic inside `NodeConfig::default()`, in every
    /// consumer that built a configuration. It now leaves `0`, and validation names it. Driven
    /// through `is_valid` rather than the environment, which is process-wide (`009` D-3).
    #[test]
    fn a_wal_size_of_zero_is_refused_by_name() {
        let mut c = NodeConfig {
            node_id: 1,
            nodes: vec![Node {
                id: 1,
                addr_raft: "localhost:8100".into(),
                addr_api: "localhost:8200".into(),
            }],
            wal_size: 0,
            ..Default::default()
        };
        let err = c.is_valid().expect_err("a zero wal_size must be refused");
        assert!(err.to_string().contains("HQL_WAL_SIZE"), "got: {err}");
        c.wal_size = 8 * 1024 - 1;
        assert!(
            c.is_valid().is_err(),
            "below the WAL's minimum must be refused"
        );
        c.wal_size = 8 * 1024;
        let err = c
            .is_valid()
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            !err.contains("wal_size"),
            "the minimum itself is accepted, got: {err}"
        );
    }

    fn valid_config() -> NodeConfig {
        NodeConfig {
            node_id: 1,
            nodes: vec![Node {
                id: 1,
                addr_raft: "localhost:8100".into(),
                addr_api: "localhost:8200".into(),
            }],
            secret_raft: "a".repeat(16),
            secret_api: "b".repeat(16),
            #[cfg(any(feature = "dashboard", feature = "s3"))]
            enc_keys: cryptr::EncKeys {
                enc_key_active: "test".to_string(),
                enc_keys: vec![("test".to_string(), vec![0_u8; 32])],
            },
            #[cfg(feature = "dashboard")]
            password_dashboard: None,
            ..Default::default()
        }
    }

    /// F-035 (`044` B-9): the environment constructor now reads `HQL_LOG_SYNC` and
    /// `HQL_WAL_SIZE`. Driven through the value parsers rather than the process environment
    /// (`009` D-3).
    #[test]
    fn the_env_route_reads_log_sync_and_refuses_a_malformed_value_by_name() {
        assert_eq!(log_sync_from_env_value(None), LogSync::ImmediateAsync);
        assert_eq!(
            log_sync_from_env_value(Some("immediate")),
            LogSync::Immediate
        );
        assert_eq!(
            log_sync_from_env_value(Some("interval_200")),
            LogSync::IntervalMillis(200)
        );

        let mut c = valid_config();
        assert!(c.is_valid().is_ok());
        c.wal_sync = log_sync_from_env_value(Some("sometimes"));
        let err = c
            .is_valid()
            .expect_err("a malformed HQL_LOG_SYNC must be refused");
        assert!(err.to_string().contains("HQL_LOG_SYNC"), "got: {err}");

        // `interval_0` parses, and would panic the WAL's ticker; it is refused the same way.
        c.wal_sync = log_sync_from_env_value(Some("interval_0"));
        assert!(c.is_valid().is_err());

        assert_eq!(wal_size_from_env_value(None), 2 * 1024 * 1024);
        assert_eq!(wal_size_from_env_value(Some("65536")), 65536);
        assert_eq!(wal_size_from_env_value(Some("two megs")), 0);
        let from_env = include_str!("config.rs");
        assert!(
            !from_env.contains(
                &[
                    "wal_sync: hiqlite_wal::LogSync::",
                    "ImmediateAsync,\n            wal_size: 2"
                ]
                .concat()
            ),
            "the environment constructor must not hardcode the WAL settings"
        );
    }

    /// `044` B-10: upstream 0.15.0's duration syntax for the health-check delay.
    #[test]
    fn the_health_check_delay_accepts_upstreams_duration_syntax() {
        use std::time::Duration;
        assert_eq!(parse_duration("30"), Some(Duration::from_secs(30)));
        assert_eq!(parse_duration("120s"), Some(Duration::from_secs(120)));
        assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
        assert_eq!(parse_duration("1h"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_duration("1d"), Some(Duration::from_secs(86_400)));
        assert_eq!(parse_duration("1w"), Some(Duration::from_secs(604_800)));
        assert_eq!(parse_duration("1y"), Some(Duration::from_secs(31_536_000)));
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("-5s"), None);
        assert_eq!(parse_duration("5x"), None);
        // Upstream's byte split panics here; this is a clean `None`.
        assert_eq!(parse_duration("5\u{20ac}"), None);

        assert_eq!(health_check_delay_secs_from_str("2m", "k").unwrap(), 120);
        let err = health_check_delay_secs_from_str("soon", "HQL_HEALTH_CHECK_DELAY").unwrap_err();
        assert!(
            err.to_string().contains("HQL_HEALTH_CHECK_DELAY"),
            "got: {err}"
        );
        assert!(health_check_delay_secs_from_str("200y", "k").is_err());
    }

    /// `044` B-10: the preferred name wins over the deprecated one; the deprecated one on its
    /// own still works; a malformed value that was not chosen is not an error.
    #[test]
    fn the_preferred_health_check_delay_name_wins_over_the_deprecated_one() {
        let bad = || Err(crate::Error::Config("bad".into()));
        assert_eq!(
            pick_health_check_delay(None, "new", None, "old").unwrap(),
            None
        );
        assert_eq!(
            pick_health_check_delay(Some(Ok(5)), "new", None, "old").unwrap(),
            Some(5)
        );
        assert_eq!(
            pick_health_check_delay(None, "new", Some(Ok(7)), "old").unwrap(),
            Some(7)
        );
        assert_eq!(
            pick_health_check_delay(Some(Ok(5)), "new", Some(Ok(7)), "old").unwrap(),
            Some(5)
        );
        assert_eq!(
            pick_health_check_delay(Some(Ok(5)), "new", Some(bad()), "old").unwrap(),
            Some(5)
        );
        assert!(pick_health_check_delay(Some(bad()), "new", Some(Ok(7)), "old").is_err());
        assert!(pick_health_check_delay(None, "new", Some(bad()), "old").is_err());
        assert_eq!(HEALTH_CHECK_DELAY_ENV, "HQL_HEALTH_CHECK_DELAY");
        assert_eq!(HEALTH_CHECK_DELAY_SECS_ENV, "HQL_HEALTH_CHECK_DELAY_SECS");
    }

    #[test]
    fn test_config_from_env() {
        let c = NodeConfig::from_env_file("hiqlite.env");
        println!("{:?}", c);

        assert_eq!(c.node_id, 1);
        assert_eq!(
            c.nodes,
            vec![Node {
                id: 1,
                addr_raft: "localhost:8100".to_string(),
                addr_api: "localhost:8200".to_string(),
            },]
        );
        assert_eq!(c.data_dir, "data");
        assert_eq!(c.filename_db, "hiqlite.db");
        assert!(c.log_statements);

        assert_eq!(c.secret_raft, "SuperSecureSecret1337");
        assert_eq!(c.secret_api, "SuperSecureSecret1337");
        assert!(!c.learner_only);
    }
}
