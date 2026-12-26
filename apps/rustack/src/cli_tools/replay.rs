//! JSONL request trace replayer and deterministic baseline regression engine
//! (`rustack replay [--save-baseline <file>] [--diff-baseline <file>]`).

use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use bytes::Bytes;
use http::Method;
use serde::{Deserialize, Serialize};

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

/// Deterministic outcome fingerprint recorded for each replayed request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplayStepOutcome {
    pub(super) index: usize,
    pub(super) method: String,
    pub(super) path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) target: Option<String>,
    pub(super) status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error_type: Option<String>,
}

/// Persisted replay baseline file for deterministic CI regression comparison.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplayBaseline {
    pub(super) steps: Vec<ReplayStepOutcome>,
}

/// One detected regression difference between a saved baseline and a fresh replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplayDiffEntry {
    pub(super) index: usize,
    pub(super) target_or_path: String,
    pub(super) expected_status: u16,
    pub(super) actual_status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) expected_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) actual_error: Option<String>,
}

fn extract_error_type(body: &Bytes) -> Option<String> {
    let val: serde_json::Value = serde_json::from_slice(body).ok()?;
    val.get("__type")
        .or_else(|| val.get("code"))
        .or_else(|| val.get("Code"))
        .or_else(|| val.get("error"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// Compare two replay runs step-by-step and return all detected status/error regressions.
#[must_use]
pub(super) fn diff_replay_baselines(
    expected: &[ReplayStepOutcome],
    actual: &[ReplayStepOutcome],
) -> Vec<ReplayDiffEntry> {
    let mut diffs = Vec::new();
    let max_len = expected.len().max(actual.len());
    for idx in 0..max_len {
        match (expected.get(idx), actual.get(idx)) {
            (Some(exp), Some(act)) => {
                if exp.status != act.status || exp.error_type != act.error_type {
                    diffs.push(ReplayDiffEntry {
                        index: idx,
                        target_or_path: exp
                            .target
                            .clone()
                            .unwrap_or_else(|| format!("{} {}", exp.method, exp.path)),
                        expected_status: exp.status,
                        actual_status: act.status,
                        expected_error: exp.error_type.clone(),
                        actual_error: act.error_type.clone(),
                    });
                }
            }
            (Some(exp), None) => diffs.push(ReplayDiffEntry {
                index: idx,
                target_or_path: exp
                    .target
                    .clone()
                    .unwrap_or_else(|| format!("{} {}", exp.method, exp.path)),
                expected_status: exp.status,
                actual_status: 0,
                expected_error: exp.error_type.clone(),
                actual_error: Some("missing_step".to_owned()),
            }),
            (None, Some(act)) => diffs.push(ReplayDiffEntry {
                index: idx,
                target_or_path: act
                    .target
                    .clone()
                    .unwrap_or_else(|| format!("{} {}", act.method, act.path)),
                expected_status: 0,
                actual_status: act.status,
                expected_error: Some("unexpected_extra_step".to_owned()),
                actual_error: act.error_type.clone(),
            }),
            (None, None) => {}
        }
    }
    diffs
}

#[allow(clippy::too_many_lines)]
pub(super) async fn run_replay(
    trace_path: &Path,
    endpoint: &str,
    speed: f64,
    save_baseline: Option<&Path>,
    diff_baseline: Option<&Path>,
) -> Result<()> {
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
    let mut steps = Vec::new();
    let mut client = KeepAliveClient::connect(endpoint).await.ok();

    for (idx, line) in raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .enumerate()
    {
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
        let (status_code, err_type) = if let Ok((st, resp_body)) = res {
            if st.is_success() {
                ok += 1;
                (st.as_u16(), None)
            } else {
                (st.as_u16(), extract_error_type(&resp_body))
            }
        } else {
            client = None;
            (0, Some("transport_error".to_owned()))
        };
        steps.push(ReplayStepOutcome {
            index: idx,
            method: entry.method,
            path: entry.path,
            target: entry.target,
            status: status_code,
            error_type: err_type,
        });
    }

    if let Some(path) = save_baseline {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await?;
        }
        let payload = serde_json::to_string_pretty(&ReplayBaseline {
            steps: steps.clone(),
        })?;
        tokio::fs::write(path, payload)
            .await
            .with_context(|| format!("write replay baseline {}", path.display()))?;
    }

    let mut report = serde_json::json!({
        "traceFile": trace_path.display().to_string(),
        "endpoint": endpoint,
        "speed": speed,
        "replayed": replayed,
        "ok": ok,
    });

    if let Some(path) = diff_baseline {
        let base_raw = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("read replay baseline {}", path.display()))?;
        let base: ReplayBaseline = serde_json::from_str(&base_raw)
            .with_context(|| format!("parse replay baseline {}", path.display()))?;
        let diffs = diff_replay_baselines(&base.steps, &steps);
        let passed = diffs.is_empty();
        report["diff"] = serde_json::json!({
            "baselineFile": path.display().to_string(),
            "mismatchCount": diffs.len(),
            "passed": passed,
            "mismatches": diffs,
        });
        println!("{}", serde_json::to_string_pretty(&report)?);
        anyhow::ensure!(
            passed,
            "replay regression detected: {} step(s) diverged from baseline {}",
            diffs.len(),
            path.display()
        );
        return Ok(());
    }

    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_detect_status_and_error_regressions_in_replay_diff() {
        let base = vec![
            ReplayStepOutcome {
                index: 0,
                method: "POST".to_owned(),
                path: "/".to_owned(),
                target: Some("DynamoDB_20120810.PutItem".to_owned()),
                status: 200,
                error_type: None,
            },
            ReplayStepOutcome {
                index: 1,
                method: "GET".to_owned(),
                path: "/bucket/k1".to_owned(),
                target: None,
                status: 200,
                error_type: None,
            },
        ];
        assert_eq!(diff_replay_baselines(&base, &base).len(), 0);

        let mut regressed = base.clone();
        regressed[0].status = 400;
        regressed[0].error_type = Some("ValidationException".to_owned());
        let diffs = diff_replay_baselines(&base, &regressed);
        assert_eq!(diffs.len(), 1);
        assert_eq!(diffs[0].expected_status, 200);
        assert_eq!(diffs[0].actual_status, 400);
        assert_eq!(
            diffs[0].actual_error.as_deref(),
            Some("ValidationException")
        );
    }
}
