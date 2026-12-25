//! JSONL request trace replayer (`rustack replay`).

use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use bytes::Bytes;
use http::Method;
use serde::Deserialize;

use super::http_client::{KeepAliveClient, http_request};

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

pub(super) async fn run_replay(trace_path: &Path, endpoint: &str, speed: f64) -> Result<()> {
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
