//! Declarative chaos scenarios, built-in Golden Presets, business invariant checks,
//! and JUnit XML / Markdown CI report generation (`rustack chaos run`).

use std::{fmt::Write as _, path::Path};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use http::Method;
use rustack_core::{
    faults::{FaultAction, FaultRuleSpec},
    physics::PhysicsProfile,
};
use serde::Deserialize;

use super::http_client::http_request;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ChaosScenarioFile {
    #[serde(default = "default_scenario_name")]
    pub(super) name: String,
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
    #[serde(default)]
    min_resilience_score: Option<u8>,
    #[serde(default)]
    max_retry_amplification: Option<f64>,
    #[serde(default)]
    max_errors_during_chaos: Option<u64>,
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
pub(super) fn golden_chaos_preset(name: &str) -> Result<ChaosScenarioFile> {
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
            phase: rustack_core::faults::FaultPhase::PreExecution,
            waveform: None,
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
        "kms-blast-radius" => Ok(ChaosScenarioFile {
            name: "preset:kms-blast-radius".to_owned(),
            seed: Some(777),
            physics: None,
            clock_advance_seconds: None,
            faults: vec![base_rule(
                "*",
                None,
                None,
                1.0,
                FaultAction::DependencyOutage {
                    dependency: "kms".to_owned(),
                    code: "KMSThrottlingException".to_owned(),
                    message: Some("Cascading KMS blast-radius drill".to_owned()),
                },
            )],
            assertions: ChaosAssertions {
                min_resilience_score: Some(70),
                ..ChaosAssertions::default()
            },
            invariants: Vec::new(),
        }),
        "ramp-up-circuit-breaker" => Ok(ChaosScenarioFile {
            name: "preset:ramp-up-circuit-breaker".to_owned(),
            seed: Some(888),
            physics: None,
            clock_advance_seconds: Some(15),
            faults: vec![FaultRuleSpec {
                service: "dynamodb".to_owned(),
                operation: None,
                resource: None,
                key_prefix: None,
                region: None,
                az: None,
                probability: Some(1.0),
                after: 0,
                count: None,
                start_after_ms: None,
                duration_ms: Some(60_000),
                phase: rustack_core::faults::FaultPhase::PreExecution,
                waveform: Some(rustack_core::faults::FaultWaveform::RampUp {
                    start_probability: 0.0,
                    end_probability: 0.8,
                    duration_ms: 30_000,
                }),
                action: FaultAction::Error {
                    code: "ThrottlingException".to_owned(),
                    message: Some("Ramp-up brownout".to_owned()),
                    status_code: Some(400),
                    cancellation_reason: None,
                },
            }],
            assertions: ChaosAssertions {
                min_resilience_score: Some(70),
                ..ChaosAssertions::default()
            },
            invariants: Vec::new(),
        }),
        "barrier-race" => Ok(ChaosScenarioFile {
            name: "preset:barrier-race".to_owned(),
            seed: Some(909),
            physics: None,
            clock_advance_seconds: None,
            faults: vec![base_rule(
                "dynamodb",
                Some("PutItem"),
                None,
                1.0,
                FaultAction::BarrierRace {
                    parties: 4,
                    timeout_ms: 1_500,
                },
            )],
            assertions: ChaosAssertions::default(),
            invariants: Vec::new(),
        }),
        "credential-expiry-storm" => Ok(ChaosScenarioFile {
            name: "preset:credential-expiry-storm".to_owned(),
            seed: Some(911),
            physics: None,
            clock_advance_seconds: None,
            faults: vec![base_rule(
                "*",
                None,
                None,
                0.25,
                FaultAction::CredentialExpiry {
                    code: None,
                    message: Some("Mid-flight STS credential expiry drill".to_owned()),
                },
            )],
            assertions: ChaosAssertions {
                min_resilience_score: Some(70),
                ..ChaosAssertions::default()
            },
            invariants: Vec::new(),
        }),
        other => bail!(
            "unknown chaos preset '{other}'; valid presets: hot-partition, az-brownout, \
             eventual-consistency-race, sqs-duplicate-storm, s3-slowdown-cascade, \
             lambda-cold-start-storm, kms-blast-radius, ramp-up-circuit-breaker, barrier-race, \
             credential-expiry-storm"
        ),
    }
}

#[allow(clippy::too_many_lines)]
pub(super) async fn run_chaos_scenario(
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
    verify_scorecard_assertions(endpoint, headers, assertions, &mut failures).await?;
    Ok(failures)
}

