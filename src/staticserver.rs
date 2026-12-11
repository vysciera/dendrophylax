//! `dendrophylax serve-static`: the web server inside the static image. Serves
//! an immutable release from `SITE_ROOT`, falling back to `index.html` for
//! unknown paths (single-page apps). No directory listings, GET and HEAD only.

use std::path::{Component, Path, PathBuf};

use axum::{
    Router,
    body::Body,
    http::{HeaderValue, Method, Request, Response, StatusCode, header},
};

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::var("SITE_ROOT").unwrap_or_else(|_| "/site".into());
    let addr = std::env::var("ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let root = PathBuf::from(root).canonicalize()?;
    if !root.join("index.html").is_file() {
        return Err(format!("{} has no index.html", root.display()).into());
    }
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!(%addr, root = %root.display(), "serving static release");
    axum::serve(listener, router(root))
        .with_graceful_shutdown(async {
            use tokio::signal::unix::{SignalKind, signal};
            let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
            tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
        })
        .await?;
    Ok(())
}

pub fn router(root: PathBuf) -> Router {
    Router::new().fallback(move |request: Request<Body>| {
        let root = root.clone();
        async move { serve(&root, request).await }
    })
}

async fn serve(root: &Path, request: Request<Body>) -> Response<Body> {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        let mut response = plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
        response.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        return response;
    }
    let file = resolve(root, request.uri().path()).unwrap_or_else(|| root.join("index.html"));
    let head = request.method() == Method::HEAD;
    match tokio::fs::read(&file).await {
        Ok(bytes) => {
            let length = bytes.len();
            let mut response = Response::new(if head { Body::empty() } else { Body::from(bytes) });
            let headers = response.headers_mut();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type(&file)));
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
            headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
            response
        }
        Err(_) => plain(StatusCode::NOT_FOUND, "not found"),
    }
}

/// Maps a request path to a file inside `root`, or `None` to fall back.
fn resolve(root: &Path, request_path: &str) -> Option<PathBuf> {
    let decoded = percent_decode(request_path)?;
    let mut relative = PathBuf::new();
    for component in Path::new(&decoded).components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    let mut candidate = root.join(&relative);
    if candidate.is_dir() {
        candidate = candidate.join("index.html");
    }
    // Refuse anything that resolves outside the release (symlinks).
    let real = candidate.canonicalize().ok()?;
    (real.starts_with(root) && real.is_file()).then_some(real)
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = value.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let text = String::from_utf8(out).ok()?;
    (!text.contains('\0')).then_some(text)
}

fn plain(status: StatusCode, text: &'static str) -> Response<Body> {
    let mut response = Response::new(Body::from(text));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    response
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("txt") => "text/plain; charset=utf-8",
        Some("xml") => "application/xml",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        Some("pdf") => "application/pdf",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use tower::ServiceExt;

    fn site() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dph-site-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("index.html"), "<root>").unwrap();
        std::fs::write(dir.join("assets/app.js"), "js").unwrap();
        std::fs::write(dir.join("docs/index.html"), "<docs>").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", dir.join("escape")).unwrap();
        dir.canonicalize().unwrap()
    }

    async fn get(root: &Path, method: &str, path: &str) -> (StatusCode, String, String) {
        let response = router(root.to_path_buf())
            .oneshot(Request::builder().method(method).uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let kind = response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        let body = String::from_utf8(to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        (status, kind, body)
    }

    #[tokio::test]
    async fn serves_files_indexes_and_spa_fallback() {
        let root = site();
        assert_eq!(get(&root, "GET", "/").await.2, "<root>");
        let (_, kind, body) = get(&root, "GET", "/assets/app.js").await;
        assert_eq!((kind.as_str(), body.as_str()), ("text/javascript; charset=utf-8", "js"));
        assert_eq!(get(&root, "GET", "/docs/").await.2, "<docs>");
        assert_eq!(get(&root, "GET", "/some/client/route").await.2, "<root>");
        assert_eq!(get(&root, "GET", "/%61ssets/app.js").await.2, "js");
    }

    #[tokio::test]
    async fn never_leaves_the_release() {
        let root = site();
        assert_eq!(get(&root, "GET", "/../../etc/passwd").await.2, "<root>");
        assert_eq!(get(&root, "GET", "/escape").await.2, "<root>");
        assert_eq!(get(&root, "GET", "/%2e%2e/%2e%2e/etc/passwd").await.2, "<root>");
        let (status, _, _) = get(&root, "POST", "/").await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        let (status, _, body) = get(&root, "HEAD", "/").await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, ""));
        std::fs::remove_dir_all(root).unwrap();
    }
}
