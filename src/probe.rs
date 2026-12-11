//! `dendrophylax probe URL [TIMEOUT]`: polls an HTTP endpoint until it answers
//! 2xx or 3xx, or the timeout passes. Runs inside a throwaway container on an
//! application's network during the health gate.

use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{Request, client::conn::http1};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

pub struct Target {
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// Parses `http://host[:port]/path`.
pub fn parse(url: &str) -> Result<Target, String> {
    let rest = url.strip_prefix("http://").ok_or("only http:// URLs can be probed")?;
    let (authority, path) = match rest.find('/') {
        Some(index) => rest.split_at(index),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().map_err(|_| format!("bad port in {url}"))?),
        None => (authority, 80),
    };
    if host.is_empty() || host.contains(['@', ' ']) {
        return Err(format!("bad host in {url}"));
    }
    Ok(Target {
        host: host.to_string(),
        port,
        path: path.to_string(),
    })
}

async fn attempt(target: &Target) -> Result<u16, String> {
    let stream = TcpStream::connect((target.host.as_str(), target.port))
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await.map_err(|e| e.to_string())?;
    tokio::spawn(connection);
    let request = Request::get(&target.path)
        .header("host", format!("{}:{}", target.host, target.port))
        .header("user-agent", "dendrophylax-probe")
        .body(Empty::<Bytes>::new())
        .map_err(|e| e.to_string())?;
    let response = sender.send_request(request).await.map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let _ = response.into_body().collect().await;
    Ok(status)
}

/// Polls until healthy. Returns the status line on success.
pub async fn until_healthy(target: &Target, timeout: Duration) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let per_try = Duration::from_secs(3).min(deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(100)));
        let last = match tokio::time::timeout(per_try, attempt(target)).await {
            Ok(Ok(status)) if (200..400).contains(&status) => return Ok(format!("HTTP {status}")),
            Ok(Ok(status)) => format!("health endpoint returned HTTP {status}"),
            Ok(Err(error)) => error,
            Err(_) => "request timed out".to_string(),
        };
        if Instant::now() >= deadline {
            return Err(last);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub async fn run(args: &[String]) -> i32 {
    let Some(url) = args.first() else {
        eprintln!("usage: dendrophylax probe URL [TIMEOUT_SECONDS]");
        return 2;
    };
    let timeout = args
        .get(1)
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|s| (1..=120).contains(s))
        .unwrap_or(30);
    let target = match parse(url) {
        Ok(target) => target,
        Err(error) => {
            eprintln!("{error}");
            return 2;
        }
    };
    match until_healthy(&target, Duration::from_secs(timeout)).await {
        Ok(line) => {
            println!("{line}");
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::StatusCode, routing::get};

    #[test]
    fn parses_urls() {
        let t = parse("http://dendrophylax-abc:8080/healthz?x=1").unwrap();
        assert_eq!((t.host.as_str(), t.port, t.path.as_str()), ("dendrophylax-abc", 8080, "/healthz?x=1"));
        assert_eq!(parse("http://h").unwrap().path, "/");
        assert!(parse("https://h/").is_err());
        assert!(parse("http://:80/").is_err());
    }

    #[tokio::test]
    async fn waits_for_health_and_reports_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new()
            .route("/ok", get(|| async { "ok" }))
            .route("/bad", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let ok = parse(&format!("http://127.0.0.1:{port}/ok")).unwrap();
        assert_eq!(until_healthy(&ok, Duration::from_secs(2)).await.unwrap(), "HTTP 200");
        let bad = parse(&format!("http://127.0.0.1:{port}/bad")).unwrap();
        let error = until_healthy(&bad, Duration::from_millis(700)).await.unwrap_err();
        assert!(error.contains("HTTP 500"), "{error}");
        let closed = parse("http://127.0.0.1:1/").unwrap();
        assert!(until_healthy(&closed, Duration::from_millis(300)).await.is_err());
    }
}
