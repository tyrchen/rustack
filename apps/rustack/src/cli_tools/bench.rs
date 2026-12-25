//! Built-in high-concurrency AWS workload benchmark runner (`rustack bench`).

use std::{
    fmt::Write as _,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde::Serialize;

use super::http_client::{KeepAliveClient, http_request, percentile};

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

pub(super) async fn run_bench(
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
