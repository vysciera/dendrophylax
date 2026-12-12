//! The command-line client: talks to the daemon over its socket and prints JSON.

use std::{io::Read, path::PathBuf, time::Duration};

use hyper::Method;
use serde_json::{Value, json};

use crate::{
    unixhttp::{Body, UnixHttp},
    util::sha256::digest_hex,
};

pub const USAGE: &str = "\
usage: dendrophylax [serve]                      run the daemon
       dendrophylax status
       dendrophylax apps
       dendrophylax app <id> [status|logs [TAIL]|storage|revisions|jobs|releases|secrets]
       dendrophylax apply <id> <spec.json|->        store a spec revision and reconcile
       dendrophylax reconcile <id>                  retry the current revision
       dendrophylax rollback <id> <revision> [--keep-data]
       dendrophylax restart <id>
       dendrophylax snapshot <id> [REASON]
       dendrophylax restore <id> <snapshot>
       dendrophylax reset-data <id> [--no-snapshot]
       dendrophylax release <id> static|source <file.zip> [--version V] [--notes N]
       dendrophylax release <id> image <ref> [--digest sha256:...] [--version V] [--notes N]
       dendrophylax release <id> rm <release>
       dendrophylax clone <id> <new name> [--slug S] [--domain HOST] [--no-secrets]
       dendrophylax secret <id> set <NAME>          (value read from stdin)
       dendrophylax secret <id> rm <NAME>
       dendrophylax jobs [app-id]
       dendrophylax job <id> [events|cancel|wait]
       dendrophylax cleanup
       dendrophylax backup | backups
       dendrophylax verify-backup <dir>
       dendrophylax restore-backup <dir>            (with the daemon stopped)
       dendrophylax version
socket: $DENDROPHYLAX_SOCKET (default /run/dendrophylax/dendrophylax.sock)";

struct Client {
    http: UnixHttp,
}

