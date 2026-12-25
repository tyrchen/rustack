//! First-class CLI subcommands (`doctor`, `env`, `bench`, `chaos run`, `replay`, `tls trust`).
//!
//! Keeps zero-arg server startup 100% backward compatible while turning the
//! single `rustack` binary into an all-in-one AWS simulation, anti-Coordinated-Omission
//! benchmark, golden chaos drill, and trace replay platform.

use std::{
    fmt::Write as _,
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
use rustack_core::{
    faults::{FaultAction, FaultRuleSpec},
    physics::PhysicsProfile,
};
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
    /// Built-in high-concurrency AWS workload benchmark runner (closed-loop or
    /// open-loop constant arrival rate via `--rate <RPS>`).
    Bench {
        workload: String,
        endpoint: String,
        concurrency: usize,
        duration_secs: u64,
        target_rps: Option<u64>,
    },
    /// Execute a declarative YAML/JSON chaos scenario or built-in Golden Preset
    /// and verify invariants, optionally exporting JUnit XML / Markdown CI reports.
    ChaosRun {
        scenario_path: Option<PathBuf>,
        preset: Option<String>,
        endpoint: String,
        admin_token: Option<String>,
        junit_path: Option<PathBuf>,
        markdown_path: Option<PathBuf>,
    },
    /// Replay a recorded JSONL request trace (with `X-Amz-Target` and body)
    /// against a target Rustack endpoint.
    Replay {
        trace_path: PathBuf,
        endpoint: String,
        speed: f64,
    },
    /// Generate a local TLS certificate + key and print OS/SDK trust instructions.
    TlsTrust { dir: PathBuf },
    /// Provision AWS resources from a declarative CloudFormation / SAM / Stack YAML/JSON template.
    Deploy {
        template_path: PathBuf,
        endpoint: String,
        snapshot: Option<String>,
        admin_token: Option<String>,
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
            target_rps,
        } => run_bench(&workload, &endpoint, concurrency, duration_secs, target_rps).await,
        Subcommand::ChaosRun {
            scenario_path,
            preset,
            endpoint,
            admin_token,
            junit_path,
            markdown_path,
        } => {
            run_chaos_scenario(
                scenario_path.as_deref(),
                preset.as_deref(),
                &endpoint,
                admin_token.as_deref(),
                junit_path.as_deref(),
                markdown_path.as_deref(),
            )
            .await
        }
        Subcommand::Replay {
            trace_path,
            endpoint,
            speed,
        } => run_replay(&trace_path, &endpoint, speed).await,
        Subcommand::TlsTrust { dir } => run_tls_trust(&dir).await,
        Subcommand::Deploy {
            template_path,
            endpoint,
            snapshot,
            admin_token,
        } => {
            run_deploy(
                &template_path,
                &endpoint,
                snapshot.as_deref(),
                admin_token.as_deref(),
            )
            .await
        }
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
            "Use `rustack bench --rate 5000 --workload ddb-batch` for open-loop anti-Coordinated-Omission tail-latency tests.",
            "Run `rustack chaos run --preset hot-partition` to execute built-in AWS chaos drills.",
            "Raise open file descriptors before >1024-connection tests: `ulimit -n 65536`.",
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

async fn run_tls_trust(dir: &Path) -> Result<()> {
    let (cert_path, key_path) = crate::tls::generate_local_cert_files(dir).await?;
    let abs_cert = cert_path
        .canonicalize()
        .unwrap_or_else(|_| cert_path.clone());
    let abs_key = key_path.canonicalize().unwrap_or_else(|_| key_path.clone());
    println!("# Generated Rustack local TLS certificate and private key:");
    println!("#   cert: {}", abs_cert.display());
    println!("#   key:  {}", abs_key.display());
    println!();
    println!("# 1. Start Rustack with HTTPS + HTTP/2:");
    println!(
        "RUSTACK_TLS_CERT=\"{}\" RUSTACK_TLS_KEY=\"{}\" rustack",
        abs_cert.display(),
        abs_key.display()
    );
    println!();
    println!("# 2. Trust in AWS CLI / Python / Node / Go SDKs (no sudo required):");
    println!("export AWS_CA_BUNDLE=\"{}\"", abs_cert.display());
    println!("export NODE_EXTRA_CA_CERTS=\"{}\"", abs_cert.display());
    println!("export SSL_CERT_FILE=\"{}\"", abs_cert.display());
    println!();
    println!("# 3. Optional OS-wide trust:");
    if std::env::consts::OS == "macos" {
        println!(
            "sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain \
             \"{}\"",
            abs_cert.display()
        );
    } else {
        println!(
            "sudo cp \"{}\" /usr/local/share/ca-certificates/rustack-local.crt && sudo \
             update-ca-certificates",
            abs_cert.display()
        );
    }
    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct BenchReport {
    workload: String,
    mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_rps: Option<u64>,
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
    p999_us: u64,
    benchmark_distorted: Option<bool>,
}

async fn run_bench(
    workload: &str,
    endpoint: &str,
    concurrency: usize,
    duration_secs: u64,
    target_rps: Option<u64>,
) -> Result<()> {
    let workers = concurrency.clamp(1, 256);
    let secs = duration_secs.clamp(1, 300);

    // Ensure target table / bucket exists (idempotent setup).
    setup_bench_resources(endpoint, workload).await?;

    let ok = Arc::new(AtomicU64::new(0));
    let throttled = Arc::new(AtomicU64::new(0));
    let errors = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let deadline = started + Duration::from_secs(secs);

    let mut handles = Vec::with_capacity(workers);
    for wid in 0..workers {
        let ep = endpoint.to_owned();
        let wl = workload.to_owned();
        let ok_c = Arc::clone(&ok);
        let thr_c = Arc::clone(&throttled);
        let err_c = Arc::clone(&errors);
        handles.push(tokio::spawn(async move {
            bench_worker(
                wid, workers, &ep, &wl, started, deadline, target_rps, &ok_c, &thr_c, &err_c,
            )
            .await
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
        mode: if target_rps.is_some() {
            "open_loop_constant_arrival"
        } else {
            "closed_loop_max_throughput"
        },
        target_rps,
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
        p999_us: percentile(&all_lats, 0.999),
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
        if workload == "ddb-query" || workload == "mixed" {
            for sk in 0..20 {
                let put = format!(
                    r#"{{"TableName":"rustack_bench","Item":{{"pk":{{"S":"q#0"}},"sk":{{"N":"{sk}"}},"v":{{"S":"seed-{sk}"}}}}}}"#
                );
                let _ = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("content-type", "application/x-amz-json-1.0"),
                        ("x-amz-target", "DynamoDB_20120810.PutItem"),
                    ],
                    Some(Bytes::from(put)),
                )
                .await;
            }
        }
    }
    if workload.starts_with("s3") || workload == "mixed" {
        let _ = http_request(endpoint, Method::PUT, "/rustack-bench", &[], None).await?;
    }
    Ok(())
}

fn build_batch_write_payload(wid: usize, seq: u64) -> Bytes {
    let mut out = String::with_capacity(2800);
    out.push_str(r#"{"RequestItems":{"rustack_bench":["#);
    for i in 0..25u64 {
        if i > 0 {
            out.push(',');
        }
        let pk = (wid as u64).wrapping_mul(31).wrapping_add(i) % 500;
        let sk = seq.wrapping_mul(25).wrapping_add(i);
        let _ = write!(
            out,
            r#"{{"PutRequest":{{"Item":{{"pk":{{"S":"p#{pk}"}},"sk":{{"N":"{sk}"}},"pad":{{"S":"bench"}}}}}}}}"#
        );
    }
    out.push_str("]}}");
    Bytes::from(out)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn bench_worker(
    wid: usize,
    workers: usize,
    endpoint: &str,
    workload: &str,
    started: Instant,
    deadline: Instant,
    target_rps: Option<u64>,
    ok: &AtomicU64,
    throttled: &AtomicU64,
    errors: &AtomicU64,
) -> Vec<u64> {
    let mut lats = Vec::with_capacity(4096);
    let mut seq: u64 = 0;
    let payload_4k = Bytes::from(vec![b'A'; 4096]);
    let mut conn = KeepAliveClient::connect(endpoint).await.ok();

    // Open-loop arrival schedule: each worker emits requests at `rate / workers`
    // and records `completed_at - scheduled_at` (eliminating Coordinated Omission).
    let interval = target_rps.map(|rate| {
        #[allow(clippy::cast_precision_loss)]
        let per_worker_secs = (workers as f64) / (rate.max(1) as f64);
        Duration::from_secs_f64(per_worker_secs.max(0.000_001))
    });
    let mut next_scheduled = interval.map(|iv| {
        #[allow(clippy::cast_precision_loss)]
        let stagger = iv.mul_f64((wid as f64) / (workers.max(1) as f64));
        started + stagger
    });

    while Instant::now() < deadline {
        let intended_start = if let (Some(iv), Some(sched)) = (interval, next_scheduled.as_mut()) {
            let s = *sched;
            if s >= deadline {
                break;
            }
            let now = Instant::now();
            if s > now {
                tokio::time::sleep(s - now).await;
            }
            *sched = s + iv;
            s
        } else {
            Instant::now()
        };

        seq = seq.wrapping_add(1);
        if conn.is_none() {
            conn = KeepAliveClient::connect(endpoint).await.ok();
        }
        let res = if let Some(ref mut client) = conn {
            dispatch_bench_request(client, workload, wid, seq, &payload_4k).await
        } else {
            Err(anyhow::anyhow!("unable to connect"))
        };
        let elapsed_us = u64::try_from(intended_start.elapsed().as_micros()).unwrap_or(u64::MAX);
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

#[allow(clippy::too_many_lines)]
async fn dispatch_bench_request(
    client: &mut KeepAliveClient,
    workload: &str,
    wid: usize,
    seq: u64,
    payload_4k: &Bytes,
) -> Result<(StatusCode, Bytes)> {
    const DDB_CT: (&str, &str) = ("content-type", "application/x-amz-json-1.0");
    match workload {
        "ddb-batch" => {
            client
                .request(
                    Method::POST,
                    "/",
                    &[DDB_CT, ("x-amz-target", "DynamoDB_20120810.BatchWriteItem")],
                    Some(build_batch_write_payload(wid, seq)),
                )
                .await
        }
        "ddb-query" => {
            let body = r#"{"TableName":"rustack_bench","KeyConditionExpression":"pk = :p","ExpressionAttributeValues":{":p":{"S":"q#0"}}}"#;
            client
                .request(
                    Method::POST,
                    "/",
                    &[DDB_CT, ("x-amz-target", "DynamoDB_20120810.Query")],
                    Some(Bytes::from_static(body.as_bytes())),
                )
                .await
        }
        "ddb-hot-partition" => {
            let body = format!(
                r#"{{"TableName":"rustack_bench","Item":{{"pk":{{"S":"hot#0"}},"sk":{{"N":"{seq}"}},"w":{{"N":"{wid}"}}}}}}"#
            );
            client
                .request(
                    Method::POST,
                    "/",
                    &[DDB_CT, ("x-amz-target", "DynamoDB_20120810.PutItem")],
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
        "mixed" => match seq % 10 {
            0..=3 => {
                let pk = format!("p#{}", (wid as u64).wrapping_add(seq) % 500);
                let body = format!(
                    r#"{{"TableName":"rustack_bench","Item":{{"pk":{{"S":"{pk}"}},"sk":{{"N":"{seq}"}}}}}}"#
                );
                client
                    .request(
                        Method::POST,
                        "/",
                        &[DDB_CT, ("x-amz-target", "DynamoDB_20120810.PutItem")],
                        Some(Bytes::from(body)),
                    )
                    .await
            }
            4..=6 => {
                let body = r#"{"TableName":"rustack_bench","KeyConditionExpression":"pk = :p","ExpressionAttributeValues":{":p":{"S":"q#0"}}}"#;
                client
                    .request(
                        Method::POST,
                        "/",
                        &[DDB_CT, ("x-amz-target", "DynamoDB_20120810.Query")],
                        Some(Bytes::from_static(body.as_bytes())),
                    )
                    .await
            }
            _ => {
                let key = format!("/rustack-bench/mixed-{wid}-{}.bin", seq % 64);
                let method = if seq.is_multiple_of(2) {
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
        },
        _ => {
            let pk = format!("p#{}", (wid as u64).wrapping_add(seq) % 500);
            let body = format!(
                r#"{{"TableName":"rustack_bench","Item":{{"pk":{{"S":"{pk}"}},"sk":{{"N":"{seq}"}},"pad":{{"S":"benchmark-payload"}}}}}}"#
            );
            client
                .request(
                    Method::POST,
                    "/",
                    &[DDB_CT, ("x-amz-target", "DynamoDB_20120810.PutItem")],
                    Some(Bytes::from(body)),
                )
                .await
        }
    }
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
    #[serde(default)]
    invariants: Vec<BusinessInvariant>,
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

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum BusinessInvariant {
    #[serde(rename_all = "camelCase")]
    DdbTableCount {
        table: String,
        #[serde(default)]
        min_items: Option<u64>,
        #[serde(default)]
        max_items: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    S3ObjectCount {
        bucket: String,
        #[serde(default)]
        min_objects: Option<u64>,
        #[serde(default)]
        max_objects: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    SqsQueueDepth {
        queue_name: String,
        max_messages: u64,
    },
    #[serde(rename_all = "camelCase")]
    HttpProbe {
        method: String,
        path: String,
        expect_status: u16,
    },
}

#[allow(clippy::too_many_lines)]
fn golden_chaos_preset(name: &str) -> Result<ChaosScenarioFile> {
    let base_rule =
        |service: &str, op: Option<&str>, az: Option<&str>, prob: f64, action| FaultRuleSpec {
            service: service.to_owned(),
            operation: op.map(str::to_owned),
            resource: None,
            key_prefix: None,
            region: None,
            az: az.map(str::to_owned),
            probability: Some(prob),
            after: 0,
            count: None,
            start_after_ms: None,
            duration_ms: None,
            action,
        };
    match name {
        "hot-partition" => Ok(ChaosScenarioFile {
            name: "preset:hot-partition".to_owned(),
            seed: Some(42),
            physics: Some(PhysicsProfile::AwsRealistic),
            clock_advance_seconds: None,
            faults: vec![base_rule(
                "dynamodb",
                Some("BatchWriteItem"),
                None,
                0.25,
                FaultAction::PartialBatch {
                    unprocessed_count: 3,
                },
            )],
            assertions: ChaosAssertions {
                require_no_distortion: true,
                max_internal_overload: Some(0),
                ..ChaosAssertions::default()
            },
            invariants: Vec::new(),
        }),
        "az-brownout" => Ok(ChaosScenarioFile {
            name: "preset:az-brownout".to_owned(),
            seed: Some(101),
            physics: Some(PhysicsProfile::AwsRealistic),
            clock_advance_seconds: None,
            faults: vec![
                base_rule(
                    "*",
                    None,
                    Some("us-east-1b"),
                    0.5,
                    FaultAction::Delay { delay_ms: 250 },
                ),
                base_rule(
                    "*",
                    None,
                    Some("us-east-1b"),
                    0.15,
                    FaultAction::Error {
                        code: "ServiceUnavailable".to_owned(),
                        message: Some("Simulated AZ brownout in us-east-1b".to_owned()),
                        status_code: Some(503),
                        cancellation_reason: None,
                    },
                ),
            ],
            assertions: ChaosAssertions {
                max_internal_overload: Some(0),
                ..ChaosAssertions::default()
            },
            invariants: Vec::new(),
        }),
        "eventual-consistency-race" => Ok(ChaosScenarioFile {
            name: "preset:eventual-consistency-race".to_owned(),
            seed: Some(7),
            physics: Some(PhysicsProfile::AwsStressed),
            clock_advance_seconds: None,
            faults: Vec::new(),
            assertions: ChaosAssertions::default(),
            invariants: Vec::new(),
        }),
        "sqs-duplicate-storm" => Ok(ChaosScenarioFile {
            name: "preset:sqs-duplicate-storm".to_owned(),
            seed: Some(99),
            physics: None,
            clock_advance_seconds: None,
            faults: vec![base_rule(
                "sqs",
                Some("DeliverMessage"),
                None,
                0.5,
                FaultAction::SqsDuplicate { copies: 3 },
            )],
            assertions: ChaosAssertions::default(),
            invariants: Vec::new(),
        }),
        "s3-slowdown-cascade" => Ok(ChaosScenarioFile {
            name: "preset:s3-slowdown-cascade".to_owned(),
            seed: Some(55),
            physics: Some(PhysicsProfile::AwsRealistic),
            clock_advance_seconds: None,
            faults: vec![
                base_rule(
                    "s3",
                    Some("PutObject"),
                    None,
                    0.2,
                    FaultAction::Error {
                        code: "SlowDown".to_owned(),
                        message: Some("Please reduce your request rate.".to_owned()),
                        status_code: Some(503),
                        cancellation_reason: None,
                    },
                ),
                base_rule(
                    "s3",
                    Some("GetObject"),
                    None,
                    0.2,
                    FaultAction::BandwidthThrottle {
                        bytes_per_sec: 32_768,
                    },
                ),
            ],
            assertions: ChaosAssertions::default(),
            invariants: Vec::new(),
        }),
        "lambda-cold-start-storm" => Ok(ChaosScenarioFile {
            name: "preset:lambda-cold-start-storm".to_owned(),
            seed: Some(77),
            physics: None,
            clock_advance_seconds: None,
            faults: vec![
                base_rule(
                    "lambda",
                    Some("Invoke"),
                    None,
                    0.5,
                    FaultAction::LambdaColdStart { delay_ms: 800 },
                ),
                base_rule(
                    "lambda",
                    Some("Invoke"),
                    None,
                    0.2,
                    FaultAction::LambdaThrottle429,
                ),
            ],
            assertions: ChaosAssertions::default(),
            invariants: Vec::new(),
        }),
        other => bail!(
            "unknown chaos preset '{other}'; valid presets: hot-partition, az-brownout, \
             eventual-consistency-race, sqs-duplicate-storm, s3-slowdown-cascade, \
             lambda-cold-start-storm"
        ),
    }
}

#[allow(clippy::too_many_lines)]
async fn run_chaos_scenario(
    scenario_path: Option<&Path>,
    preset: Option<&str>,
    endpoint: &str,
    admin_token: Option<&str>,
    junit_path: Option<&Path>,
    markdown_path: Option<&Path>,
) -> Result<()> {
    let scenario: ChaosScenarioFile = if let Some(preset_name) = preset {
        golden_chaos_preset(preset_name)?
    } else if let Some(path) = scenario_path {
        let raw = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("read chaos scenario {}", path.display()))?;
        if path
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
        }
    } else {
        bail!("chaos run requires <scenario.yaml> or --preset <name>");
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

    let mut failures =
        verify_chaos_assertions(endpoint, &auth_headers, &scenario.assertions).await?;
    let inv_failures =
        verify_business_invariants(endpoint, &auth_headers, &scenario.invariants).await?;
    failures.extend(inv_failures);

    if let Some(path) = junit_path {
        write_junit_report(path, &scenario.name, &failures).await?;
    }
    if let Some(path) = markdown_path {
        write_markdown_report(path, &scenario.name, scenario.faults.len(), &failures).await?;
    }

    let summary = serde_json::json!({
        "scenario": scenario.name,
        "endpoint": endpoint,
        "installedFaults": scenario.faults.len(),
        "invariantsChecked": scenario.invariants.len(),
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

#[allow(clippy::too_many_lines)]
async fn verify_business_invariants(
    endpoint: &str,
    headers: &[(&str, &str)],
    invariants: &[BusinessInvariant],
) -> Result<Vec<String>> {
    let mut failures = Vec::new();
    for inv in invariants {
        match inv {
            BusinessInvariant::DdbTableCount {
                table,
                min_items,
                max_items,
            } => {
                let body = serde_json::to_vec(&serde_json::json!({ "TableName": table }))?;
                let (st, raw) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("content-type", "application/x-amz-json-1.0"),
                        ("x-amz-target", "DynamoDB_20120810.DescribeTable"),
                    ],
                    Some(Bytes::from(body)),
                )
                .await?;
                if !st.is_success() {
                    failures.push(format!("invariant ddbTableCount({table}): HTTP {st}"));
                    continue;
                }
                let json: serde_json::Value = serde_json::from_slice(&raw).unwrap_or_default();
                let count = json
                    .pointer("/Table/ItemCount")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                if let Some(min) = min_items
                    && count < *min
                {
                    failures.push(format!(
                        "invariant ddbTableCount({table}): itemCount {count} < minItems {min}"
                    ));
                }
                if let Some(max) = max_items
                    && count > *max
                {
                    failures.push(format!(
                        "invariant ddbTableCount({table}): itemCount {count} > maxItems {max}"
                    ));
                }
            }
            BusinessInvariant::S3ObjectCount {
                bucket,
                min_objects,
                max_objects,
            } => {
                let path = format!("/_rustack/browse/s3/{bucket}");
                let (st, raw) = http_request(endpoint, Method::GET, &path, headers, None).await?;
                if !st.is_success() {
                    failures.push(format!("invariant s3ObjectCount({bucket}): HTTP {st}"));
                    continue;
                }
                let json: serde_json::Value = serde_json::from_slice(&raw).unwrap_or_default();
                let count = json
                    .get("objectCount")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                if let Some(min) = min_objects
                    && count < *min
                {
                    failures.push(format!(
                        "invariant s3ObjectCount({bucket}): objectCount {count} < minObjects {min}"
                    ));
                }
                if let Some(max) = max_objects
                    && count > *max
                {
                    failures.push(format!(
                        "invariant s3ObjectCount({bucket}): objectCount {count} > maxObjects {max}"
                    ));
                }
            }
            BusinessInvariant::SqsQueueDepth {
                queue_name,
                max_messages,
            } => {
                let (st, raw) =
                    http_request(endpoint, Method::GET, "/_rustack/browse/sqs", headers, None)
                        .await?;
                if !st.is_success() {
                    failures.push(format!("invariant sqsQueueDepth({queue_name}): HTTP {st}"));
                    continue;
                }
                let json: serde_json::Value = serde_json::from_slice(&raw).unwrap_or_default();
                let found = json
                    .get("queues")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|arr| {
                        arr.iter().find(|q| {
                            q.get("name").and_then(serde_json::Value::as_str)
                                == Some(queue_name.as_str())
                        })
                    });
                let depth = found
                    .and_then(|q| q.get("approximateMessages"))
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                if depth > *max_messages {
                    failures.push(format!(
                        "invariant sqsQueueDepth({queue_name}): depth {depth} > maxMessages \
                         {max_messages}"
                    ));
                }
            }
            BusinessInvariant::HttpProbe {
                method,
                path,
                expect_status,
            } => {
                let m = Method::from_bytes(method.as_bytes()).unwrap_or(Method::GET);
                let (st, _) = http_request(endpoint, m, path, headers, None).await?;
                if st.as_u16() != *expect_status {
                    failures.push(format!(
                        "invariant httpProbe({method} {path}): got HTTP {} expected \
                         {expect_status}",
                        st.as_u16()
                    ));
                }
            }
        }
    }
    Ok(failures)
}

async fn write_junit_report(path: &Path, scenario: &str, failures: &[String]) -> Result<()> {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuite name=\"rustack-chaos\" \
         tests=\"{}\" failures=\"{}\">\n",
        failures.len().max(1),
        failures.len()
    );
    if failures.is_empty() {
        let _ = writeln!(
            xml,
            "  <testcase classname=\"rustack.chaos\" name=\"{}\"/>",
            esc(scenario)
        );
    } else {
        for (i, msg) in failures.iter().enumerate() {
            let _ = writeln!(
                xml,
                "  <testcase classname=\"rustack.chaos\" name=\"{}#{}\"><failure \
                 message=\"{}\"/></testcase>",
                esc(scenario),
                i + 1,
                esc(msg)
            );
        }
    }
    xml.push_str("</testsuite>\n");
    tokio::fs::write(path, xml)
        .await
        .with_context(|| format!("write JUnit report {}", path.display()))
}

async fn write_markdown_report(
    path: &Path,
    scenario: &str,
    faults: usize,
    failures: &[String],
) -> Result<()> {
    let status = if failures.is_empty() { "PASS" } else { "FAIL" };
    let mut md = format!(
        "## Rustack Chaos Report: `{scenario}` ({status})\n\n- Installed fault rules: \
         **{faults}**\n- Assertion / invariant failures: **{}**\n",
        failures.len()
    );
    if !failures.is_empty() {
        md.push_str("\n### Failures\n");
        for f in failures {
            let _ = writeln!(md, "- {f}");
        }
    }
    tokio::fs::write(path, md)
        .await
        .with_context(|| format!("write Markdown report {}", path.display()))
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
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    request_body: Option<String>,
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
    let mut client = KeepAliveClient::connect(endpoint).await.ok();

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
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if let Some(ref target) = entry.target {
            headers.push(("x-amz-target", target.as_str()));
            headers.push(("content-type", "application/x-amz-json-1.0"));
        }
        let body = entry.request_body.map(Bytes::from);
        replayed += 1;

        if client.is_none() {
            client = KeepAliveClient::connect(endpoint).await.ok();
        }
        let res = if let Some(ref mut c) = client {
            c.request(method, &entry.path, &headers, body).await
        } else {
            http_request(endpoint, method, &entry.path, &headers, body).await
        };
        match res {
            Ok((st, _)) if st.is_success() => ok += 1,
            Err(_) => client = None,
            Ok(_) => {}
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

fn yaml_to_json(node: &yaml_rust2::Yaml) -> serde_json::Value {
    match node {
        yaml_rust2::Yaml::Null | yaml_rust2::Yaml::BadValue | yaml_rust2::Yaml::Alias(_) => {
            serde_json::Value::Null
        }
        yaml_rust2::Yaml::Boolean(b) => serde_json::Value::Bool(*b),
        yaml_rust2::Yaml::Integer(i) => serde_json::json!(i),
        yaml_rust2::Yaml::Real(r) => r.parse::<f64>().map_or_else(
            |_| serde_json::Value::String(r.clone()),
            |f| serde_json::json!(f),
        ),
        yaml_rust2::Yaml::String(s) => serde_json::Value::String(s.clone()),
        yaml_rust2::Yaml::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(yaml_to_json).collect())
        }
        yaml_rust2::Yaml::Hash(map) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in map {
                let key = match k {
                    yaml_rust2::Yaml::String(s) => s.clone(),
                    yaml_rust2::Yaml::Integer(i) => i.to_string(),
                    yaml_rust2::Yaml::Boolean(b) => b.to_string(),
                    other => format!("{other:?}"),
                };
                obj.insert(key, yaml_to_json(v));
            }
            serde_json::Value::Object(obj)
        }
    }
}

fn parse_template_to_json(raw: &str) -> Result<serde_json::Value> {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
        return Ok(val);
    }
    let docs = yaml_rust2::YamlLoader::load_from_str(raw)
        .context("failed to parse template as JSON or YAML")?;
    let doc = docs
        .first()
        .ok_or_else(|| anyhow::anyhow!("empty YAML template"))?;
    Ok(yaml_to_json(doc))
}

#[allow(clippy::too_many_lines)]
async fn run_deploy(
    template_path: &Path,
    endpoint: &str,
    snapshot: Option<&str>,
    admin_token: Option<&str>,
) -> Result<()> {
    let raw = tokio::fs::read_to_string(template_path)
        .await
        .with_context(|| format!("read template {}", template_path.display()))?;
    let doc = parse_template_to_json(&raw)?;
    let resources = doc
        .get("Resources")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("template missing top-level `Resources` map"))?;

    let mut deployed = Vec::new();
    let mut skipped = Vec::new();
    let mut failures = Vec::new();

    // Provision core storage/messaging primitives first so rules/subscriptions can reference them.
    let mut ordered: Vec<(&String, &serde_json::Value)> = resources.iter().collect();
    ordered.sort_by_key(
        |(_, res)| match res.get("Type").and_then(serde_json::Value::as_str) {
            Some(
                "AWS::S3::Bucket"
                | "AWS::DynamoDB::Table"
                | "AWS::SQS::Queue"
                | "AWS::SNS::Topic"
                | "AWS::Kinesis::Stream"
                | "AWS::Cognito::UserPool",
            ) => 0u8,
            Some(
                "AWS::SSM::Parameter"
                | "AWS::SecretsManager::Secret"
                | "AWS::Cognito::UserPoolClient",
            ) => 1u8,
            _ => 2u8,
        },
    );

    for (logical_id, res) in ordered {
        let Some(res_type) = res.get("Type").and_then(serde_json::Value::as_str) else {
            skipped.push(serde_json::json!({"logicalId": logical_id, "reason": "missing Type"}));
            continue;
        };
        let props = res
            .get("Properties")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));

        let result: Result<serde_json::Value> = match res_type {
            "AWS::DynamoDB::Table" => {
                let mut payload = props.clone();
                if payload.get("TableName").is_none()
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("TableName".to_owned(), serde_json::json!(logical_id));
                }
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "DynamoDB_20120810.CreateTable"),
                        ("content-type", "application/x-amz-json-1.0"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success()
                    || String::from_utf8_lossy(&resp).contains("ResourceInUseException")
                {
                    Ok(serde_json::json!({"tableName": payload["TableName"]}))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::S3::Bucket" => {
                let bucket = props
                    .get("BucketName")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(logical_id.as_str())
                    .to_ascii_lowercase();
                let (st, resp) =
                    http_request(endpoint, Method::PUT, &format!("/{bucket}"), &[], None).await?;
                if st.is_success() || st == StatusCode::CONFLICT {
                    Ok(serde_json::json!({"bucket": bucket}))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::SQS::Queue" => {
                let queue_name = props
                    .get("QueueName")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(logical_id.as_str());
                let payload = serde_json::json!({ "QueueName": queue_name });
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "AmazonSQS.CreateQueue"),
                        ("content-type", "application/x-amz-json-1.0"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::from_slice(&resp)
                        .unwrap_or_else(|_| serde_json::json!({"queueName": queue_name})))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::SNS::Topic" => {
                let topic_name = props
                    .get("TopicName")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(logical_id.as_str());
                let form = format!("Action=CreateTopic&Name={topic_name}&Version=2010-03-31");
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("content-type", "application/x-www-form-urlencoded"),
                        (
                            "authorization",
                            "AWS4-HMAC-SHA256 \
                             Credential=test/20260101/us-east-1/sns/aws4_request, \
                             SignedHeaders=host, Signature=00",
                        ),
                    ],
                    Some(Bytes::from(form)),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::json!({"topicName": topic_name}))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::Events::Rule" => {
                let mut payload = props.clone();
                if payload.get("Name").is_none()
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("Name".to_owned(), serde_json::json!(logical_id));
                }
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "AWSEvents.PutRule"),
                        ("content-type", "application/x-amz-json-1.1"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    if let Some(targets) =
                        props.get("Targets").and_then(serde_json::Value::as_array)
                        && !targets.is_empty()
                    {
                        let pt = serde_json::json!({
                            "Rule": payload["Name"],
                            "Targets": targets,
                        });
                        let _ = http_request(
                            endpoint,
                            Method::POST,
                            "/",
                            &[
                                ("x-amz-target", "AWSEvents.PutTargets"),
                                ("content-type", "application/x-amz-json-1.1"),
                            ],
                            Some(Bytes::from(pt.to_string())),
                        )
                        .await;
                    }
                    Ok(serde_json::from_slice(&resp)
                        .unwrap_or_else(|_| serde_json::json!({"rule": payload["Name"]})))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::Cognito::UserPool" => {
                let pool_name = props
                    .get("UserPoolName")
                    .or_else(|| props.get("PoolName"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(logical_id.as_str());
                let payload = serde_json::json!({ "PoolName": pool_name });
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        (
                            "x-amz-target",
                            "AWSCognitoIdentityProviderService.CreateUserPool",
                        ),
                        ("content-type", "application/x-amz-json-1.1"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::from_slice(&resp)
                        .unwrap_or_else(|_| serde_json::json!({"poolName": pool_name})))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::SSM::Parameter" => {
                let mut payload = props.clone();
                if payload.get("Overwrite").is_none()
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("Overwrite".to_owned(), serde_json::json!(true));
                }
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "AmazonSSM.PutParameter"),
                        ("content-type", "application/x-amz-json-1.1"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::json!({"name": payload["Name"]}))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::SecretsManager::Secret" => {
                let mut payload = props.clone();
                if payload.get("Name").is_none()
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("Name".to_owned(), serde_json::json!(logical_id));
                }
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "secretsmanager.CreateSecret"),
                        ("content-type", "application/x-amz-json-1.1"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::from_slice(&resp)
                        .unwrap_or_else(|_| serde_json::json!({"name": payload["Name"]})))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::Kinesis::Stream" => {
                let stream_name = props
                    .get("Name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(logical_id.as_str());
                let shards = props
                    .get("ShardCount")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1);
                let payload =
                    serde_json::json!({ "StreamName": stream_name, "ShardCount": shards });
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "Kinesis_20131202.CreateStream"),
                        ("content-type", "application/x-amz-json-1.1"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::json!({"streamName": stream_name, "shardCount": shards}))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            _ => {
                skipped.push(serde_json::json!({"logicalId": logical_id, "type": res_type}));
                continue;
            }
        };

        match result {
            Ok(out) => deployed.push(serde_json::json!({
                "logicalId": logical_id,
                "type": res_type,
                "output": out,
            })),
            Err(err) => failures.push(serde_json::json!({
                "logicalId": logical_id,
                "type": res_type,
                "error": err.to_string(),
            })),
        }
    }

    let mut snapshot_saved = None;
    if failures.is_empty()
        && let Some(snap_name) = snapshot
    {
        let mut hdrs: Vec<(&str, &str)> = Vec::new();
        let bearer;
        if let Some(tok) = admin_token {
            bearer = format!("Bearer {tok}");
            hdrs.push(("authorization", &bearer));
        }
        let (st, resp) = http_request(
            endpoint,
            Method::POST,
            &format!("/_rustack/snapshots/hot/{snap_name}/take"),
            &hdrs,
            None,
        )
        .await?;
        if !st.is_success() {
            bail!(
                "deploy succeeded but snapshot '{snap_name}' failed: HTTP {} {}",
                st.as_u16(),
                String::from_utf8_lossy(&resp)
            );
        }
        snapshot_saved = Some(snap_name.to_owned());
    }

    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "template": template_path.display().to_string(),
            "endpoint": endpoint,
            "deployed": deployed,
            "skipped": skipped,
            "failures": failures,
            "snapshot": snapshot_saved,
        }))?
    );
    if !failures.is_empty() {
        bail!("{} resource(s) failed to deploy", failures.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_resolve_all_golden_chaos_presets() {
        for preset in [
            "hot-partition",
            "az-brownout",
            "eventual-consistency-race",
            "sqs-duplicate-storm",
            "s3-slowdown-cascade",
            "lambda-cold-start-storm",
        ] {
            let sc = golden_chaos_preset(preset).expect("valid preset");
            assert!(sc.name.starts_with("preset:"));
        }
        assert!(golden_chaos_preset("nonexistent").is_err());
    }

    #[test]
    fn test_should_parse_cloudformation_yaml_template_to_json() {
        let yaml = r"
AWSTemplateFormatVersion: '2010-09-09'
Resources:
  OrdersTable:
    Type: AWS::DynamoDB::Table
    Properties:
      TableName: orders
      BillingMode: PAY_PER_REQUEST
      AttributeDefinitions:
        - AttributeName: pk
          AttributeType: S
      KeySchema:
        - AttributeName: pk
          KeyType: HASH
  UploadsBucket:
    Type: AWS::S3::Bucket
    Properties:
      BucketName: uploads-dev
  OrderQueue:
    Type: AWS::SQS::Queue
    Properties:
      QueueName: orders-q
";
        let parsed = parse_template_to_json(yaml).expect("yaml should parse");
        let resources = parsed["Resources"].as_object().expect("Resources map");
        assert_eq!(resources.len(), 3);
        assert_eq!(resources["OrdersTable"]["Type"], "AWS::DynamoDB::Table");
        assert_eq!(
            resources["OrdersTable"]["Properties"]["TableName"],
            "orders"
        );
        assert_eq!(
            resources["UploadsBucket"]["Properties"]["BucketName"],
            "uploads-dev"
        );
    }
}
