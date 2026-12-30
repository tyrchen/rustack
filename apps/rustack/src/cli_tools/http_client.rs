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
        if tokio::time::timeout(Duration::from_secs(10), self.sender.ready())
            .await
            .context("connection ready timeout")?
            .is_err()
        {
            // Idle keep-alive socket was closed before sending; reconnect once safely.
            *self = Self::connect(&self.authority).await?;
            tokio::time::timeout(Duration::from_secs(10), self.sender.ready())
                .await
                .context("connection ready timeout")??;
        }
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

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use http::Response;
    use hyper::{server::conn::http1, service::service_fn};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn test_should_reuse_keep_alive_connection_across_back_to_back_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = http1::Builder::new()
                .keep_alive(true)
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(|req| async move {
                        let path = req.uri().path().to_owned();
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(path))))
                    }),
                )
                .await;
        });

        let endpoint = format!("http://{addr}");
        let mut client = KeepAliveClient::connect(&endpoint).await.unwrap();
        for i in 0..32 {
            let path = format!("/step/{i}");
            let (status, body) = client
                .request(Method::POST, &path, &[], Some(Bytes::from_static(b"{}")))
                .await
                .expect("back-to-back keep-alive request must succeed");
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body.as_ref(), path.as_bytes());
        }
        drop(client);
        let _ = server.await;
    }

    #[tokio::test]
    async fn test_should_reconnect_when_server_closes_keep_alive_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let _ = http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(
                        TokioIo::new(stream),
                        service_fn(|_| async move {
                            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                        }),
                    )
                    .await;
            }
        });

        let endpoint = format!("http://{addr}");
        let mut client = KeepAliveClient::connect(&endpoint).await.unwrap();
        let (st1, b1) = client
            .request(Method::GET, "/one", &[], None)
            .await
            .unwrap();
        assert_eq!(st1, StatusCode::OK);
        assert_eq!(b1.as_ref(), b"ok");
        let (st2, b2) = client
            .request(Method::GET, "/two", &[], None)
            .await
            .unwrap();
        assert_eq!(st2, StatusCode::OK);
        assert_eq!(b2.as_ref(), b"ok");
        drop(client);
        let _ = server.await;
    }
}