impl Client {
    async fn call(&self, method: Method, path: &str, body: Body) -> Result<Value, String> {
        let response = self
            .http
            .request(method, path, &[], body, Duration::from_secs(600), 64 << 20)
            .await
            .map_err(|e| e.to_string())?;
        let value: Value = serde_json::from_slice(&response.body).unwrap_or_else(|_| json!(response.text()));
        if response.status.is_success() {
            Ok(value)
        } else {
            let message = value["error"].as_str().map(str::to_string).unwrap_or_else(|| value.to_string());
            Err(format!("{}: {message}", response.status))
        }
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        self.call(Method::GET, path, Body::Empty).await
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        self.call(Method::POST, path, Body::json(&body)).await
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn app_path(id: &str) -> String {
    format!("/v1/applications/{}", crate::docker::client::encode(id))
}

pub async fn run(args: &[String]) -> Result<(), String> {
    let socket = std::env::var("DENDROPHYLAX_SOCKET").unwrap_or_else(|_| "/run/dendrophylax/dendrophylax.sock".into());
    let client = Client {
        http: UnixHttp::new(PathBuf::from(socket), "dendrophylax"),
    };
    let arg = |i: usize| args.get(i).map(String::as_str).ok_or_else(|| USAGE.to_string());
    let output = match arg(0)? {
        "status" => client.get("/v1/status").await?,
        "apps" => client.get("/v1/applications").await?,
        "app" => {
            let base = app_path(arg(1)?);
            match args.get(2).map(String::as_str) {
                None => client.get(&base).await?,
                Some("logs") => {
                    let tail = args.get(3).map(String::as_str).unwrap_or("200");
                    let value = client.get(&format!("{base}/logs?tail={tail}")).await?;
                    print!("{}", value["logs"].as_str().unwrap_or_default());
                    return Ok(());
                }
                Some(view @ ("status" | "storage" | "revisions" | "jobs" | "releases" | "secrets")) => {
                    client.get(&format!("{base}/{view}")).await?
                }
                Some(other) => return Err(format!("unknown view {other:?}\n{USAGE}")),
            }
        }
        "apply" => {
            let id = arg(1)?;
            let source = arg(2)?;
            let text = if source == "-" {
                let mut text = String::new();
                std::io::stdin().read_to_string(&mut text).map_err(|e| e.to_string())?;
                text
            } else {
                std::fs::read_to_string(source).map_err(|e| format!("read {source}: {e}"))?
            };
            let spec: Value = serde_json::from_str(&text).map_err(|e| format!("spec is not JSON: {e}"))?;
            client.call(Method::PUT, &app_path(id), Body::json(&spec)).await?
        }
        "reconcile" => client.post(&format!("{}/reconcile", app_path(arg(1)?)), json!({})).await?,
        "rollback" => {
            let revision: i64 = arg(2)?.parse().map_err(|_| "revision must be a number".to_string())?;
            let restore = !args.iter().any(|a| a == "--keep-data");
            client
                .post(&format!("{}/rollback", app_path(arg(1)?)), json!({"revision": revision, "restore_data": restore}))
                .await?
        }
        "restart" => client.post(&format!("{}/restart", app_path(arg(1)?)), json!({})).await?,
        "snapshot" => {
            let reason = args.get(2..).map(|r| r.join(" ")).unwrap_or_default();
            client.post(&format!("{}/snapshots", app_path(arg(1)?)), json!({"reason": reason})).await?
        }
        "restore" => {
            client
                .post(&format!("{}/snapshots/{}/restore", app_path(arg(1)?), crate::docker::client::encode(arg(2)?)), json!({}))
                .await?
        }
        "reset-data" => {
            let snapshot_first = !args.iter().any(|a| a == "--no-snapshot");
            client
                .post(&format!("{}/data/reset", app_path(arg(1)?)), json!({"snapshot_first": snapshot_first}))
                .await?
        }
        "release" => {
            let base = app_path(arg(1)?);
            let version = flag(args, "--version");
            let notes = flag(args, "--notes");
            match arg(2)? {
                "rm" => {
                    let release = crate::docker::client::encode(arg(3)?);
                    client.call(Method::DELETE, &format!("{base}/releases/{release}"), Body::Empty).await?;
                    json!({"deleted": arg(3)?})
                }
                kind @ ("static" | "source") => {
                    let file = arg(3)?;
                    let bytes = std::fs::read(file).map_err(|e| format!("read {file}: {e}"))?;
                    let sha = digest_hex(&bytes);
                    let mut path = format!("{base}/releases/archive?kind={kind}&sha256={sha}");
                    if let Some(version) = version {
                        path.push_str(&format!("&version={}", crate::docker::client::encode(&version)));
                    }
                    if let Some(notes) = notes {
                        path.push_str(&format!("&notes={}", crate::docker::client::encode(&notes)));
                    }
                    let body = Body::Bytes { content_type: "application/zip", data: bytes.into() };
                    client.call(Method::POST, &path, body).await?
                }
                "image" => {
                    client
                        .post(
                            &format!("{base}/releases/image"),
                            json!({"image": arg(3)?, "digest": flag(args, "--digest"), "version": version, "notes": notes}),
                        )
                        .await?
                }
                other => return Err(format!("unknown release kind {other:?}\n{USAGE}")),
            }
        }
        "secret" => {
            let base = app_path(arg(1)?);
            let name = arg(3)?;
            match arg(2)? {
                "set" => {
                    let mut value = String::new();
                    std::io::stdin().read_to_string(&mut value).map_err(|e| e.to_string())?;
                    let value = value.strip_suffix('\n').unwrap_or(&value).to_string();
                    client
                        .call(Method::PUT, &format!("{base}/secrets/{name}"), Body::json(&json!({"value": value})))
                        .await?
                }
                "rm" => client.call(Method::DELETE, &format!("{base}/secrets/{name}"), Body::Empty).await?,
                other => return Err(format!("unknown secret action {other:?}\n{USAGE}")),
            }
        }
        "jobs" => match args.get(1) {
            Some(app) => client.get(&format!("{}/jobs?limit=100", app_path(app))).await?,
            None => client.get("/v1/jobs?limit=100").await?,
        },
        "job" => {
            let id = crate::docker::client::encode(arg(1)?);
            match args.get(2).map(String::as_str) {
                None => client.get(&format!("/v1/jobs/{id}")).await?,
                Some("events") => client.get(&format!("/v1/jobs/{id}/events?limit=1000")).await?,
                Some("cancel") => client.post(&format!("/v1/jobs/{id}/cancel"), json!({})).await?,
                Some("wait") => return follow(&client, &id).await,
                Some(other) => return Err(format!("unknown job action {other:?}\n{USAGE}")),
            }
        }
        "cleanup" => client.post("/v1/cleanup", json!({})).await?,
        "clone" => {
            let domains: Vec<Value> = args
                .windows(2)
                .filter(|w| w[0] == "--domain")
                .map(|w| json!({"hostname": w[1], "primary": true}))
                .take(1)
                .collect();
            client
                .post(
                    &format!("{}/clone", app_path(arg(1)?)),
                    json!({
                        "name": arg(2)?,
                        "slug": flag(args, "--slug"),
                        "domains": domains,
                        "copy_secrets": !args.iter().any(|a| a == "--no-secrets"),
                    }),
                )
                .await?
        }
        "backup" => client.post("/v1/backups", json!({})).await?,
        "backups" => client.get("/v1/backups").await?,
        "verify-backup" => {
            let manifest = crate::backup::verify(std::path::Path::new(arg(1)?))?;
            json!({"verified": arg(1)?, "manifest": manifest})
        }
        "restore-backup" => {
            if client.get("/v1/status").await.is_ok() {
                return Err("stop the daemon first: sudo systemctl stop dendrophylax".into());
            }
            let config = crate::config::Config::from_env()?;
            let restored = crate::backup::restore(std::path::Path::new(arg(1)?), &config.database_path())?;
            json!({"restored": restored})
        }
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            return Ok(());
        }
        other => return Err(format!("unknown command {other:?}\n{USAGE}")),
    };
    println!("{}", serde_json::to_string_pretty(&output).unwrap_or_default());
    Ok(())
}

/// Prints a job's events as they arrive, until it finishes.
async fn follow(client: &Client, id: &str) -> Result<(), String> {
    let mut after = 0;
    loop {
        let events = client.get(&format!("/v1/jobs/{id}/events?after={after}&limit=1000")).await?;
        for event in events["events"].as_array().into_iter().flatten() {
            after = event["id"].as_i64().unwrap_or(after);
            println!(
                "[{}] {}: {}",
                event["level"].as_str().unwrap_or(""),
                event["stage"].as_str().unwrap_or(""),
                event["message"].as_str().unwrap_or("")
            );
        }
        let job = client.get(&format!("/v1/jobs/{id}")).await?;
        let status = job["job"]["status"].as_str().unwrap_or("");
        if !matches!(status, "queued" | "running") {
            println!("{status}: {}", job["job"]["message"].as_str().unwrap_or(""));
            return if status == "succeeded" { Ok(()) } else { Err(format!("job {status}")) };
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
