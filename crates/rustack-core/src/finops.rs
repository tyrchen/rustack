//! Real-time AWS `FinOps` cost attribution engine (`/_rustack/finops/report`).
//!
//! Uses standard AWS `us-east-1` On-Demand pricing to translate observed
//! workload activity (exact `DynamoDB` RCU/WCU, S3 request/storage/egress volume,
//! SQS/SNS/EventBridge/Lambda/KMS requests) into estimated USD cost and
//! actionable Top-N cost-hotspot attribution.

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicI64, AtomicU64, Ordering},
};

use dashmap::DashMap;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

// Standard AWS us-east-1 On-Demand unit rates (USD).
const DDB_USD_PER_WCU: f64 = 1.25 / 1_000_000.0;
const DDB_USD_PER_RCU: f64 = 0.25 / 1_000_000.0;
const DDB_USD_PER_GB_MONTH: f64 = 0.25;

const S3_USD_PER_WRITE_LIST_REQ: f64 = 0.005 / 1_000.0;
const S3_USD_PER_READ_REQ: f64 = 0.0004 / 1_000.0;
const S3_USD_PER_GB_MONTH: f64 = 0.023;
const S3_USD_PER_GB_EGRESS: f64 = 0.09;

const SQS_USD_PER_REQ: f64 = 0.40 / 1_000_000.0;
const SNS_USD_PER_REQ: f64 = 0.50 / 1_000_000.0;
const EVENTS_USD_PER_REQ: f64 = 1.00 / 1_000_000.0;
const LAMBDA_USD_PER_REQ: f64 = 0.20 / 1_000_000.0;
const LAMBDA_USD_PER_GB_SEC: f64 = 0.000_016_666_7;
const KMS_USD_PER_REQ: f64 = 0.03 / 10_000.0;

const BYTES_PER_GB: f64 = 1_073_741_824.0;
const SECONDS_PER_MONTH: f64 = 30.0 * 86_400.0;

#[derive(Debug, Default)]
struct CostAccumulator {
    requests: AtomicU64,
    /// RCU stored in tenths (`10` = `1.0` RCU, `5` = `0.5` RCU).
    rcu_tenths: AtomicU64,
    /// WCU stored in tenths (`10` = `1.0` WCU).
    wcu_tenths: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    lambda_mb_ms: AtomicU64,
}

impl CostAccumulator {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn add_sample(&self, sample: &FinOpsSample<'_>) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if sample.rcu > 0.0 {
            self.rcu_tenths
                .fetch_add((sample.rcu * 10.0).round() as u64, Ordering::Relaxed);
        }
        if sample.wcu > 0.0 {
            self.wcu_tenths
                .fetch_add((sample.wcu * 10.0).round() as u64, Ordering::Relaxed);
        }
        if sample.bytes_in > 0 {
            self.bytes_in.fetch_add(sample.bytes_in, Ordering::Relaxed);
        }
        if sample.bytes_out > 0 {
            self.bytes_out
                .fetch_add(sample.bytes_out, Ordering::Relaxed);
        }
        if sample.lambda_mb_ms > 0 {
            self.lambda_mb_ms
                .fetch_add(sample.lambda_mb_ms, Ordering::Relaxed);
        }
    }
}

/// Cost breakdown for one AWS service.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceCostBreakdown {
    /// Total observed requests.
    pub requests: u64,
    /// Total RCU consumed (`DynamoDB`).
    pub rcu: f64,
    /// Total WCU consumed (`DynamoDB`).
    pub wcu: f64,
    /// Total ingress bytes.
    pub bytes_in: u64,
    /// Total egress bytes.
    pub bytes_out: u64,
    /// Estimated request/compute/transfer cost in USD for the observed window.
    pub observed_usd: f64,
    /// Projected 30-day run-rate cost in USD (including storage GB-month).
    pub projected_monthly_usd: f64,
}

/// One top cost-driving `(service, operation, resource)` hotspot.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CostHotspot {
    /// AWS service name.
    pub service: &'static str,
    /// Operation name.
    pub operation: String,
    /// Target resource (table/bucket/queue or `"*"`).
    pub resource: String,
    /// Observed request count.
    pub requests: u64,
    /// Observed RCU.
    pub rcu: f64,
    /// Observed WCU.
    pub wcu: f64,
    /// Observed USD cost for this entry.
    pub observed_usd: f64,
    /// Share of total observed request cost (`0.0..=100.0`).
    pub share_percent: f64,
    /// Optional optimization hint for high-cost patterns.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<&'static str>,
}

