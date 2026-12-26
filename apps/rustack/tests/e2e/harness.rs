//! Shared black-box test harness spawning real isolated `rustack` server
//! processes on ephemeral loopback ports with typed `aws-sdk-*` clients and
//! raw HTTP/1.1 helpers.

#![allow(dead_code)]

use std::{
    io::{Cursor, Write},
    net::TcpListener as StdTcpListener,
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use aws_config::{BehaviorVersion, Region, retry::RetryConfig, timeout::TimeoutConfig};
use aws_credential_types::Credentials;
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tempfile::TempDir;
use tokio::{
    net::{TcpListener, TcpStream},
    process::{Child, Command},
};
use uuid::Uuid;
use zip::{ZipWriter, write::SimpleFileOptions};

/// Isolated real `rustack` server process on an ephemeral port.
/// Automatically terminated on `Drop`.
pub struct TestServer {
    child: Child,
    pub endpoint: String,
    pub host_port: String,
    _data_dir: TempDir,
}

impl TestServer {
    /// Spawn a fresh `rustack` server with `--enable-faults` on an ephemeral port.
    pub async fn spawn() -> Self {
        Self::spawn_with(&["--enable-faults"], &[]).await
    }

    /// Spawn a fresh `rustack` server with custom CLI arguments and environment variables.
    /// Retries on transient ephemeral port collisions (`EADDRINUSE`) under heavy test parallelism.
    pub async fn spawn_with(args: &[&str], env_vars: &[(&str, &str)]) -> Self {
        for attempt in 0..8 {
            let port = pick_free_port();
            let host_port = format!("127.0.0.1:{port}");
            let endpoint = format!("http://{host_port}");
            let data_dir = TempDir::new().expect("temp data dir");

            let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustack"));
            cmd.args(args)
                .env("GATEWAY_LISTEN", &host_port)
                .env("DATA_DIR", data_dir.path())
                .env("LOG_LEVEL", "warn")
                .kill_on_drop(true)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            for (k, v) in env_vars {
                cmd.env(k, v);
            }
            let child = cmd.spawn().expect("spawn rustack binary");
            let mut server = Self {
                child,
                endpoint,
                host_port,
                _data_dir: data_dir,
            };
            if server.wait_ready().await {
                return server;
            }
            assert!(
                attempt != 7,
                "rustack test server failed to become healthy at {} after 8 attempts",
                server.endpoint
            );
        }
        unreachable!()
    }

    async fn wait_ready(&mut self) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(Some(_exit)) = self.child.try_wait() {
                return false;
            }
            if let Ok((st, _)) = self
                .raw_http(Method::GET, "/_localstack/health", &[], None)
                .await
                && st == StatusCode::OK
            {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Real `aws-sdk-dynamodb` client configured against this server.
    pub fn ddb(&self) -> aws_sdk_dynamodb::Client {
        aws_sdk_dynamodb::Client::from_conf(
            aws_sdk_dynamodb::Config::builder()
                .behavior_version(BehaviorVersion::latest())
                .region(Region::new("us-east-1"))
                .endpoint_url(&self.endpoint)
                .credentials_provider(test_credentials())
                .retry_config(RetryConfig::disabled())
                .timeout_config(sdk_timeouts())
                .build(),
        )
    }

    /// Real `aws-sdk-s3` client configured against this server (path-style).
    pub fn s3(&self) -> aws_sdk_s3::Client {
        aws_sdk_s3::Client::from_conf(
            aws_sdk_s3::Config::builder()
                .behavior_version(BehaviorVersion::latest())
                .region(Region::new("us-east-1"))
                .endpoint_url(&self.endpoint)
                .force_path_style(true)
                .credentials_provider(test_credentials())
                .retry_config(RetryConfig::disabled())
                .timeout_config(sdk_timeouts())
                .build(),
        )
    }

    /// Real `aws-sdk-sqs` client configured against this server.
    pub fn sqs(&self) -> aws_sdk_sqs::Client {
        aws_sdk_sqs::Client::from_conf(
            aws_sdk_sqs::Config::builder()
                .behavior_version(BehaviorVersion::latest())
                .region(Region::new("us-east-1"))
                .endpoint_url(&self.endpoint)
                .credentials_provider(test_credentials())
                .retry_config(RetryConfig::disabled())
                .timeout_config(sdk_timeouts())
                .build(),
        )
    }

    /// Real `aws-sdk-sfn` client configured against this server.
    pub fn sfn(&self) -> aws_sdk_sfn::Client {
        aws_sdk_sfn::Client::from_conf(
            aws_sdk_sfn::Config::builder()
                .behavior_version(BehaviorVersion::latest())
                .region(Region::new("us-east-1"))
                .endpoint_url(&self.endpoint)
                .credentials_provider(test_credentials())
                .retry_config(RetryConfig::disabled())
                .timeout_config(sdk_timeouts())
                .build(),
        )
    }

    /// Real `aws-sdk-lambda` client configured against this server.
    pub fn lambda(&self) -> aws_sdk_lambda::Client {
        aws_sdk_lambda::Client::from_conf(
            aws_sdk_lambda::Config::builder()
                .behavior_version(BehaviorVersion::latest())
                .region(Region::new("us-east-1"))
                .endpoint_url(&self.endpoint)
                .credentials_provider(test_credentials())
                .retry_config(RetryConfig::disabled())
                .timeout_config(sdk_timeouts())
                .build(),
        )
    }

    /// Send a raw HTTP/1.1 request to this server and return `(status, body)`.
    pub async fn raw_http(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Bytes>,
    ) -> anyhow::Result<(StatusCode, Bytes)> {
        let (st, _, b) = self
            .raw_http_with_headers(method, path, headers, body)
            .await?;
        Ok((st, b))
    }

    /// Send a raw HTTP/1.1 request and return `(status, response_headers, body)`.
    pub async fn raw_http_with_headers(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Bytes>,
    ) -> anyhow::Result<(StatusCode, http::HeaderMap, Bytes)> {
        let stream = TcpStream::connect(&self.host_port).await?;
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        let conn_task = tokio::spawn(async move {
            let _ = conn.await;
        });
        let has_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
        let mut req_builder = Request::builder().method(method).uri(path);
        if !has_host {
            req_builder = req_builder.header("host", &self.host_port);
        }
        for (k, v) in headers {
            req_builder = req_builder.header(*k, *v);
        }
        let req = req_builder.body(Full::new(body.unwrap_or_default()))?;
        let resp =
            tokio::time::timeout(Duration::from_secs(15), sender.send_request(req)).await??;
        let status = resp.status();
        let resp_headers = resp.headers().clone();
        let bytes = resp.into_body().collect().await?.to_bytes();
        conn_task.abort();
        Ok((status, resp_headers, bytes))
    }

    /// Send an AWS JSON 1.0/1.1 target RPC (`x-amz-target`) and parse JSON response.
    pub async fn json_rpc(&self, target: &str, payload: &Value) -> (StatusCode, Value) {
        let (st, bytes) = self
            .raw_http(
                Method::POST,
                "/",
                &[
                    ("x-amz-target", target),
                    ("content-type", "application/x-amz-json-1.1"),
                ],
                Some(Bytes::from(payload.to_string())),
            )
            .await
            .expect("json_rpc transport");
        let parsed = serde_json::from_slice(&bytes).unwrap_or_else(
            |_| serde_json::json!({ "_raw": String::from_utf8_lossy(&bytes).into_owned() }),
        );
        (st, parsed)
    }

    /// Send an AWS JSON 1.0/1.1 target RPC (`x-amz-target`) with extra headers and parse JSON.
    pub async fn json_rpc_with_headers(
        &self,
        target: &str,
        payload: &Value,
        extra_headers: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let mut hdrs = Vec::with_capacity(extra_headers.len() + 2);
        hdrs.push(("x-amz-target", target));
        hdrs.push(("content-type", "application/x-amz-json-1.1"));
        hdrs.extend_from_slice(extra_headers);
        let (st, bytes) = self
            .raw_http(
                Method::POST,
                "/",
                &hdrs,
                Some(Bytes::from(payload.to_string())),
            )
            .await
            .expect("json_rpc_with_headers transport");
        let parsed = serde_json::from_slice(&bytes).unwrap_or_else(
            |_| serde_json::json!({ "_raw": String::from_utf8_lossy(&bytes).into_owned() }),
        );
        (st, parsed)
    }

    /// Send a REST-JSON request signed for `service` (e.g. `"apigateway"`, `"lambda"`).
    pub async fn rest_json(
        &self,
        service: &str,
        method: Method,
        path: &str,
        payload: Option<&Value>,
    ) -> (StatusCode, Value) {
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential=test/20260101/us-east-1/{service}/aws4_request, \
             SignedHeaders=host, Signature=00"
        );
        let body = payload.map(|v| Bytes::from(v.to_string()));
        let (st, bytes) = self
            .raw_http(
                method,
                path,
                &[
                    ("content-type", "application/json"),
                    ("authorization", &auth),
                ],
                body,
            )
            .await
            .expect("rest_json transport");
        let parsed = serde_json::from_slice(&bytes).unwrap_or_else(
            |_| serde_json::json!({ "_raw": String::from_utf8_lossy(&bytes).into_owned() }),
        );
        (st, parsed)
    }

    /// Send a JSON request to a Rustack control-plane endpoint (`/_rustack/...`).
    pub async fn control_json(
        &self,
        method: Method,
        path: &str,
        payload: Option<&Value>,
    ) -> (StatusCode, Value) {
        let body = payload.map(|v| Bytes::from(v.to_string()));
        let (st, bytes) = self
            .raw_http(method, path, &[("content-type", "application/json")], body)
            .await
            .expect("control_json transport");
        let parsed = serde_json::from_slice(&bytes).unwrap_or_else(
            |_| serde_json::json!({ "_raw": String::from_utf8_lossy(&bytes).into_owned() }),
        );
        (st, parsed)
    }

    /// Send an AWS Query (`application/x-www-form-urlencoded`) request scoped to `service`.
    pub async fn form_rpc(&self, service: &str, form_body: &str) -> (StatusCode, String) {
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential=test/20260101/us-east-1/{service}/aws4_request, \
             SignedHeaders=host, Signature=00"
        );
        let (st, bytes) = self
            .raw_http(
                Method::POST,
                "/",
                &[
                    ("content-type", "application/x-www-form-urlencoded"),
                    ("authorization", &auth),
                ],
                Some(Bytes::copy_from_slice(form_body.as_bytes())),
            )
            .await
            .expect("form_rpc transport");
        (st, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Advance the server's virtual `SimClock` by `seconds` (optionally reaping DynamoDB TTL).
    pub async fn advance_clock(&self, seconds: i64, reap_ttl: bool) -> Value {
        let body = serde_json::json!({ "seconds": seconds, "reapTtl": reap_ttl });
        let (st, bytes) = self
            .raw_http(
                Method::POST,
                "/_rustack/clock/advance",
                &[("content-type", "application/json")],
                Some(Bytes::from(body.to_string())),
            )
            .await
            .expect("advance_clock transport");
        assert_eq!(st, StatusCode::OK, "advance_clock failed: {bytes:?}");
        serde_json::from_slice(&bytes).expect("advance_clock json")
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

fn pick_free_port() -> u16 {
    let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local_addr").port()
}

fn test_credentials() -> Credentials {
    Credentials::new(
        "AKIAIOSFODNN7EXAMPLE",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        None,
        None,
        "rustack-e2e",
    )
}

fn sdk_timeouts() -> TimeoutConfig {
    TimeoutConfig::builder()
        .connect_timeout(Duration::from_secs(3))
        .read_timeout(Duration::from_secs(15))
        .operation_timeout(Duration::from_secs(15))
        .build()
}

/// Generate a unique resource suffix for test isolation.
pub fn uid(prefix: &str) -> String {
    format!("{prefix}-{}", &Uuid::new_v4().simple().to_string()[..8])
}

/// Build a valid minimal zip archive suitable for `CreateFunction` with hot-reload dev bridge.
pub fn minimal_lambda_zip() -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    writer
        .start_file(
            "index.js",
            SimpleFileOptions::default().unix_permissions(0o755),
        )
        .expect("start zip file");
    writer
        .write_all(b"exports.handler = async (e) => e;\n")
        .expect("write zip body");
    writer.finish().expect("finish zip").into_inner()
}

/// Captured incoming HTTP request received by a local test mock server (Webhook / Dev Lambda).
#[derive(Debug, Clone)]
pub struct CapturedRequest {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// Spawn a lightweight local HTTP/1.1 server on an ephemeral port using `handler`.
/// Returns `(base_url, captured_requests_handle, join_handle)`.
pub async fn spawn_mock_http_server<F>(
    handler: F,
) -> (
    String,
    Arc<tokio::sync::Mutex<Vec<CapturedRequest>>>,
    tokio::task::JoinHandle<()>,
)
where
    F: Fn(&CapturedRequest) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("mock local_addr");
    let captured = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);
    let handler = Arc::new(handler);

    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let captured_conn = Arc::clone(&captured_bg);
            let handler_conn = Arc::clone(&handler);
            tokio::spawn(async move {
                let svc = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                    let captured_req = Arc::clone(&captured_conn);
                    let handler_req = Arc::clone(&handler_conn);
                    async move {
                        let path = req.uri().path().to_owned();
                        let headers: Vec<(String, String)> = req
                            .headers()
                            .iter()
                            .map(|(k, v)| {
                                (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned())
                            })
                            .collect();
                        let body_bytes = req
                            .into_body()
                            .collect()
                            .await
                            .map(http_body_util::Collected::to_bytes)
                            .unwrap_or_default();
                        let rec = CapturedRequest {
                            path,
                            headers,
                            body: String::from_utf8_lossy(&body_bytes).into_owned(),
                        };
                        let (status, resp_headers, resp_body) = handler_req(&rec);
                        captured_req.lock().await.push(rec);

                        let mut builder = http::Response::builder()
                            .status(status)
                            .header("content-type", "application/json");
                        for (k, v) in resp_headers {
                            builder = builder.header(k, v);
                        }
                        Ok::<_, std::convert::Infallible>(
                            builder
                                .body(Full::new(Bytes::from(resp_body)))
                                .unwrap_or_else(|_| http::Response::new(Full::new(Bytes::new()))),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    (format!("http://{addr}"), captured, task)
}
