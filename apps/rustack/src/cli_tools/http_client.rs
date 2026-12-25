//! Lightweight HTTP/1.1 keep-alive and one-shot client utilities for CLI subcommands.

use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

pub(super) struct KeepAliveClient {
    authority: String,
    sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    conn_task: tokio::task::JoinHandle<()>,
}

impl KeepAliveClient {
    pub(super) async fn connect(endpoint: &str) -> Result<Self> {
        let stripped = endpoint
            .strip_prefix("http://")
            .or_else(|| endpoint.strip_prefix("https://"))
            .unwrap_or(endpoint);
        let authority = stripped
            .split('/')
            .next()
            .unwrap_or("127.0.0.1:4566")
            .to_owned();
        let stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(&authority))
            .await
            .context("connect timeout")?
            .with_context(|| format!("connect to {authority}"))?;
        let _ = stream.set_nodelay(true);
        let (sender, conn) = hyper::client::conn::http1::Builder::new()
            .handshake(TokioIo::new(stream))
            .await
            .context("HTTP handshake")?;
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(Self {
            authority,
            sender,
            conn_task,
        })
    }

    pub(super) async fn request(
        &mut self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Bytes>,
    ) -> Result<(StatusCode, Bytes)> {
        let mut req_builder = Request::builder()
            .method(method)
            .uri(path)
            .header("host", &self.authority)
            .header("connection", "keep-alive");
        for (k, v) in headers {
            req_builder = req_builder.header(*k, *v);
        }
        let req = req_builder.body(Full::new(body.unwrap_or_default()))?;
        let resp = tokio::time::timeout(Duration::from_secs(10), self.sender.send_request(req))
            .await
            .context("request timeout")??;
        let status = resp.status();
        let bytes = resp.into_body().collect().await?.to_bytes();
        Ok((status, bytes))
    }
}

impl Drop for KeepAliveClient {
    fn drop(&mut self) {
        self.conn_task.abort();
    }
}

pub(super) async fn http_request(
    endpoint: &str,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Bytes>,
) -> Result<(StatusCode, Bytes)> {
    let stripped = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .unwrap_or(endpoint);
    let authority = stripped.split('/').next().unwrap_or("127.0.0.1:4566");
    let stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(authority))
        .await
        .context("connect timeout")?
        .with_context(|| format!("connect to {authority}"))?;
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(stream))
        .await
        .context("HTTP handshake")?;
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut req_builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", authority);
    for (k, v) in headers {
        req_builder = req_builder.header(*k, *v);
    }
    let payload = body.unwrap_or_default();
    let req = req_builder.body(Full::new(payload))?;
    let resp = tokio::time::timeout(Duration::from_secs(10), sender.send_request(req))
        .await
        .context("request timeout")??;
    let status = resp.status();
    let bytes = resp.into_body().collect().await?.to_bytes();
    conn_task.abort();
    Ok((status, bytes))
}

pub(super) fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}
