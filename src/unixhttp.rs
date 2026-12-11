//! A minimal HTTP/1.1 client over a Unix socket, on hyper's connection-level
//! API. Used for the Docker Engine API, Caddy's admin API, and the CLI.

use std::{path::PathBuf, time::Duration};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Method, Request, StatusCode, body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use thiserror::Error;
use tokio::net::UnixStream;

#[derive(Debug, Error)]
pub enum UnixHttpError {
    #[error("connect to {path}: {source}")]
    Connect {
        path: String,
        source: std::io::Error,
    },
    #[error("http: {0}")]
    Http(#[from] hyper::Error),
    #[error("request: {0}")]
    Request(#[from] hyper::http::Error),
    #[error("timed out after {0:?}")]
    Timeout(Duration),
    #[error("response body exceeds {0} bytes")]
    TooLarge(usize),
}

impl UnixHttpError {
    /// True when nothing is listening (socket missing or refusing).
    pub fn is_unavailable(&self) -> bool {
        matches!(
            self,
            Self::Connect { source, .. }
                if matches!(source.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused)
        )
    }
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: StatusCode,
    pub body: Bytes,
}

impl Response {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

#[derive(Debug, Clone)]
pub struct UnixHttp {
    socket: PathBuf,
    host: &'static str,
}

/// A request body: none, or bytes with a content type.
pub enum Body {
    Empty,
    Bytes { content_type: &'static str, data: Bytes },
}

impl Body {
    pub fn json(value: &impl serde::Serialize) -> Self {
        Self::Bytes {
            content_type: "application/json",
            data: Bytes::from(serde_json::to_vec(value).expect("JSON serialization")),
        }
    }
}

impl UnixHttp {
    pub fn new(socket: impl Into<PathBuf>, host: &'static str) -> Self {
        Self {
            socket: socket.into(),
            host,
        }
    }

    pub fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    /// Sends a request and starts reading the response; the caller streams the body.
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Body,
    ) -> Result<hyper::Response<Incoming>, UnixHttpError> {
        let stream = UnixStream::connect(&self.socket)
            .await
            .map_err(|source| UnixHttpError::Connect {
                path: self.socket.display().to_string(),
                source,
            })?;
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::debug!(%error, "unix http connection closed with an error");
            }
        });

        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", self.host);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = match body {
            Body::Empty => request.body(Full::new(Bytes::new()))?,
            Body::Bytes { content_type, data } => {
                request.header("content-type", content_type).body(Full::new(data))?
            }
        };
        Ok(sender.send_request(request).await?)
    }

    /// Sends a request and reads the whole response, up to `limit` bytes.
    pub async fn request(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Body,
        timeout: Duration,
        limit: usize,
    ) -> Result<Response, UnixHttpError> {
        let work = async {
            let response = self.send(method, path, headers, body).await?;
            let status = response.status();
            let body = read_limited(response.into_body(), limit).await?;
            Ok(Response { status, body })
        };
        tokio::time::timeout(timeout, work)
            .await
            .map_err(|_| UnixHttpError::Timeout(timeout))?
    }
}

/// Reads a body completely, failing past `limit` bytes.
pub async fn read_limited(mut body: Incoming, limit: usize) -> Result<Bytes, UnixHttpError> {
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        if let Ok(data) = frame?.into_data() {
            if out.len() + data.len() > limit {
                return Err(UnixHttpError::TooLarge(limit));
            }
            out.extend_from_slice(&data);
        }
    }
    Ok(Bytes::from(out))
}

/// Splits a streamed body into lines (newline-delimited JSON streams).
pub struct LineReader {
    body: Incoming,
    buffer: Vec<u8>,
    done: bool,
}

impl LineReader {
    pub fn new(body: Incoming) -> Self {
        Self {
            body,
            buffer: Vec::new(),
            done: false,
        }
    }

    pub async fn next_line(&mut self) -> Result<Option<String>, UnixHttpError> {
        loop {
            if let Some(position) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=position).collect();
                return Ok(Some(String::from_utf8_lossy(&line).trim_end().to_string()));
            }
            if self.done {
                if self.buffer.is_empty() {
                    return Ok(None);
                }
                let line = std::mem::take(&mut self.buffer);
                return Ok(Some(String::from_utf8_lossy(&line).trim_end().to_string()));
            }
            match self.body.frame().await {
                Some(frame) => {
                    if let Ok(data) = frame?.into_data() {
                        self.buffer.extend_from_slice(&data);
                        if self.buffer.len() > 4 << 20 {
                            return Err(UnixHttpError::TooLarge(4 << 20));
                        }
                    }
                }
                None => self.done = true,
            }
        }
    }
}
