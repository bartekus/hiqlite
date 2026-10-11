//! Bounded N=1 S3 restore probe. Each phase runs in a separate release-build process.
use hiqlite::{Client, LogSync, Node, NodeConfig, start_node};
use std::time::Duration;

fn main() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let result =
        runtime.block_on(async { tokio::time::timeout(Duration::from_secs(90), run()).await });
    let code = match result {
        Ok(Ok(())) => 0,
        Ok(Err(error)) => {
            eprintln!("S3 probe failed: {error}");
            1
        }
        Err(_) => {
            eprintln!("S3 probe exceeded its 90-second bound");
            2
        }
    };
    // A broken shutdown must not hold runtime destruction indefinitely.
    std::process::exit(code);
}

async fn count(client: &Client) -> Result<i64, Box<dyn std::error::Error>> {
    let mut rows = client
        .query_consistent("SELECT count(*) AS n FROM s3_probe", vec![])
        .await?;
    Ok(rows[0].try_get("n")?)
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        return Err(
            "usage: s3-restore-probe <prepare|restored|repeat|missing|preserved> <data-dir> <object-file>"
                .into(),
        );
    }
    let s3 = hiqlite::s3::S3Config::try_from_env_checked()?.ok_or("S3 config missing")?;
    let config = NodeConfig {
        node_id: 1,
        nodes: vec![Node {
            id: 1,
            addr_api: "127.0.0.1:29411".into(),
            addr_raft: "127.0.0.1:29412".into(),
        }],
        data_dir: args[2].clone().into(),
        wal_sync: LogSync::Immediate,
        secret_api: "s3-probe-local-api-only".into(),
        secret_raft: "s3-probe-local-raft-only".into(),
        enc_keys: cryptr::EncKeys::from_env()?,
        s3_config: Some(s3.clone()),
        ..Default::default()
    };
    if args[1] == "missing" {
        return match start_node(config).await {
            Err(hiqlite::Error::S3(message))
                if message.contains("404") || message.contains("NoSuchKey") =>
            {
                println!("S3_PROBE_PHASE_OK missing_object_refused");
                Ok(())
            }
            Err(error) => Err(format!("wrong refusal for missing object: {error}").into()),
            Ok(client) => {
                client.shutdown().await?;
                Err("missing object was accepted".into())
            }
        };
    }
    let client = start_node(config).await?;
    match args[1].as_str() {
        "prepare" => {
            client
                .execute("CREATE TABLE s3_probe (id INTEGER PRIMARY KEY)", vec![])
                .await?;
            client
                .execute("INSERT INTO s3_probe VALUES (1)", vec![])
                .await?;
            client.backup().await?;
            // Observe completed object publication rather than assume background upload finished.
            let object = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let objects = s3.bucket.list("", None).await?;
                    if let Some(object) = objects.iter().flat_map(|p| &p.contents).next() {
                        return Ok::<_, Box<dyn std::error::Error>>(object.key.clone());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await??;
            std::fs::write(&args[3], object)?;
            client
                .execute("INSERT INTO s3_probe VALUES (2)", vec![])
                .await?;
            assert_eq!(count(&client).await?, 2);
        }
        "restored" => {
            assert_eq!(
                count(&client).await?,
                1,
                "backup must roll back post-backup writes"
            );
            client
                .execute("INSERT INTO s3_probe VALUES (3)", vec![])
                .await?;
            assert_eq!(count(&client).await?, 2);
        }
        "repeat" | "preserved" => {
            assert_eq!(
                count(&client).await?,
                2,
                "later writes must survive restart"
            );
            let mut row = client
                .query_raw_one("SELECT id FROM s3_probe WHERE id = 3", vec![])
                .await?;
            assert_eq!(
                row.try_get::<i64>("id")?,
                3,
                "completed restore must not replay"
            );
        }
        _ => return Err("unknown phase".into()),
    }
    client.shutdown().await?;
    println!("S3_PROBE_PHASE_OK {}", args[1]);
    Ok(())
}