async fn verify_scorecard_assertions(
    endpoint: &str,
    headers: &[(&str, &str)],
    assertions: &ChaosAssertions,
    failures: &mut Vec<String>,
) -> Result<()> {
    if assertions.min_resilience_score.is_none()
        && assertions.max_retry_amplification.is_none()
        && assertions.max_errors_during_chaos.is_none()
    {
        return Ok(());
    }
    let (_, sc_raw) = http_request(
        endpoint,
        Method::GET,
        "/_rustack/chaos/scorecard",
        headers,
        None,
    )
    .await?;
    let sc: serde_json::Value = serde_json::from_slice(&sc_raw).unwrap_or_default();
    if let Some(min_score) = assertions.min_resilience_score {
        let actual = sc
            .get("resilienceScore")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if actual < u64::from(min_score) {
            failures.push(format!(
                "resilienceScore {actual} below minResilienceScore {min_score}"
            ));
        }
    }
    if let Some(max_amp) = assertions.max_retry_amplification {
        let actual = sc
            .get("retryAmplificationRatio")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(1.0);
        if actual > max_amp {
            failures.push(format!(
                "retryAmplificationRatio {actual:.2} exceeded maxRetryAmplification {max_amp:.2}"
            ));
        }
    }
    if let Some(max_errs) = assertions.max_errors_during_chaos {
        let actual = sc
            .get("errorsDuringChaos")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if actual > max_errs {
            failures.push(format!(
                "errorsDuringChaos {actual} exceeded maxErrorsDuringChaos {max_errs}"
            ));
        }
    }
    Ok(())
}

/// Configuration for [`run_chaos_explore`].
#[derive(Debug)]
pub(super) struct ChaosExploreOptions {
    pub(super) workload: String,
    pub(super) invariant: String,
    pub(super) endpoint: String,
    pub(super) admin_token: Option<String>,
    pub(super) faults: Vec<String>,
    pub(super) max_steps: usize,
    pub(super) combo_size: usize,
    pub(super) shrink: bool,
    pub(super) output_repro: Option<std::path::PathBuf>,
}

