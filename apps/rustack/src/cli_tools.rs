//! First-class CLI subcommands (`doctor`, `env`, `bench`, `chaos run`, `replay`).
//!
//! Keeps zero-arg server startup 100% backward compatible while turning the
//! single `rustack` binary into an all-in-one AWS simulation, benchmark, and
//! chaos engineering tool.

use std::{
    net::TcpListener as StdTcpListener,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rustack_core::{faults::FaultRuleSpec, physics::PhysicsProfile};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;

const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:4566";

/// Subcommand arguments parsed from CLI argv.
#[derive(Debug, PartialEq)]
pub(crate) enum Subcommand {
    /// Inspect host readiness and print benchmark tuning recommendations.
    Doctor,
    /// Print shell `export` lines for AWS SDKs targeting Rustack.
    Env {
        endpoint: String,
        region: String,
        tls: bool,
    },
    /// Built-in high-concurrency AWS workload benchmark runner.
    Bench {
        workload: String,
        endpoint: String,
        concurrency: usize,
        duration_secs: u64,
    },
    /// Execute a declarative YAML/JSON chaos scenario and verify invariants.
    ChaosRun {
        scenario_path: PathBuf,
        endpoint: String,
        admin_token: Option<String>,
    },
    /// Replay a recorded JSONL request trace against a target Rustack endpoint.
    Replay {
        trace_path: PathBuf,
        endpoint: String,
        speed: f64,
    },
}

/// Dispatch one parsed [`Subcommand`].
pub(crate) async fn run_subcommand(cmd: Subcommand) -> Result<()> {
    match cmd {
        Subcommand::Doctor => run_doctor().await,
        Subcommand::Env {
            endpoint,
            region,
            tls,
        } => {
            run_env(&endpoint, &region, tls);
            Ok(())
        }
        Subcommand::Bench {
            workload,
            endpoint,
            concurrency,
            duration_secs,
        } => run_bench(&workload, &endpoint, concurrency, duration_secs).await,
        Subcommand::ChaosRun {
            scenario_path,
            endpoint,
            admin_token,
        } => run_chaos_scenario(&scenario_path, &endpoint, admin_token.as_deref()).await,
        Subcommand::Replay {
            trace_path,
            endpoint,
            speed,
        } => run_replay(&trace_path, &endpoint, speed).await,
    }
}

async fn run_doctor() -> Result<()> {
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let port_4566_free = StdTcpListener::bind("127.0.0.1:4566").is_ok();
    let docker_socket_present = Path::new("/var/run/docker.sock").exists();
    let ready_running = if port_4566_free {
        false
    } else {
        http_request(DEFAULT_ENDPOINT, Method::GET, "/_health/ready", &[], None)
            .await
            .is_ok_and(|(st, _)| st == StatusCode::OK)
    };

    let report = serde_json::json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "cpuCores": cpus,
        "port4566Free": port_4566_free,
        "rustackRunningOn4566": ready_running,
        "dockerSocketPresent": docker_socket_present,
        "recommendations": [
            "Use `rustack --profile benchmark --enable-faults` for high-concurrency load/chaos runs.",
            "Raise open file descriptors before >1024-connection tests: `ulimit -n 65536`.",
            "Enable `--physics aws_realistic` to uncover hot-partition throttling and eventual consistency races.",
            "Use `eval \"$(rustack env)\"` to configure AWS CLI/SDK endpoints in one command."
        ]
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn run_env(endpoint: &str, region: &str, tls: bool) {
    let effective = if tls && endpoint.starts_with("http://") {
        endpoint.replacen("http://", "https://", 1)
    } else {
        endpoint.to_owned()
    };
    println!("export AWS_ENDPOINT_URL=\"{effective}\"");
    println!("export AWS_REGION=\"{region}\"");
    println!("export AWS_DEFAULT_REGION=\"{region}\"");
    println!("export AWS_ACCESS_KEY_ID=\"test\"");
    println!("export AWS_SECRET_ACCESS_KEY=\"test\"");
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BenchReport {
    workload: String,
    endpoint: String,
    concurrency: usize,
    duration_secs: f64,
    total_requests: u64,
    ok_requests: u64,
    throttled_requests: u64,
    error_requests: u64,
    rps: f64,
    p50_us: u64,
    p95_us: u64,
    p99_us: u64,
    benchmark_distorted: Option<bool>,
}

async fn run_bench(
    workload: &str,
    endpoint: &str,
    concurrency: usize,
    duration_secs: u64,
) -> Result<()> {
    let workers = concurrency.clamp(1, 256);
    let secs = duration_secs.clamp(1, 300);

    // Ensure target table / bucket exists (idempotent setup).
    setup_bench_resources(endpoint, workload).await?;

    let ok = Arc::new(AtomicU64::new(0));
    let throttled = Arc::new(AtomicU64::new(0));
    let errors = Arc::new(AtomicU64::new(0));
    let deadline = Instant::now() + Duration::from_secs(secs);
    let started = Instant::now();

    let mut handles = Vec::with_capacity(workers);
    for wid in 0..workers {
        let ep = endpoint.to_owned();
        let wl = workload.to_owned();
        let ok_c = Arc::clone(&ok);
        let thr_c = Arc::clone(&throttled);
        let err_c = Arc::clone(&errors);
        handles.push(tokio::spawn(async move {
            bench_worker(wid, &ep, &wl, deadline, &ok_c, &thr_c, &err_c).await
        }));
    }

    let mut all_lats = Vec::new();
    for h in handles {
        if let Ok(mut sub) = h.await {
            all_lats.append(&mut sub);
        }
    }
    let elapsed = started.elapsed().as_secs_f64().max(0.001);
    all_lats.sort_unstable();

    let ok_total = ok.load(Ordering::Relaxed);
    let thr_total = throttled.load(Ordering::Relaxed);
    let err_total = errors.load(Ordering::Relaxed);
    let total = ok_total + thr_total + err_total;
    #[allow(clippy::cast_precision_loss)]
    let rps = (total as f64) / elapsed;

    // Query benchmark validity guard on the target server if available.
    let distorted = http_request(endpoint, Method::GET, "/_rustack/health/guard", &[], None)
        .await
        .ok()
        .and_then(|(st, body)| {
            (st == StatusCode::OK)
                .then(|| serde_json::from_slice::<serde_json::Value>(&body).ok())
                .flatten()
                .and_then(|v| {
                    v.get("benchmarkDistorted")
                        .and_then(serde_json::Value::as_bool)
                })
        });

    let report = BenchReport {
        workload: workload.to_owned(),
        endpoint: endpoint.to_owned(),
        concurrency: workers,
        duration_secs: elapsed,
        total_requests: total,
        ok_requests: ok_total,
        throttled_requests: thr_total,
        error_requests: err_total,
        rps,
        p50_us: percentile(&all_lats, 0.50),
        p95_us: percentile(&all_lats, 0.95),
        p99_us: percentile(&all_lats, 0.99),
        benchmark_distorted: distorted,
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

async fn setup_bench_resources(endpoint: &str, workload: &str) -> Result<()> {
    if workload.starts_with("ddb") || workload == "mixed" {
        let create_tbl = serde_json::json!({
            "TableName": "rustack_bench",
            "AttributeDefinitions": [
                {"AttributeName": "pk", "AttributeType": "S"},
                {"AttributeName": "sk", "AttributeType": "N"}
            ],
            "KeySchema": [
                {"AttributeName": "pk", "KeyType": "HASH"},
                {"AttributeName": "sk", "KeyType": "RANGE"}
            ],
            "BillingMode": "PAY_PER_REQUEST"
        });
        let _ = http_request(
            endpoint,
            Method::POST,
            "/",
            &[
                ("content-type", "application/x-amz-json-1.0"),
                ("x-amz-target", "DynamoDB_20120810.CreateTable"),
            ],
            Some(Bytes::from(serde_json::to_vec(&create_tbl)?)),
        )
        .await?;
    }
    if workload.starts_with("s3") || workload == "mixed" {
        let _ = http_request(endpoint, Method::PUT, "/rustack-bench", &[], None).await?;
    }
    Ok(())
}

async fn bench_worker(
    wid: usize,
    endpoint: &str,
    workload: &str,
    deadline: Instant,
    ok: &AtomicU64,
    throttled: &AtomicU64,
    errors: &AtomicU64,
) -> Vec<u64> {
    let mut lats = Vec::with_capacity(4096);
    let mut seq: u64 = 0;
    let payload_4k = Bytes::from(vec![b'A'; 4096]);
    let mut conn = KeepAliveClient::connect(endpoint).await.ok();

    while Instant::now() < deadline {
        seq = seq.wrapping_add(1);
        let t0 = Instant::now();
        if conn.is_none() {
            conn = KeepAliveClient::connect(endpoint).await.ok();
        }
        let res = if let Some(ref mut client) = conn {
            match workload {
                "ddb-hot-partition" => {
                    let body = format!(
                        r#"{{"TableName":"rustack_bench","Item":{{"pk":{{"S":"hot#0"}},"sk":{{"N":"{seq}"}},"w":{{"N":"{wid}"}}}}}}"#
                    );
                    client
                        .request(
                            Method::POST,
                            "/",
                            &[
                                ("content-type", "application/x-amz-json-1.0"),
                                ("x-amz-target", "DynamoDB_20120810.PutItem"),
                            ],
                            Some(Bytes::from(body)),
                        )
                        .await
                }
                "s3-objects" => {
                    let key = format!("/rustack-bench/w{wid}/obj-{}.bin", seq % 256);
                    let method = if seq.is_multiple_of(3) {
                        Method::PUT
                    } else {
                        Method::GET
                    };
                    let body = if method == Method::PUT {
                        Some(payload_4k.clone())
                    } else {
                        None
                    };
                    client.request(method, &key, &[], body).await
                }
                _ => {
                    let pk = format!("p#{}", (wid as u64).wrapping_add(seq) % 500);
                    let body = format!(
                        r#"{{"TableName":"rustack_bench","Item":{{"pk":{{"S":"{pk}"}},"sk":{{"N":"{seq}"}},"pad":{{"S":"benchmark-payload"}}}}}}"#
                    );
                    client
                        .request(
                            Method::POST,
                            "/",
                            &[
                                ("content-type", "application/x-amz-json-1.0"),
                                ("x-amz-target", "DynamoDB_20120810.PutItem"),
                            ],
                            Some(Bytes::from(body)),
                        )
                        .await
                }
            }
        } else {
            Err(anyhow::anyhow!("unable to connect"))
        };
        let elapsed_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
        lats.push(elapsed_us);
        match res {
            Ok((st, _)) if st.is_success() => {
                ok.fetch_add(1, Ordering::Relaxed);
            }
            Ok((st, body))
                if st == StatusCode::TOO_MANY_REQUESTS
                    || st == StatusCode::SERVICE_UNAVAILABLE
                    || body
                        .windows(b"ProvisionedThroughputExceeded".len())
                        .any(|w| w == b"ProvisionedThroughputExceeded") =>
            {
                throttled.fetch_add(1, Ordering::Relaxed);
            }
            Ok(_) => {
                errors.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                // Reconnect on broken keep-alive socket.
                conn = None;
                errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    lats
}

struct KeepAliveClient {
    authority: String,
    sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    conn_task: tokio::task::JoinHandle<()>,
}

impl KeepAliveClient {
    async fn connect(endpoint: &str) -> Result<Self> {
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

    async fn request(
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChaosScenarioFile {
    #[serde(default = "default_scenario_name")]
    name: String,
    #[serde(default)]
    seed: Option<u64>,
    #[serde(default)]
    physics: Option<PhysicsProfile>,
    #[serde(default)]
    clock_advance_seconds: Option<i64>,
    #[serde(default)]
    faults: Vec<FaultRuleSpec>,
    #[serde(default)]
    assertions: ChaosAssertions,
}

fn default_scenario_name() -> String {
    "unnamed-chaos-scenario".to_owned()
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChaosAssertions {
    #[serde(default)]
    max_internal_overload: Option<u64>,
    #[serde(default)]
    min_stale_reads: Option<u64>,
    #[serde(default)]
    max_projected_monthly_usd: Option<f64>,
    #[serde(default)]
    require_no_distortion: bool,
}

async fn run_chaos_scenario(
    scenario_path: &Path,
    endpoint: &str,
    admin_token: Option<&str>,
) -> Result<()> {
    let raw = tokio::fs::read_to_string(scenario_path)
        .await
        .with_context(|| format!("read chaos scenario {}", scenario_path.display()))?;
    let scenario: ChaosScenarioFile = if scenario_path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    {
        serde_json::from_str(&raw).context("parse JSON chaos scenario")?
    } else {
        config::Config::builder()
            .add_source(config::File::from_str(&raw, config::FileFormat::Yaml))
            .build()
            .context("parse YAML chaos scenario")?
            .try_deserialize()
            .context("deserialize YAML chaos scenario")?
    };

    let mut auth_headers: Vec<(&str, &str)> = vec![("content-type", "application/json")];
    if let Some(tok) = admin_token {
        auth_headers.push(("x-rustack-admin-token", tok));
    }

    if let Some(profile) = scenario.physics {
        let body = serde_json::to_vec(&serde_json::json!({ "profile": profile }))?;
        let (st, resp) = http_request(
            endpoint,
            Method::PUT,
            "/_rustack/physics",
            &auth_headers,
            Some(Bytes::from(body)),
        )
        .await?;
        anyhow::ensure!(
            st.is_success(),
            "failed to apply physics profile ({st}): {}",
            String::from_utf8_lossy(&resp)
        );
    }

    if !scenario.faults.is_empty() {
        let body = serde_json::to_vec(&serde_json::json!({
            "seed": scenario.seed,
            "rules": scenario.faults,
        }))?;
        let (st, resp) = http_request(
            endpoint,
            Method::POST,
            "/_rustack/faults/scenarios",
            &auth_headers,
            Some(Bytes::from(body)),
        )
        .await?;
        anyhow::ensure!(
            st.is_success(),
            "failed to install chaos faults ({st}): {}",
            String::from_utf8_lossy(&resp)
        );
    }

    if let Some(secs) = scenario.clock_advance_seconds {
        let body = serde_json::to_vec(&serde_json::json!({ "seconds": secs, "reapTtl": true }))?;
        let (st, resp) = http_request(
            endpoint,
            Method::POST,
            "/_rustack/clock/advance",
            &auth_headers,
            Some(Bytes::from(body)),
        )
        .await?;
        anyhow::ensure!(
            st.is_success(),
            "failed to advance virtual clock ({st}): {}",
            String::from_utf8_lossy(&resp)
        );
    }

    let failures = verify_chaos_assertions(endpoint, &auth_headers, &scenario.assertions).await?;
    let summary = serde_json::json!({
        "scenario": scenario.name,
        "endpoint": endpoint,
        "installedFaults": scenario.faults.len(),
        "passed": failures.is_empty(),
        "failures": failures,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    if !failures.is_empty() {
        bail!(
            "chaos scenario assertions failed ({} failures)",
            failures.len()
        );
    }
    Ok(())
}

async fn verify_chaos_assertions(
    endpoint: &str,
    headers: &[(&str, &str)],
    assertions: &ChaosAssertions,
) -> Result<Vec<String>> {
    let mut failures = Vec::new();
    let (_, guard_raw) = http_request(
        endpoint,
        Method::GET,
        "/_rustack/health/guard",
        headers,
        None,
    )
    .await?;
    let guard_json: serde_json::Value = serde_json::from_slice(&guard_raw).unwrap_or_default();

    if let Some(max_ov) = assertions.max_internal_overload {
        let actual = guard_json
            .get("internalOverloadTotal")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if actual > max_ov {
            failures.push(format!(
                "internalOverloadTotal {actual} exceeded maxInternalOverload {max_ov}"
            ));
        }
    }
    if assertions.require_no_distortion
        && guard_json
            .get("benchmarkDistorted")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    {
        failures.push(format!(
            "benchmarkDistorted=true (reasons: {})",
            guard_json.get("reasons").cloned().unwrap_or_default()
        ));
    }
    if let Some(min_stale) = assertions.min_stale_reads {
        let (_, phys_raw) =
            http_request(endpoint, Method::GET, "/_rustack/physics", headers, None).await?;
        let phys_json: serde_json::Value = serde_json::from_slice(&phys_raw).unwrap_or_default();
        let actual = phys_json
            .get("staleReadsTotal")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if actual < min_stale {
            failures.push(format!(
                "staleReadsTotal {actual} below minStaleReads {min_stale}"
            ));
        }
    }
    if let Some(max_usd) = assertions.max_projected_monthly_usd {
        let (_, fin_raw) = http_request(
            endpoint,
            Method::GET,
            "/_rustack/finops/report",
            headers,
            None,
        )
        .await?;
        let fin_json: serde_json::Value = serde_json::from_slice(&fin_raw).unwrap_or_default();
        let actual = fin_json
            .get("projectedMonthlyUsd")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        if actual > max_usd {
            failures.push(format!(
                "projectedMonthlyUsd {actual:.2} exceeded maxProjectedMonthlyUsd {max_usd:.2}"
            ));
        }
    }
    Ok(failures)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplayLine {
    method: String,
    path: String,
    #[serde(default)]
    timestamp_ms: i64,
}

async fn run_replay(trace_path: &Path, endpoint: &str, speed: f64) -> Result<()> {
    let raw = tokio::fs::read_to_string(trace_path)
        .await
        .with_context(|| format!("read trace file {}", trace_path.display()))?;
    let speed = if speed.is_finite() && speed > 0.0 {
        speed
    } else {
        1.0
    };
    let mut prev_ts: Option<i64> = None;
    let mut replayed = 0u64;
    let mut ok = 0u64;

    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let entry: ReplayLine = serde_json::from_str(line)
            .with_context(|| format!("parse JSONL trace line: {line}"))?;
        if let Some(prev) = prev_ts
            && entry.timestamp_ms > prev
        {
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss
            )]
            let sleep_ms = ((entry.timestamp_ms - prev) as f64 / speed).min(5_000.0) as u64;
            if sleep_ms > 0 {
                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
            }
        }
        prev_ts = Some(entry.timestamp_ms);
        let method = Method::from_bytes(entry.method.as_bytes()).unwrap_or(Method::GET);
        replayed += 1;
        if http_request(endpoint, method, &entry.path, &[], None)
            .await
            .is_ok_and(|(st, _)| st.is_success())
        {
            ok += 1;
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "traceFile": trace_path.display().to_string(),
            "endpoint": endpoint,
            "speed": speed,
            "replayed": replayed,
            "ok": ok,
        }))?
    );
    Ok(())
}

async fn http_request(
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

fn percentile(sorted: &[u64], p: f64) -> u64 {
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
