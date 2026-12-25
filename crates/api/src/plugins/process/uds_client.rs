//! HTTP/1.1 client over Unix Domain Socket (both bounded JSON RPC and streaming proxy).

use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::net::UnixStream;

use super::ProcessError;

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct HealthSnapshot {
    pub status: String,
    #[serde(default)]
    pub active_jobs: u64,
}

async fn connect_sender(
    socket_path: &Path,
) -> Result<hyper::client::conn::http1::SendRequest<Body>, ProcessError> {
    let stream = UnixStream::connect(socket_path)
        .await
        .map_err(|e| ProcessError::Io(format!("uds connect {}: {e}", socket_path.display())))?;
    let io = TokioIo::new(stream);
    let (sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| ProcessError::Protocol(format!("uds http1 handshake failed: {e}")))?;
    tokio::spawn(async move {
        if let Err(err) = conn.await {
            tracing::debug!(error = %err, "process plugin UDS connection closed");
        }
    });
    Ok(sender)
}

pub(crate) async fn check_health(
    socket_path: &Path,
    health_path: &str,
    timeout: Duration,
) -> Result<HealthSnapshot, ProcessError> {
    let (status, body) =
        send_json_request(socket_path, Method::GET, health_path, None, timeout).await?;
    if !status.is_success() {
        return Err(ProcessError::Protocol(format!(
            "{health_path} returned HTTP {}",
            status.as_u16()
        )));
    }
    serde_json::from_slice(&body)
        .map_err(|e| ProcessError::Protocol(format!("invalid {health_path} JSON: {e}")))
}

pub(crate) async fn send_json_request(
    socket_path: &Path,
    method: Method,
    path_and_query: &str,
    json_body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(StatusCode, Vec<u8>), ProcessError> {
    tokio::time::timeout(timeout, async {
        let mut sender = connect_sender(socket_path).await?;
        let mut builder = Request::builder()
            .method(method)
            .uri(path_and_query)
            .header(header::HOST, "localhost");
        let body = match json_body {
            Some(bytes) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::new(Full::new(Bytes::copy_from_slice(bytes)))
            }
            None => Body::empty(),
        };
        let req = builder
            .body(body)
            .map_err(|e| ProcessError::Protocol(format!("build request failed: {e}")))?;
        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| ProcessError::Io(format!("uds send failed: {e}")))?;
        let status = resp.status();
        let collected = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| ProcessError::Io(format!("uds read body failed: {e}")))?;
        Ok((status, collected.to_bytes().to_vec()))
    })
    .await
    .map_err(|_| ProcessError::Timeout)?
}

/// Forward an HTTP request with streaming request and response bodies over UDS.
pub(crate) async fn forward_streaming(
    socket_path: &Path,
    mut req: Request<Body>,
    header_timeout: Duration,
) -> Result<Response<Body>, ProcessError> {
    let mut sender = tokio::time::timeout(header_timeout, connect_sender(socket_path))
        .await
        .map_err(|_| ProcessError::Timeout)??;
    if !req.headers().contains_key(header::HOST) {
        req.headers_mut().insert(
            header::HOST,
            axum::http::HeaderValue::from_static("localhost"),
        );
    }
    let resp = tokio::time::timeout(header_timeout, sender.send_request(req))
        .await
        .map_err(|_| ProcessError::Timeout)?
        .map_err(|e| ProcessError::Io(format!("uds proxy send failed: {e}")))?;
    Ok(resp.map(Body::new))
}