/// Deterministic fault-cutpoint explorer (`rustack chaos explore`).
///
/// 1. Captures a baseline hot snapshot (`__explore_base__`).
/// 2. Enables request recording, executes `--workload`, and verifies `--invariant` passes on the
///    clean baseline run.
/// 3. For each recorded AWS call cutpoint `(service, operation, occurrence_index)` and configured
///    fault mode, restores the baseline snapshot, installs a surgical single-hit fault rule
///    (`after: occurrence_index, count: 1`), re-runs `--workload`, and checks `--invariant`.
/// 4. On the first invariant violation, exports a minimal `.rustack-repro` JSON bundle (when
///    `--output-repro` is provided) and exits with an error.
#[allow(clippy::too_many_lines)]
pub(super) async fn run_chaos_explore(opts: &ChaosExploreOptions) -> Result<()> {
    let mut header_pairs = vec![("content-type", "application/json")];
    if let Some(tok) = opts.admin_token.as_deref() {
        header_pairs.push(("x-rustack-admin-token", tok));
    }

    // 1. Clear faults & take baseline hot snapshot.
    let _ = http_request(
        &opts.endpoint,
        Method::DELETE,
        "/_rustack/faults",
        &header_pairs,
        None,
    )
    .await?;
    let (st, snap_body) = http_request(
        &opts.endpoint,
        Method::POST,
        "/_rustack/snapshots/hot/__explore_base__/take",
        &header_pairs,
        Some(Bytes::from_static(b"{}")),
    )
    .await?;
    if !st.is_success() {
        bail!(
            "failed to capture baseline snapshot (status {st}): {}",
            String::from_utf8_lossy(&snap_body)
        );
    }

    // 2. Enable request recorder, clear prior entries, run clean workload & verify invariant.
    let _ = http_request(
        &opts.endpoint,
        Method::DELETE,
        "/_rustack/recorder",
        &header_pairs,
        None,
    )
    .await;
    let _ = http_request(
        &opts.endpoint,
        Method::POST,
        "/_rustack/recorder",
        &header_pairs,
        Some(Bytes::from_static(b"{\"enabled\":true}")),
    )
    .await?;

    let clean_workload = run_shell_cmd(&opts.workload, &opts.endpoint).await?;
    if !clean_workload.status.success() {
        bail!(
            "clean baseline workload failed (exit {:?}): {}",
            clean_workload.status.code(),
            String::from_utf8_lossy(&clean_workload.stderr)
        );
    }
    let clean_inv = run_shell_cmd(&opts.invariant, &opts.endpoint).await?;
    if !clean_inv.status.success() {
        bail!(
            "invariant failed even on clean baseline run (exit {:?}): {}",
            clean_inv.status.code(),
            String::from_utf8_lossy(&clean_inv.stderr)
        );
    }

    // 3. Collect recorded AWS call cutpoints.
    let (_, rec_raw) = http_request(
        &opts.endpoint,
        Method::GET,
        &format!("/_rustack/recorder?limit={}", opts.max_steps.max(1)),
        &header_pairs,
        None,
    )
    .await?;
    let _ = http_request(
        &opts.endpoint,
        Method::POST,
        "/_rustack/recorder",
        &header_pairs,
        Some(Bytes::from_static(b"{\"enabled\":false}")),
    )
    .await;
    let rec_json: serde_json::Value = serde_json::from_slice(&rec_raw).unwrap_or_default();
    let entries = rec_json
        .get("entries")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut seen_counts: std::collections::HashMap<(String, String), u64> =
        std::collections::HashMap::new();
    let mut cutpoints: Vec<(String, String, u64)> = Vec::new();
    for entry in entries.iter().take(opts.max_steps) {
        let Some(svc) = entry.get("service").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(op) = entry.get("operation").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let key = (svc.to_owned(), op.to_owned());
        let occ = *seen_counts.entry(key.clone()).or_insert(0);
        seen_counts.insert(key, occ + 1);
        cutpoints.push((svc.to_owned(), op.to_owned(), occ));
    }

    let fault_modes: Vec<&str> = if opts.faults.is_empty() {
        vec!["post_exec_500", "pre_exec_503"]
    } else {
        opts.faults.iter().map(String::as_str).collect()
    };

    let mut checked = 0usize;
    let combo_size = opts.combo_size.clamp(1, 2);

    // 4a. Single-cutpoint sweep (always runs first for fastest root-cause discovery).
    for (step_idx, (svc, op, occ)) in cutpoints.iter().enumerate() {
        for &mode in &fault_modes {
            checked += 1;
            let rule = build_explore_fault_rule(svc, op, *occ, mode);
            if let Some((exit_code, stderr_text)) =
                test_explore_rule_set(opts, &header_pairs, std::slice::from_ref(&rule)).await?
            {
                let repro = serde_json::json!({
                    "explorer": "rustack-chaos-explore-v2",
                    "violatedStep": step_idx + 1,
                    "service": svc,
                    "operation": op,
                    "occurrence": occ,
                    "faultMode": mode,
                    "shrunk": false,
                    "faultRules": [rule],
                    "invariantExitCode": exit_code,
                    "invariantStderr": stderr_text,
                    "checkedCutpoints": checked,
                });
                if let Some(ref out_path) = opts.output_repro {
                    tokio::fs::write(out_path, serde_json::to_vec_pretty(&repro)?)
                        .await
                        .with_context(|| format!("write repro bundle to {}", out_path.display()))?;
                }
                println!("{}", serde_json::to_string_pretty(&repro)?);
                bail!(
                    "chaos explore discovered invariant violation at step {} ({svc}.{op}#{occ}, \
                     mode={mode})",
                    step_idx + 1
                );
            }
        }
    }

    // 4b. Multi-fault combination exploration + Delta-Debugging (DDMin) shrinking.
    if combo_size >= 2 && cutpoints.len() >= 2 {
        let mut candidates: Vec<(usize, String, String, u64, &str, serde_json::Value)> = Vec::new();
        for (step_idx, (svc, op, occ)) in cutpoints.iter().enumerate() {
            for &mode in &fault_modes {
                candidates.push((
                    step_idx,
                    svc.clone(),
                    op.clone(),
                    *occ,
                    mode,
                    build_explore_fault_rule(svc, op, *occ, mode),
                ));
            }
        }
        'outer: for i in 0..candidates.len() {
            for j in (i + 1)..candidates.len() {
                if candidates[i].0 == candidates[j].0 {
                    continue;
                }
                checked += 1;
                let pair_rules = vec![candidates[i].5.clone(), candidates[j].5.clone()];
                if let Some((exit_code, stderr_text)) =
                    test_explore_rule_set(opts, &header_pairs, &pair_rules).await?
                {
                    let (final_rules, was_shrunk) = if opts.shrink {
                        let shrunk = ddmin_shrink_rules(opts, &header_pairs, &pair_rules).await?;
                        let did_shrink = shrunk.len() < pair_rules.len();
                        (shrunk, did_shrink)
                    } else {
                        (pair_rules, false)
                    };
                    let repro = serde_json::json!({
                        "explorer": "rustack-chaos-explore-v2",
                        "violatedSteps": [candidates[i].0 + 1, candidates[j].0 + 1],
                        "shrunk": was_shrunk,
                        "faultRules": final_rules,
                        "invariantExitCode": exit_code,
                        "invariantStderr": stderr_text,
                        "checkedCutpoints": checked,
                    });
                    if let Some(ref out_path) = opts.output_repro {
                        tokio::fs::write(out_path, serde_json::to_vec_pretty(&repro)?)
                            .await
                            .with_context(|| {
                                format!("write repro bundle to {}", out_path.display())
                            })?;
                    }
                    println!("{}", serde_json::to_string_pretty(&repro)?);
                    bail!(
                        "chaos explore discovered multi-fault invariant violation (steps {}, {}, \
                         minimized to {} rule(s))",
                        candidates[i].0 + 1,
                        candidates[j].0 + 1,
                        final_rules.len(),
                    );
                }
                if checked >= opts.max_steps.saturating_mul(8) {
                    break 'outer;
                }
            }
        }
    }

    let summary = serde_json::json!({
        "status": "PASS",
        "explorer": "rustack-chaos-explore-v2",
        "recordedSteps": cutpoints.len(),
        "checkedCutpoints": checked,
        "violations": 0,
    });
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