/// Full `FinOps` attribution report returned by `GET /_rustack/finops/report`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FinOpsReport {
    /// Pricing region baseline (`us-east-1`).
    pub pricing_region: &'static str,
    /// Observation window duration in seconds.
    pub window_seconds: f64,
    /// Estimated USD cost of observed operations during this window.
    pub total_observed_usd: f64,
    /// Estimated monthly USD storage cost for current `DynamoDB` + S3 footprint.
    pub monthly_storage_usd: f64,
    /// Projected 30-day total USD run rate at observed traffic rate + storage.
    pub projected_monthly_usd: f64,
    /// Breakdown by AWS service.
    pub by_service: BTreeMap<String, ServiceCostBreakdown>,
    /// Top 10 cost-driving `(service, operation, resource)` hotspots.
    pub top_hotspots: Vec<CostHotspot>,
}

type OperationCostMap = DashMap<Box<str>, DashMap<Box<str>, CostAccumulator>>;

/// Saved `FinOps` baseline snapshot used for CI cost-regression gating.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinOpsBaseline {
    /// Label identifying the baseline (e.g. `"main"` or `"v0.14.0"`).
    pub label: String,
    /// Projected 30-day USD spend at baseline capture time.
    pub projected_monthly_usd: f64,
    /// Observed window USD spend at baseline capture time.
    pub total_observed_usd: f64,
    /// Per-service projected monthly USD map.
    pub by_service_monthly_usd: BTreeMap<String, f64>,
}

/// What-If AWS billing optimization scenario comparing On-Demand vs alternative architectures.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WhatIfScenario {
    /// Scenario name (e.g. `"ddb_provisioned_autoscaling_70pct"`).
    pub name: &'static str,
    /// Human-readable recommendation summary.
    pub description: &'static str,
    /// Current projected monthly USD spend.
    pub current_monthly_usd: f64,
    /// Alternative architecture projected monthly USD spend.
    pub projected_monthly_usd: f64,
    /// Estimated monthly USD savings (positive = cheaper).
    pub monthly_savings_usd: f64,
}

/// Complete What-If AWS bill optimizer output (`GET /_rustack/finops/what-if`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WhatIfReport {
    /// Current On-Demand projected monthly USD spend.
    pub current_monthly_usd: f64,
    /// Evaluated architectural cost-optimization scenarios.
    pub scenarios: Vec<WhatIfScenario>,
}
/// Cost regression diff comparing the current workload against a saved [`FinOpsBaseline`].
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FinOpsDiffReport {
    /// Baseline label (or `"none"` if no baseline was saved).
    pub baseline_label: String,
    /// Baseline projected 30-day USD spend.
    pub baseline_monthly_usd: f64,
    /// Current projected 30-day USD spend.
    pub current_monthly_usd: f64,
    /// Absolute monthly USD delta (`current - baseline`).
    pub delta_monthly_usd: f64,
    /// Percentage delta (`0.0` when baseline is zero).
    pub delta_percent: f64,
    /// Per-service monthly USD delta breakdown.
    pub by_service_delta_usd: BTreeMap<String, f64>,
}

/// Lock-free real-time `FinOps` cost tracker.
#[derive(Debug)]
pub struct FinOpsTracker {
    started_at_ms: AtomicI64,
    entries: DashMap<&'static str, OperationCostMap>,
    baseline: RwLock<Option<FinOpsBaseline>>,
}

impl Default for FinOpsTracker {
    fn default() -> Self {
        Self::new(crate::clock::global().now_millis())
    }
}

/// Observation sample passed to [`FinOpsTracker::record`].
#[derive(Debug, Clone, Copy, Default)]
pub struct FinOpsSample<'a> {
    /// AWS service name (e.g. `"dynamodb"`, `"s3"`).
    pub service: &'static str,
    /// Operation name (e.g. `"PutItem"`, `"GetObject"`).
    pub operation: &'a str,
    /// Optional target resource (table/bucket/queue).
    pub resource: Option<&'a str>,
    /// Exact consumed read capacity units (`DynamoDB`).
    pub rcu: f64,
    /// Exact consumed write capacity units (`DynamoDB`).
    pub wcu: f64,
    /// Ingress payload bytes.
    pub bytes_in: u64,
    /// Egress payload bytes.
    pub bytes_out: u64,
    /// Lambda memory-duration product (MB * ms).
    pub lambda_mb_ms: u64,
}

