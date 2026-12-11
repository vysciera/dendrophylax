//! Starts the real binary against a fake Docker daemon and Caddy admin socket,
//! and drives it with the CLI.

use std::{
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

use axum::{Json, Router, http::StatusCode, routing::{get, post}};
use serde_json::{Value, json};
use tokio::net::UnixListener;

fn serve(socket: &Path, app: Router) {
    let listener = UnixListener::bind(socket).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

fn cli(env: &[(&str, String)], args: &[&str], stdin: Option<&str>) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dendrophylax"));
    command.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    if let Some(input) = stdin {
        use std::io::Write;
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    } else {
        drop(child.stdin.take());
    }
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
    (output.status.success(), text)
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_serves_the_cli_and_shuts_down_cleanly() {
    let dir = std::env::temp_dir().join(format!("dph-e2e-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("run")).unwrap();
    let docker_socket = dir.join("run/docker.sock");
    let caddy_socket = dir.join("run/caddy.sock");
    serve(
        &docker_socket,
        Router::new()
            .route("/version", get(|| async { Json(json!({"Version": "27.0.0", "ApiVersion": "1.47", "MinAPIVersion": "1.24"})) }))
            .route("/v1.44/images/{name}/json", get(|| async { Json(json!({"Id": "sha256:x", "Config": {}})) }))
            .route("/v1.44/events", get(|| async { "" }))
            .fallback(|| async { (StatusCode::NOT_FOUND, Json(json!({"message": "not in this fake"}))) }),
    );
    serve(&caddy_socket, Router::new().route("/load", post(|| async { StatusCode::OK })));

    let socket = dir.join("run/dendrophylax.sock");
    let at = |p: &str| dir.join(p).to_string_lossy().into_owned();
    let env = vec![
        ("DENDROPHYLAX_SOCKET", socket.to_string_lossy().into_owned()),
        ("DENDROPHYLAX_STATE_DIR", at("state")),
        ("DENDROPHYLAX_DATA_ROOT", at("data")),
        ("DENDROPHYLAX_CADDY_ROOT", at("caddy")),
        ("DENDROPHYLAX_DOCKER_SOCKET", docker_socket.to_string_lossy().into_owned()),
        ("DENDROPHYLAX_CADDY_ADMIN_SOCKET", caddy_socket.to_string_lossy().into_owned()),
    ];
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_dendrophylax"));
    for (key, value) in &env {
        daemon.env(key, value);
    }
    let mut daemon = daemon.stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();

    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(socket.exists(), "daemon did not start");
    assert_eq!(std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777, 0o660);
    assert_eq!(std::fs::metadata(dir.join("state")).unwrap().permissions().mode() & 0o777, 0o700);

    let env_ref = env.clone();
    let run = move |args: Vec<&'static str>, stdin: Option<&'static str>| {
        let env = env_ref.clone();
        tokio::task::spawn_blocking(move || cli(&env, &args, stdin))
    };

    let (ok, out) = run(vec!["status"], None).await.unwrap();
    assert!(ok, "{out}");
    let status: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(status["status"], "ok");
    assert_eq!(status["host"]["docker"]["version"], "27.0.0");

    let app = "app_0123456789abcdef01234567";
    let (ok, out) = run(vec!["release", app, "image", "ghcr.io/vysciera/flowerpress:1", "--version", "1"], None).await.unwrap();
    assert!(ok, "{out}");
    let (ok, out) = run(vec!["secret", app, "set", "TOKEN"], Some("value\n")).await.unwrap();
    assert!(ok, "{out}");
    let (ok, out) = run(vec!["app", app, "secrets"], None).await.unwrap();
    assert!(ok && out.contains("TOKEN") && !out.contains("value\""), "{out}");
    let (ok, out) = run(vec!["apps"], None).await.unwrap();
    assert!(ok && out.contains("\"applications\": []"), "{out}");
    let (ok, out) = run(vec!["app", app], None).await.unwrap();
    assert!(!ok && out.contains("404"), "{out}");
    let (ok, out) = run(vec!["bogus"], None).await.unwrap();
    assert!(!ok && out.contains("usage:"), "{out}");
    // Caddy got the management route at startup.
    assert!(std::fs::read_to_string(dir.join("caddy/sites/dendrophylax-managed.caddy")).unwrap().contains("apps.localhost {"));

    unsafe { libc_kill(daemon.id() as i32, 15) };
    let status = tokio::task::spawn_blocking(move || daemon.wait()).await.unwrap().unwrap();
    assert!(status.success(), "daemon exited with {status:?}");
    assert!(!socket.exists(), "socket was not removed");
    std::fs::remove_dir_all(dir).unwrap();
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, signal: i32) -> i32;
}