async fn test_explore_rule_set(
    opts: &ChaosExploreOptions,
    header_pairs: &[(&str, &str)],
    rules: &[serde_json::Value],
) -> Result<Option<(Option<i32>, String)>> {
    let _ = http_request(
        &opts.endpoint,
        Method::DELETE,
        "/_rustack/faults",
        header_pairs,
        None,
    )
    .await?;
    let (rst, rst_body) = http_request(
        &opts.endpoint,
        Method::POST,
        "/_rustack/snapshots/hot/__explore_base__/restore",
        header_pairs,
        Some(Bytes::from_static(b"{}")),
    )
    .await?;
    if !rst.is_success() {
        bail!(
            "failed to restore baseline snapshot (status {rst}): {}",
            String::from_utf8_lossy(&rst_body)
        );
    }

    for rule in rules {
        let (fst, fbody) = http_request(
            &opts.endpoint,
            Method::POST,
            "/_rustack/faults",
            header_pairs,
            Some(Bytes::from(serde_json::to_vec(rule)?)),
        )
        .await?;
        if !fst.is_success() {
            bail!(
                "failed to install explore fault rule (status {fst}): {}",
                String::from_utf8_lossy(&fbody)
            );
        }
    }

    let _ = run_shell_cmd(&opts.workload, &opts.endpoint).await?;

    let _ = http_request(
        &opts.endpoint,
        Method::DELETE,
        "/_rustack/faults",
        header_pairs,
        None,
    )
    .await?;

    let inv = run_shell_cmd(&opts.invariant, &opts.endpoint).await?;
    if !inv.status.success() {
        return Ok(Some((
            inv.status.code(),
            String::from_utf8_lossy(&inv.stderr).trim().to_owned(),
        )));
    }
    Ok(None)
}

async fn ddmin_shrink_rules(
    opts: &ChaosExploreOptions,
    header_pairs: &[(&str, &str)],
    initial: &[serde_json::Value],
) -> Result<Vec<serde_json::Value>> {
    let mut current = initial.to_vec();
    let mut granularity = 2usize;
    while current.len() > 1 {
        let chunk_size = current.len().div_ceil(granularity);
        let mut reduced = false;
        let mut start = 0;
        while start < current.len() {
            let end = (start + chunk_size).min(current.len());
            let mut complement = Vec::with_capacity(current.len() - (end - start));
            complement.extend_from_slice(&current[..start]);
            complement.extend_from_slice(&current[end..]);
            if !complement.is_empty()
                && test_explore_rule_set(opts, header_pairs, &complement)
                    .await?
                    .is_some()
            {
                current = complement;
                granularity = (granularity - 1).max(2);
                reduced = true;
                break;
            }
            start = end;
        }
        if !reduced {
            if granularity >= current.len() {
                break;
            }
            granularity = (granularity * 2).min(current.len());
        }
    }
    Ok(current)
}