impl FinOpsTracker {
    /// Create a new tracker anchored at `now_ms`.
    #[must_use]
    pub fn new(now_ms: i64) -> Self {
        Self {
            started_at_ms: AtomicI64::new(now_ms),
            entries: DashMap::new(),
            baseline: RwLock::new(None),
        }
    }

    /// Capture the current `FinOps` report as the CI cost regression baseline.
    #[must_use]
    pub fn save_baseline(
        &self,
        label: String,
        now_ms: i64,
        ddb_storage_bytes: u64,
        s3_storage_bytes: u64,
    ) -> FinOpsBaseline {
        let rep = self.report(now_ms, ddb_storage_bytes, s3_storage_bytes);
        let by_service_monthly_usd = rep
            .by_service
            .into_iter()
            .map(|(k, v)| (k, v.projected_monthly_usd))
            .collect();
        let baseline = FinOpsBaseline {
            label,
            projected_monthly_usd: rep.projected_monthly_usd,
            total_observed_usd: rep.total_observed_usd,
            by_service_monthly_usd,
        };
        *self.baseline.write() = Some(baseline.clone());
        baseline
    }

    /// Compare the current `FinOps` run-rate against the saved baseline.
    #[must_use]
    pub fn diff_against_baseline(
        &self,
        now_ms: i64,
        ddb_storage_bytes: u64,
        s3_storage_bytes: u64,
    ) -> Option<FinOpsDiffReport> {
        let base = self.baseline.read().clone()?;
        let cur = self.report(now_ms, ddb_storage_bytes, s3_storage_bytes);
        let delta = cur.projected_monthly_usd - base.projected_monthly_usd;
        let delta_percent = if base.projected_monthly_usd > 0.0 {
            (delta / base.projected_monthly_usd) * 100.0
        } else {
            0.0
        };
        let mut by_service_delta_usd = BTreeMap::new();
        for (svc, val) in &cur.by_service {
            let prev = base.by_service_monthly_usd.get(svc).copied().unwrap_or(0.0);
            by_service_delta_usd.insert(svc.clone(), val.projected_monthly_usd - prev);
        }
        for (svc, prev) in &base.by_service_monthly_usd {
            by_service_delta_usd.entry(svc.clone()).or_insert(-*prev);
        }
        Some(FinOpsDiffReport {
            baseline_label: base.label,
            baseline_monthly_usd: base.projected_monthly_usd,
            current_monthly_usd: cur.projected_monthly_usd,
            delta_monthly_usd: delta,
            delta_percent,
            by_service_delta_usd,
        })
    }

    /// Record one completed AWS operation (zero-allocation steady-state hot path).
    pub fn record(&self, sample: &FinOpsSample<'_>) {
        let resource = sample.resource.unwrap_or("*");
        if let Some(svc_map) = self.entries.get(sample.service)
            && let Some(op_map) = svc_map.get(sample.operation)
            && let Some(acc) = op_map.get(resource)
        {
            acc.add_sample(sample);
            return;
        }
        let svc_map = self.entries.entry(sample.service).or_default();
        let op_map = svc_map.entry(sample.operation.into()).or_default();
        op_map
            .entry(resource.into())
            .or_default()
            .add_sample(sample);
    }

    /// Reset all accumulated cost counters and restart the observation window.
    pub fn reset(&self, now_ms: i64) {
        self.entries.clear();
        self.started_at_ms.store(now_ms, Ordering::Release);
    }

