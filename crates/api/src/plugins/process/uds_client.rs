//! HTTP/1.1 client over Unix Domain Socket (bounded JSON RPC, SSE stream, and streaming proxy).

use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode, header};
use futures_util::stream;
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::net::UnixStream;

use super::ProcessError;

pub(crate) const UDS_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const PROXY_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const IDEMPOTENT_RETRY_DELAY: Duration = Duration::from_millis(200);

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct HealthSnapshot {
    pub status: String,
    #[serde(default)]
    pub active_jobs: u64,
}

async fn connect_sender(
    socket_path: &Path,
    retry_on_refused: bool,
) -> Result<hyper::client::conn::http1::SendRequest<Body>, ProcessError> {
    let attempt = tokio::time::timeout(UDS_CONNECT_TIMEOUT, UnixStream::connect(socket_path)).await;
    let stream = match attempt {
        Ok(Ok(stream)) => stream,
        Ok(Err(e))
            if retry_on_refused
                && matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound) =>
        {
            tokio::time::sleep(IDEMPOTENT_RETRY_DELAY).await;
            tokio::time::timeout(UDS_CONNECT_TIMEOUT, UnixStream::connect(socket_path))
                .await
                .map_err(|_| ProcessError::Timeout)?
                .map_err(|err| {
                    ProcessError::Io(format!("uds connect {}: {err}", socket_path.display()))
                })?
        }
        Ok(Err(e)) => {
            return Err(ProcessError::Io(format!(
                "uds connect {}: {e}",
                socket_path.display()
            )));
        }
        Err(_) => return Err(ProcessError::Timeout),
    };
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
    if status != StatusCode::OK {
        return Err(ProcessError::Protocol(format!(
            "{health_path} returned HTTP {}",
            status.as_u16()
        )));
    }
    let snap: HealthSnapshot = serde_json::from_slice(&body)
        .map_err(|e| ProcessError::Protocol(format!("invalid {health_path} JSON: {e}")))?;
    if snap.status != "ok" {
        return Err(ProcessError::NotReady(format!(
            "{health_path} status={}",
            snap.status
        )));
    }
    Ok(snap)
}

pub(crate) async fn send_json_request(
    socket_path: &Path,
    method: Method,
    path_and_query: &str,
    json_body: Option<&[u8]>,
    timeout: Duration,
) -> Result<(StatusCode, Vec<u8>), ProcessError> {
    let idempotent = matches!(method, Method::GET | Method::HEAD);
    tokio::time::timeout(timeout, async {
        let mut sender = connect_sender(socket_path, idempotent).await?;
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

/// Open a streaming SSE/HTTP GET connection over UDS (for `/actions/stream`).
pub(crate) async fn open_sse_stream(
    socket_path: &Path,
    path_and_query: &str,
) -> Result<Incoming, ProcessError> {
    let mut sender = connect_sender(socket_path, false).await?;
    let req = Request::builder()
        .method(Method::GET)
        .uri(path_and_query)
        .header(header::HOST, "localhost")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .map_err(|e| ProcessError::Protocol(format!("build SSE request failed: {e}")))?;
    let resp = tokio::time::timeout(Duration::from_secs(5), sender.send_request(req))
        .await
        .map_err(|_| ProcessError::Timeout)?
        .map_err(|e| ProcessError::Io(format!("uds SSE send failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(ProcessError::Protocol(format!(
            "GET {path_and_query} returned HTTP {}",
            resp.status().as_u16()
        )));
    }
    Ok(resp.into_body())
}

fn wrap_idle_timeout_body(incoming: Incoming, idle_timeout: Duration) -> Body {
    let s = stream::try_unfold(incoming, move |mut body| async move {
        loop {
            match tokio::time::timeout(idle_timeout, body.frame()).await {
                Ok(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        return Ok(Some((data, body)));
                    }
                }
                Ok(Some(Err(err))) => {
                    return Err(std::io::Error::other(format!("uds stream error: {err}")));
                }
                Ok(None) => return Ok(None),
                Err(_) => {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "uds stream idle timeout",
                    ));
                }
            }
        }
    });
    Body::from_stream(s)
}

/// Forward an HTTP request with streaming request and response bodies over UDS.
/// Applies 3s connect timeout, caller-chosen header timeout, 60s per-chunk idle
/// read timeout, and 1 retry after 200ms on `ECONNREFUSED`/`ENOENT` for GET/HEAD.
pub(crate) async fn forward_streaming(
    socket_path: &Path,
    mut req: Request<Body>,
    header_timeout: Duration,
) -> Result<Response<Body>, ProcessError> {
    let idempotent = matches!(*req.method(), Method::GET | Method::HEAD);
    let mut sender = connect_sender(socket_path, idempotent).await?;
    if !req.headers().contains_key(header::HOST) {
        req.headers_mut().insert(
            header::HOST,
            axum::http::HeaderValue::from_static("localhost"),
        );
    }
    let resp = tokio::time::timeout(header_timeout, sender.send_request(req))
        .await
        .map_err(|_| ProcessError::Timeout)?
        .map_err(|e| {
            let mut src: Option<&(dyn std::error::Error + 'static)> = Some(&e);
            while let Some(err) = src {
                if err.is::<http_body_util::LengthLimitError>() {
                    return ProcessError::PayloadTooLarge;
                }
                src = err.source();
            }
            ProcessError::Io(format!("uds proxy send failed: {e}"))
        })?;
    Ok(resp.map(|incoming| wrap_idle_timeout_body(incoming, PROXY_STREAM_IDLE_TIMEOUT)))
}