/// Pure synchronous Delta-Debugging (DDMin) helper for unit testing and deterministic minimization.
#[cfg(test)]
pub(super) fn ddmin_shrink_sync<T: Clone, F: Fn(&[T]) -> bool>(
    initial: &[T],
    still_fails: F,
) -> Vec<T> {
    let mut current = initial.to_vec();
    let mut granularity = 2usize;
    while current.len() > 1 {
        let chunk_size = current.len().div_ceil(granularity);
        let mut reduced = false;
        let mut start = 0;
        while start < current.len() {
            let end = (start + chunk_size).min(current.len());
            let mut complement = Vec::with_capacity(current.len() - (end - start));
            complement.extend_from_slice(&current[..start]);
            complement.extend_from_slice(&current[end..]);
            if !complement.is_empty() && still_fails(&complement) {
                current = complement;
                granularity = (granularity - 1).max(2);
                reduced = true;
                break;
            }
            start = end;
        }
        if !reduced {
            if granularity >= current.len() {
                break;
            }
            granularity = (granularity * 2).min(current.len());
        }
    }
    current
}

#[allow(clippy::too_many_lines)]
pub(super) fn build_explore_fault_rule(
    service: &str,
    operation: &str,
    occurrence: u64,
    mode: &str,
) -> serde_json::Value {
    match mode {
        "post_exec_500" => serde_json::json!({
            "service": service,
            "operation": operation,
            "after": occurrence,
            "count": 1,
            "phase": "postExecution",
            "probability": 1.0,
            "action": {
                "type": "error",
                "code": "InternalServerError",
                "statusCode": 500,
                "message": "chaos explore: committed state but response failed (ambiguous outcome)"
            }
        }),
        "post_exec_reset" => serde_json::json!({
            "service": service,
            "operation": operation,
            "after": occurrence,
            "count": 1,
            "phase": "postExecution",
            "probability": 1.0,
            "action": { "type": "tcpReset" }
        }),
        "credential_expiry" => serde_json::json!({
            "service": service,
            "operation": operation,
            "after": occurrence,
            "count": 1,
            "phase": "preExecution",
            "probability": 1.0,
            "action": {
                "type": "credentialExpiry",
                "message": "chaos explore: simulated mid-flight credential expiration"
            }
        }),
        "sqs_duplicate" => serde_json::json!({
            "service": "sqs",
            "operation": "DeliverMessage",
            "after": occurrence,
            "count": 1,
            "phase": "preExecution",
            "probability": 1.0,
            "action": { "type": "sqsDuplicate", "copies": 2 }
        }),
        "sqs_lease_race" => serde_json::json!({
            "service": "sqs",
            "operation": "ReceiveMessage",
            "after": occurrence,
            "count": 1,
            "phase": "preExecution",
            "probability": 1.0,
            "action": { "type": "sqsLeaseExpiryRace" }
        }),
        "poison_pill" => serde_json::json!({
            "service": service,
            "operation": operation,
            "after": occurrence,
            "count": 1,
            "phase": "preExecution",
            "probability": 1.0,
            "action": { "type": "poisonPill", "corruptBody": "{\"malformed\":" }
        }),
        "stale_read" => serde_json::json!({
            "service": "dynamodb",
            "operation": "GetItem",
            "after": occurrence,
            "count": 1,
            "phase": "preExecution",
            "probability": 1.0,
            "action": { "type": "staleRead", "lagMs": 5000 }
        }),
        "clock_skew" => serde_json::json!({
            "service": service,
            "operation": operation,
            "after": occurrence,
            "count": 1,
            "phase": "preExecution",
            "probability": 1.0,
            "action": { "type": "clockSkew", "driftSeconds": 600 }
        }),
        "region_readonly" => serde_json::json!({
            "service": service,
            "after": occurrence,
            "count": 1,
            "phase": "preExecution",
            "probability": 1.0,
            "action": { "type": "regionReadOnly", "region": "*" }
        }),
        "barrier_race" => serde_json::json!({
            "service": service,
            "operation": operation,
            "after": occurrence,
            "phase": "preExecution",
            "probability": 1.0,
            "action": { "type": "barrierRace", "parties": 2, "timeoutMs": 500 }
        }),
        _ => serde_json::json!({
            "service": service,
            "operation": operation,
            "after": occurrence,
            "count": 1,
            "phase": "preExecution",
            "probability": 1.0,
            "action": {
                "type": "error",
                "code": "ServiceUnavailable",
                "statusCode": 503,
                "message": "chaos explore: pre-execution transient failure"
            }
        }),
    }
}

async fn run_shell_cmd(cmd: &str, endpoint: &str) -> Result<std::process::Output> {
    tokio::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .env("AWS_ENDPOINT_URL", endpoint)
        .env("RUSTACK_ENDPOINT", endpoint)
        .output()
        .await
        .with_context(|| format!("spawn shell command `{cmd}`"))
}