    /// Simulate alternative AWS pricing & architecture models against the
    /// currently observed workload (`GET /_rustack/finops/what-if`).
    #[must_use]
    pub fn what_if_report(
        &self,
        now_ms: i64,
        ddb_storage_bytes: u64,
        s3_storage_bytes: u64,
    ) -> WhatIfReport {
        let cur = self.report(now_ms, ddb_storage_bytes, s3_storage_bytes);
        let ddb_monthly = cur
            .by_service
            .get("dynamodb")
            .map_or(0.0, |s| s.projected_monthly_usd);
        let s3_monthly = cur
            .by_service
            .get("s3")
            .map_or(0.0, |s| s.projected_monthly_usd);
        let other_monthly = (cur.projected_monthly_usd - ddb_monthly - s3_monthly).max(0.0);

        // 1. DynamoDB Provisioned Capacity + AutoScaling (70% target utilization):
        // AWS provisioned WCU/RCU is ~5.2x cheaper per unit at steady load; at 70% utilization
        // effective savings is ~65% on DynamoDB request spend (storage unchanged).
        #[allow(clippy::cast_precision_loss)]
        let ddb_storage = (ddb_storage_bytes as f64 / BYTES_PER_GB) * DDB_USD_PER_GB_MONTH;
        let ddb_req_monthly = (ddb_monthly - ddb_storage).max(0.0);
        let prov_ddb_monthly = ddb_storage + ddb_req_monthly * 0.35;
        let prov_total = other_monthly + s3_monthly + prov_ddb_monthly;

        // 2. Adding a Read-Through Cache (DAX / ElastiCache) absorbing 80% of DynamoDB reads.
        let read_units = cur.by_service.get("dynamodb").map_or(0.0, |s| s.rcu);
        let write_units = cur.by_service.get("dynamodb").map_or(0.0, |s| s.wcu);
        let read_cost = read_units * DDB_USD_PER_RCU;
        let write_cost = write_units * DDB_USD_PER_WCU;
        let rcu_share = if read_cost + write_cost > 0.0 {
            read_cost / (read_cost + write_cost)
        } else {
            0.0
        };
        let cache_node_usd = 45.0; // ~t4g.medium / small cache node baseline
        let cached_ddb_monthly =
            ddb_monthly - (ddb_req_monthly * rcu_share * 0.80) + cache_node_usd;
        let cached_total = other_monthly + s3_monthly + cached_ddb_monthly;

        // 3. S3 Intelligent-Tiering (saves ~40% on infrequent storage footprint).
        #[allow(clippy::cast_precision_loss)]
        let s3_storage = (s3_storage_bytes as f64 / BYTES_PER_GB) * S3_USD_PER_GB_MONTH;
        let s3_it_total = cur.projected_monthly_usd - (s3_storage * 0.40);

        let scenarios = vec![
            WhatIfScenario {
                name: "ddb_provisioned_autoscaling_70pct",
                description: "Switch steady DynamoDB tables from On-Demand to Provisioned + 70% \
                              AutoScaling",
                current_monthly_usd: cur.projected_monthly_usd,
                projected_monthly_usd: prov_total,
                monthly_savings_usd: cur.projected_monthly_usd - prov_total,
            },
            WhatIfScenario {
                name: "ddb_read_cache_80pct_hit",
                description: "Front read-heavy DynamoDB tables with an 80% hit-rate cache (incl. \
                              USD 45/mo node)",
                current_monthly_usd: cur.projected_monthly_usd,
                projected_monthly_usd: cached_total,
                monthly_savings_usd: cur.projected_monthly_usd - cached_total,
            },
            WhatIfScenario {
                name: "s3_intelligent_tiering",
                description: "Move cold S3 prefixes to Intelligent-Tiering (~40% storage \
                              reduction)",
                current_monthly_usd: cur.projected_monthly_usd,
                projected_monthly_usd: s3_it_total,
                monthly_savings_usd: cur.projected_monthly_usd - s3_it_total,
            },
        ];

        WhatIfReport {
            current_monthly_usd: cur.projected_monthly_usd,
            scenarios,
        }
    }

