//! Exercises the hand-written Engine API client against a fake daemon on a
//! Unix socket.

use std::{collections::BTreeMap, sync::{Arc, Mutex}};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use dendrophylax::docker::{
    ContainerSpec, Docker, RegistryAuth, client::EngineClient,
};
use serde_json::{Value, json};
use tokio::{net::UnixListener, sync::mpsc};

#[derive(Default)]
struct Seen {
    created: Option<(String, Value)>,
    auth: Option<String>,
    connected: Option<(String, Value)>,
}

fn frame(stream: u8, text: &str) -> Vec<u8> {
    let mut out = vec![stream, 0, 0, 0];
    out.extend_from_slice(&(text.len() as u32).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    out
}

async fn serve() -> (EngineClient, Arc<Mutex<Seen>>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("dph-docker-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("docker.sock");
    let seen = Arc::new(Mutex::new(Seen::default()));

    let created = Arc::clone(&seen);
    let pulled = Arc::clone(&seen);
    let connected = Arc::clone(&seen);
    let app = Router::new()
        .route("/version", get(|| async { Json(json!({"Version": "27.3.1", "ApiVersion": "1.47", "MinAPIVersion": "1.24"})) }))
        .route("/v1.44/containers/{name}/json", get(|Path(name): Path<String>| async move {
            if name == "missing" {
                return (StatusCode::NOT_FOUND, Json(json!({"message": "No such container: missing"}))).into_response();
            }
            Json(json!({
                "Id": "abc123", "Name": format!("/{name}"), "RestartCount": 2,
                "Config": {"Image": "img:1", "Labels": {"io.dendrophylax.app": "app_x"}},
                "State": {"Status": "running", "Running": true, "StartedAt": "2026-12-11T00:00:00Z",
                          "ExitCode": 0, "Error": "", "Health": {"Status": "healthy"}}
            })).into_response()
        }))
        .route("/v1.44/containers/create", post(move |Query(q): Query<BTreeMap<String, String>>, Json(body): Json<Value>| {
            let seen = Arc::clone(&created);
            async move {
                seen.lock().unwrap().created = Some((q["name"].clone(), body));
                (StatusCode::CREATED, Json(json!({"Id": "new-id", "Warnings": []})))
            }
        }))
        .route("/v1.44/networks/{name}/connect", post(move |Path(name): Path<String>, Json(body): Json<Value>| {
            let seen = Arc::clone(&connected);
            async move {
                seen.lock().unwrap().connected = Some((name, body));
                StatusCode::OK
            }
        }))
        .route("/v1.44/containers/{name}/start", post(|| async { StatusCode::NOT_MODIFIED }))
        .route("/v1.44/containers/{name}/logs", get(|| async {
            let mut body = frame(1, "out line\n");
            body.extend(frame(2, "err line\n"));
            Response::new(Body::from(body))
        }))
        .route("/v1.44/images/create", post(move |headers: HeaderMap, Query(q): Query<BTreeMap<String, String>>| {
            let seen = Arc::clone(&pulled);
            async move {
                seen.lock().unwrap().auth = headers.get("x-registry-auth").map(|v| v.to_str().unwrap().to_string());
                let body = if q["fromImage"] == "ghcr.io/private/app:1" {
                    "{\"status\":\"Pulling from private/app\",\"id\":\"1\"}\n{\"status\":\"Download complete\",\"id\":\"layer\"}\n".to_string()
                } else {
                    "{\"status\":\"Pulling\"}\n{\"errorDetail\":{\"message\":\"denied\"},\"error\":\"denied\"}\n".to_string()
                };
                Response::new(Body::from(body))
            }
        }))
        .route("/v1.44/images/{name}", axum::routing::delete(|Path(name): Path<String>| async move {
            if name == "busy:1" {
                (StatusCode::CONFLICT, Json(json!({"message": "image is being used"})))
            } else {
                (StatusCode::OK, Json(json!([])))
            }
        }))
        .route("/v1.44/events", get(|| async {
            let lines = "{\"Type\":\"container\",\"Action\":\"start\",\"Actor\":{\"ID\":\"a\",\"Attributes\":{\"name\":\"x\"}}}\n\
                         {\"Type\":\"container\",\"Action\":\"die\",\"Actor\":{\"ID\":\"a\",\"Attributes\":{\"name\":\"x\"}}}\n";
            Response::new(Body::from(lines))
        }));

    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (EngineClient::new(&socket), seen, dir)
}

#[tokio::test]
async fn talks_to_the_engine_api() {
    let (client, seen, dir) = serve().await;

    let version = client.version().await.unwrap();
    assert_eq!(version.api_version, "1.47");

    let container = client.inspect_container("dendrophylax-x").await.unwrap().unwrap();
    assert_eq!(container.name, "dendrophylax-x");
    assert!(container.running);
    assert_eq!(container.health.as_deref(), Some("healthy"));
    assert_eq!(container.labels["io.dendrophylax.app"], "app_x");
    assert!(client.inspect_container("missing").await.unwrap().is_none());

    let spec = ContainerSpec { image: "img:1".into(), network: "n".into(), ..ContainerSpec::default() };
    assert_eq!(client.create_container("dendrophylax-x", &spec).await.unwrap(), "new-id");
    let (name, body) = seen.lock().unwrap().created.clone().unwrap();
    assert_eq!(name, "dendrophylax-x");
    assert_eq!(body["HostConfig"]["ReadonlyRootfs"], true);

    client.connect_network("dphnet-x", "caddy", &["apps.example.com"]).await.unwrap();
    let (network, body) = seen.lock().unwrap().connected.clone().unwrap();
    assert_eq!(network, "dphnet-x");
    assert_eq!(body, json!({"Container": "caddy", "EndpointConfig": {"Aliases": ["apps.example.com"]}}));

    // 304 Not Modified (already started) is success.
    client.start_container("dendrophylax-x").await.unwrap();

    let logs = client.logs("dendrophylax-x", 10).await.unwrap();
    assert_eq!(logs, "out line\nerr line\n");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let auth = RegistryAuth { username: "u".into(), password: "p".into(), server: "ghcr.io".into() };
    client.pull_image("ghcr.io/private/app:1", Some(&auth), tx).await.unwrap();
    assert!(seen.lock().unwrap().auth.is_some());
    assert_eq!(rx.recv().await.unwrap(), "1 Pulling from private/app");

    let (tx, _rx) = mpsc::unbounded_channel();
    let error = client.pull_image("denied:1", None, tx).await.unwrap_err();
    assert!(error.message.contains("denied"), "{error}");

    assert!(client.remove_image("old:1").await.unwrap());
    assert!(!client.remove_image("busy:1").await.unwrap());

    let (tx, mut rx) = mpsc::channel(8);
    client.events("io.dendrophylax.managed=true", tx).await.unwrap();
    assert_eq!(rx.recv().await.unwrap().action, "start");
    assert_eq!(rx.recv().await.unwrap().action, "die");

    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn reports_a_missing_daemon() {
    let client = EngineClient::new("/nonexistent/docker.sock");
    let error = client.version().await.unwrap_err();
    assert!(error.message.contains("docker API"), "{error}");
}