    /// Generate a full `FinOps` report with Top-10 hotspots and 30-day projection.
    #[must_use]
    pub fn report(
        &self,
        now_ms: i64,
        ddb_storage_bytes: u64,
        s3_storage_bytes: u64,
    ) -> FinOpsReport {
        let elapsed_ms = now_ms
            .saturating_sub(self.started_at_ms.load(Ordering::Acquire))
            .max(1);
        #[allow(clippy::cast_precision_loss)]
        let window_seconds = (elapsed_ms as f64) / 1000.0;
        let month_scale = SECONDS_PER_MONTH / window_seconds.max(1.0);

        #[allow(clippy::cast_precision_loss)]
        let ddb_storage_usd = (ddb_storage_bytes as f64 / BYTES_PER_GB) * DDB_USD_PER_GB_MONTH;
        #[allow(clippy::cast_precision_loss)]
        let s3_storage_usd = (s3_storage_bytes as f64 / BYTES_PER_GB) * S3_USD_PER_GB_MONTH;
        let monthly_storage_usd = ddb_storage_usd + s3_storage_usd;

        let mut by_service: BTreeMap<String, ServiceCostBreakdown> = BTreeMap::new();
        let mut raw_hotspots: Vec<CostHotspot> = Vec::new();
        let mut total_observed_usd = 0.0;

        for svc_entry in &self.entries {
            let service = *svc_entry.key();
            for op_entry in svc_entry.value() {
                let operation = op_entry.key().as_ref();
                for res_entry in op_entry.value() {
                    let resource = res_entry.key().as_ref();
                    let acc = res_entry.value();
                    let requests = acc.requests.load(Ordering::Relaxed);
                    #[allow(clippy::cast_precision_loss)]
                    let rcu = acc.rcu_tenths.load(Ordering::Relaxed) as f64 / 10.0;
                    #[allow(clippy::cast_precision_loss)]
                    let wcu = acc.wcu_tenths.load(Ordering::Relaxed) as f64 / 10.0;
                    let bytes_in = acc.bytes_in.load(Ordering::Relaxed);
                    let bytes_out = acc.bytes_out.load(Ordering::Relaxed);
                    let lambda_mb_ms = acc.lambda_mb_ms.load(Ordering::Relaxed);

                    let usd = estimate_entry_usd(
                        service,
                        operation,
                        requests,
                        rcu,
                        wcu,
                        bytes_out,
                        lambda_mb_ms,
                    );
                    total_observed_usd += usd;

                    let svc = by_service.entry(service.to_owned()).or_insert_with(|| {
                        ServiceCostBreakdown {
                            requests: 0,
                            rcu: 0.0,
                            wcu: 0.0,
                            bytes_in: 0,
                            bytes_out: 0,
                            observed_usd: 0.0,
                            projected_monthly_usd: 0.0,
                        }
                    });
                    svc.requests += requests;
                    svc.rcu += rcu;
                    svc.wcu += wcu;
                    svc.bytes_in += bytes_in;
                    svc.bytes_out += bytes_out;
                    svc.observed_usd += usd;

                    raw_hotspots.push(CostHotspot {
                        service,
                        operation: operation.to_owned(),
                        resource: resource.to_owned(),
                        requests,
                        rcu,
                        wcu,
                        observed_usd: usd,
                        share_percent: 0.0,
                        hint: optimization_hint(service, operation, requests, rcu, wcu),
                    });
                }
            }
        }

        for (svc_name, breakdown) in &mut by_service {
            let storage = match svc_name.as_str() {
                "dynamodb" => ddb_storage_usd,
                "s3" => s3_storage_usd,
                _ => 0.0,
            };
            breakdown.projected_monthly_usd = breakdown.observed_usd * month_scale + storage;
        }

        raw_hotspots.sort_by(|a, b| b.observed_usd.total_cmp(&a.observed_usd));
        raw_hotspots.truncate(10);
        for hotspot in &mut raw_hotspots {
            hotspot.share_percent = if total_observed_usd > 0.0 {
                (hotspot.observed_usd / total_observed_usd) * 100.0
            } else {
                0.0
            };
        }

        FinOpsReport {
            pricing_region: "us-east-1",
            window_seconds,
            total_observed_usd,
            monthly_storage_usd,
            projected_monthly_usd: total_observed_usd * month_scale + monthly_storage_usd,
            by_service,
            top_hotspots: raw_hotspots,
        }
    }
}

fn estimate_entry_usd(
    service: &str,
    operation: &str,
    requests: u64,
    rcu: f64,
    wcu: f64,
    bytes_out: u64,
    lambda_mb_ms: u64,
) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    let req_f = requests as f64;
    match service {
        "dynamodb" => {
            // If exact capacity wasn't reported, fall back to conservative 1 unit/req.
            let billed_read_units = if rcu > 0.0 {
                rcu
            } else if is_ddb_read_op(operation) {
                req_f * 0.5
            } else {
                0.0
            };
            let billed_write_units = if wcu > 0.0 {
                wcu
            } else if is_ddb_write_op(operation) {
                req_f
            } else {
                0.0
            };
            billed_read_units * DDB_USD_PER_RCU + billed_write_units * DDB_USD_PER_WCU
        }
        "s3" => {
            let is_write_or_list = matches!(
                operation,
                "PutObject"
                    | "CopyObject"
                    | "CreateMultipartUpload"
                    | "UploadPart"
                    | "CompleteMultipartUpload"
                    | "ListObjectsV2"
                    | "ListBuckets"
            );
            let req_cost = if operation == "DeleteObject" || operation == "DeleteObjects" {
                0.0 // S3 DELETE requests are free on AWS.
            } else if is_write_or_list {
                req_f * S3_USD_PER_WRITE_LIST_REQ
            } else {
                req_f * S3_USD_PER_READ_REQ
            };
            #[allow(clippy::cast_precision_loss)]
            let egress_cost = (bytes_out as f64 / BYTES_PER_GB) * S3_USD_PER_GB_EGRESS;
            req_cost + egress_cost
        }
        "sqs" => req_f * SQS_USD_PER_REQ,
        "sns" => req_f * SNS_USD_PER_REQ,
        "events" => req_f * EVENTS_USD_PER_REQ,
        "lambda" => {
            #[allow(clippy::cast_precision_loss)]
            let gb_sec = (lambda_mb_ms as f64) / (1024.0 * 1000.0);
            req_f * LAMBDA_USD_PER_REQ + gb_sec * LAMBDA_USD_PER_GB_SEC
        }
        "kms" => req_f * KMS_USD_PER_REQ,
        _ => 0.0,
    }
}

fn is_ddb_read_op(op: &str) -> bool {
    matches!(
        op,
        "GetItem" | "BatchGetItem" | "Query" | "Scan" | "TransactGetItems"
    )
}

fn is_ddb_write_op(op: &str) -> bool {
    matches!(
        op,
        "PutItem" | "UpdateItem" | "DeleteItem" | "BatchWriteItem" | "TransactWriteItems"
    )
}

fn optimization_hint(
    service: &str,
    operation: &str,
    requests: u64,
    rcu: f64,
    wcu: f64,
) -> Option<&'static str> {
    if service == "dynamodb" && operation == "Scan" && requests > 0 {
        return Some("DynamoDB Scan consumes linear RCU; consider Query with a GSI");
    }
    #[allow(clippy::cast_precision_loss)]
    if service == "dynamodb"
        && matches!(operation, "PutItem" | "UpdateItem")
        && requests > 0
        && wcu / (requests as f64) >= 4.0
    {
        return Some(
            "High WCU per write; check item size or GSI ALL-projection write amplification",
        );
    }
    if service == "s3" && operation == "ListObjectsV2" && requests >= 100 {
        return Some(
            "Frequent S3 LIST calls cost 12.5x GET; cache listings or use event notifications",
        );
    }
    if service == "dynamodb" && operation == "TransactWriteItems" && rcu + wcu > 0.0 {
        return Some(
            "Transactions charge 2x WCU; use conditional PutItem/UpdateItem when single-item",
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_compute_finops_usd_attribution_and_hotspots() {
        let tracker = FinOpsTracker::new(1_000_000);
        // 100k DynamoDB writes at 5 WCU each = 500k WCU -> 0.625 USD
        for _ in 0..10 {
            tracker.record(&FinOpsSample {
                service: "dynamodb",
                operation: "PutItem",
                resource: Some("orders"),
                wcu: 50_000.0,
                ..FinOpsSample::default()
            });
        }
        // 1k S3 PutObject -> 0.005 USD
        for _ in 0..1000 {
            tracker.record(&FinOpsSample {
                service: "s3",
                operation: "PutObject",
                resource: Some("assets"),
                bytes_in: 4096,
                ..FinOpsSample::default()
            });
        }

        let report = tracker.report(1_010_000, 1_073_741_824, 0);
        assert!((report.total_observed_usd - 0.630).abs() < 0.001);
        assert!((report.monthly_storage_usd - 0.25).abs() < 0.001);
        assert_eq!(report.top_hotspots[0].service, "dynamodb");
        assert_eq!(report.top_hotspots[0].operation, "PutItem");
        assert!(report.top_hotspots[0].hint.is_some());
    }
}
