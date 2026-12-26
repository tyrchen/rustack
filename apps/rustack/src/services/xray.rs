//! Pure-Rust AWS X-Ray (`xray`) REST-JSON implementation fused with Rustack's
//! live gateway [`TraceStore`].
//!
//! Supported endpoints:
//! - `POST /TraceSegments` (`PutTraceSegments`)
//! - `POST /TelemetryRecords` (`PutTelemetryRecords`)
//! - `POST /TraceSummaries` (`GetTraceSummaries`)
//! - `POST /Traces` (`BatchGetTraces`)
//! - `POST /ServiceGraph` (`GetServiceGraph`)
//! - `POST /SamplingRules` (`GetSamplingRules`)
//! - `POST /CreateSamplingRule` (`CreateSamplingRule`)
//! - `POST /DeleteSamplingRule` (`DeleteSamplingRule`)

use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use dashmap::DashMap;
use http::{Method, StatusCode, header::AUTHORIZATION};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use rustack_core::{ServiceId, clock::global as sim_clock, trace_ctx::TraceStore};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::service::{GatewayBody, ServiceRouter, gateway_body_from_string};

const MAX_XRAY_BODY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
struct StoredSegment {
    id: String,
    name: String,
    start_time: f64,
    end_time: f64,
    fault: bool,
    error: bool,
    throttle: bool,
    http_status: Option<u16>,
    subsegments: Vec<String>,
    raw_document: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
struct SamplingRuleRecord {
    rule_name: String,
    rule_arn: String,
    resource_arn: String,
    priority: i32,
    fixed_rate: f64,
    reservoir_size: i32,
    service_name: String,
    service_type: String,
    host: String,
    #[serde(rename = "HTTPMethod")]
    http_method: String,
    #[serde(rename = "URLPath")]
    url_path: String,
    version: i32,
}

/// Pure-Rust AWS X-Ray provider backed by in-memory segment storage and fused
/// with the gateway's [`TraceStore`] for live service dependency graph generation.
/// In-memory hot snapshot of AWS X-Ray segments and sampling rules.
#[derive(Debug, Clone)]
pub(crate) struct XRaySnapshot {
    segments_by_trace: Vec<(String, Vec<StoredSegment>)>,
    sampling_rules: Vec<(String, SamplingRuleRecord)>,
    telemetry_records_total: u64,
}

#[derive(Debug)]
pub(crate) struct RustackXRay {
    region: String,
    account_id: String,
    traces: Arc<TraceStore>,
    segments_by_trace: DashMap<String, Vec<StoredSegment>>,
    sampling_rules: DashMap<String, SamplingRuleRecord>,
    telemetry_records_total: AtomicU64,
}

impl RustackXRay {
    pub(crate) fn new(region: String, account_id: String, traces: Arc<TraceStore>) -> Self {
        let provider = Self {
            region,
            account_id,
            traces,
            segments_by_trace: DashMap::new(),
            sampling_rules: DashMap::new(),
            telemetry_records_total: AtomicU64::new(0),
        };
        provider.seed_default_sampling_rule();
        provider
    }

    fn seed_default_sampling_rule(&self) {
        let arn = format!(
            "arn:aws:xray:{}:{}:sampling-rule/Default",
            self.region, self.account_id
        );
        self.sampling_rules.insert(
            "Default".to_owned(),
            SamplingRuleRecord {
                rule_name: "Default".to_owned(),
                rule_arn: arn,
                resource_arn: "*".to_owned(),
                priority: 10_000,
                fixed_rate: 0.05,
                reservoir_size: 1,
                service_name: "*".to_owned(),
                service_type: "*".to_owned(),
                host: "*".to_owned(),
                http_method: "*".to_owned(),
                url_path: "*".to_owned(),
                version: 1,
            },
        );
    }

    /// Clear all ingested X-Ray segments, custom sampling rules, and telemetry counters.
    pub(crate) fn reset(&self) {
        self.segments_by_trace.clear();
        self.sampling_rules.clear();
        self.telemetry_records_total.store(0, Ordering::Relaxed);
        self.seed_default_sampling_rule();
    }

    pub(crate) fn export_snapshot(&self) -> XRaySnapshot {
        XRaySnapshot {
            segments_by_trace: self
                .segments_by_trace
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            sampling_rules: self
                .sampling_rules
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            telemetry_records_total: self.telemetry_records_total.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn import_snapshot(&self, snapshot: XRaySnapshot) {
        self.segments_by_trace.clear();
        self.sampling_rules.clear();
        for (k, v) in snapshot.segments_by_trace {
            self.segments_by_trace.insert(k, v);
        }
        for (k, v) in snapshot.sampling_rules {
            self.sampling_rules.insert(k, v);
        }
        self.telemetry_records_total
            .store(snapshot.telemetry_records_total, Ordering::Relaxed);
    }

    /// Summary metrics for `/_rustack/admin/stats` and Chaos Studio.
    #[must_use]
    pub(crate) fn stats_summary(&self) -> Value {
        let segment_count: usize = self.segments_by_trace.iter().map(|e| e.value().len()).sum();
        json!({
            "tracesIngested": self.segments_by_trace.len(),
            "segmentsIngested": segment_count,
            "samplingRules": self.sampling_rules.len(),
            "telemetryRecords": self.telemetry_records_total.load(Ordering::Relaxed),
        })
    }

    #[allow(clippy::too_many_lines)]
    fn put_trace_segments(&self, body: &Value) -> Value {
        let docs = body
            .get("TraceSegmentDocuments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut unprocessed = Vec::new();
        for doc_val in docs {
            let Some(raw) = doc_val.as_str() else {
                unprocessed.push(json!({
                    "ErrorCode": "InvalidSegment",
                    "Message": "Segment document must be a JSON string"
                }));
                continue;
            };
            let parsed: Value = match serde_json::from_str(raw) {
                Ok(v) => v,
                Err(err) => {
                    unprocessed.push(json!({
                        "ErrorCode": "InvalidSegment",
                        "Message": format!("Malformed segment JSON: {err}")
                    }));
                    continue;
                }
            };
            let Some(id) = parsed.get("id").and_then(Value::as_str).map(str::to_owned) else {
                unprocessed.push(json!({
                    "ErrorCode": "InvalidSegment",
                    "Message": "Segment missing required field 'id'"
                }));
                continue;
            };
            let Some(trace_id) = parsed
                .get("trace_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
            else {
                unprocessed.push(json!({
                    "Id": id,
                    "ErrorCode": "InvalidSegment",
                    "Message": "Segment missing required field 'trace_id'"
                }));
                continue;
            };
            let name = parsed
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            #[allow(clippy::cast_precision_loss)]
            let now_secs = sim_clock().now_millis() as f64 / 1000.0;
            let start_time = parsed
                .get("start_time")
                .and_then(Value::as_f64)
                .unwrap_or(now_secs);
            let end_time = parsed
                .get("end_time")
                .and_then(Value::as_f64)
                .unwrap_or(start_time);
            let fault = parsed
                .get("fault")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let error = parsed
                .get("error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let throttle = parsed
                .get("throttle")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let http_status = parsed
                .pointer("/http/response/status")
                .and_then(Value::as_u64)
                .and_then(|s| u16::try_from(s).ok());
            let subsegments = parsed
                .get("subsegments")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|s| s.get("name").and_then(Value::as_str).map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();

            let seg = StoredSegment {
                id,
                name,
                start_time,
                end_time,
                fault,
                error,
                throttle,
                http_status,
                subsegments,
                raw_document: raw.to_owned(),
            };
            self.segments_by_trace
                .entry(trace_id)
                .or_default()
                .push(seg);
        }
        json!({ "UnprocessedTraceSegments": unprocessed })
    }

    #[allow(clippy::too_many_lines)]
    fn get_trace_summaries(&self, body: &Value) -> Value {
        let start_time = body.get("StartTime").and_then(Value::as_f64);
        let end_time = body.get("EndTime").and_then(Value::as_f64);
        let filter_expr = body
            .get("FilterExpression")
            .and_then(Value::as_str)
            .unwrap_or("");
        let require_fault = filter_expr.contains("fault = true");
        let require_error = filter_expr.contains("error = true");
        let service_filter = extract_filter_service_name(filter_expr);

        let mut summaries = Vec::new();
        for entry in &self.segments_by_trace {
            let segs = entry.value();
            if segs.is_empty() {
                continue;
            }
            let min_start = segs
                .iter()
                .map(|s| s.start_time)
                .fold(f64::INFINITY, f64::min);
            let max_end = segs
                .iter()
                .map(|s| s.end_time)
                .fold(f64::NEG_INFINITY, f64::max);
            if let Some(st) = start_time
                && max_end < st
            {
                continue;
            }
            if let Some(et) = end_time
                && min_start > et
            {
                continue;
            }
            let has_fault = segs.iter().any(|s| s.fault);
            let has_error = segs.iter().any(|s| s.error);
            let has_throttle = segs.iter().any(|s| s.throttle);
            if require_fault && !has_fault {
                continue;
            }
            if require_error && !has_error {
                continue;
            }
            if let Some(ref svc) = service_filter
                && !segs.iter().any(|s| s.name.eq_ignore_ascii_case(svc))
            {
                continue;
            }
            let duration = (max_end - min_start).max(0.0);
            let status = segs.iter().find_map(|s| s.http_status).unwrap_or(200);
            let service_ids: Vec<Value> = segs
                .iter()
                .map(|s| json!({ "Name": s.name, "Type": "AWS::Service" }))
                .collect();
            summaries.push(json!({
                "Id": entry.key(),
                "Duration": duration,
                "ResponseTime": duration,
                "HasFault": has_fault,
                "HasError": has_error,
                "HasThrottle": has_throttle,
                "Http": { "HttpStatus": status },
                "ServiceIds": service_ids,
            }));
        }

        // Also include recent gateway spans not already present in explicit X-Ray segments.
        let gateway_spans = self.traces.query(None, None, 256);
        let mut by_gw_trace: BTreeMap<String, Vec<rustack_core::trace_ctx::TraceSpan>> =
            BTreeMap::new();
        for sp in gateway_spans {
            let xray_id = format_xray_trace_id(&sp.trace_id);
            if !self.segments_by_trace.contains_key(&xray_id) {
                by_gw_trace.entry(xray_id).or_default().push(sp);
            }
        }
        for (xray_id, spans) in by_gw_trace {
            let has_fault = spans.iter().any(|s| s.status >= 500 || s.error.is_some());
            let has_error = spans.iter().any(|s| (400..500).contains(&s.status));
            let has_throttle = spans.iter().any(|s| s.status == 429 || s.status == 503);
            if require_fault && !has_fault {
                continue;
            }
            if require_error && !has_error {
                continue;
            }
            if let Some(ref svc) = service_filter
                && !spans.iter().any(|s| s.service.eq_ignore_ascii_case(svc))
            {
                continue;
            }
            #[allow(clippy::cast_precision_loss)]
            let total_dur = spans.iter().map(|s| s.duration_us).sum::<u64>() as f64 / 1_000_000.0;
            let status = spans.first().map_or(200, |s| s.status);
            let service_ids: Vec<Value> = spans
                .iter()
                .map(|s| json!({ "Name": s.service, "Type": "AWS::Service" }))
                .collect();
            summaries.push(json!({
                "Id": xray_id,
                "Duration": total_dur,
                "ResponseTime": total_dur,
                "HasFault": has_fault,
                "HasError": has_error,
                "HasThrottle": has_throttle,
                "Http": { "HttpStatus": status },
                "ServiceIds": service_ids,
            }));
        }

        #[allow(clippy::cast_precision_loss)]
        let approx_time = sim_clock().now_millis() as f64 / 1000.0;
        let processed = summaries.len();
        json!({
            "TraceSummaries": summaries,
            "ApproximateTime": approx_time,
            "TracesProcessedCount": processed,
        })
    }

    fn batch_get_traces(&self, body: &Value) -> Value {
        let requested = body
            .get("TraceIds")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut traces_out = Vec::new();
        let mut unprocessed = Vec::new();
        let gw_spans = self.traces.query(None, None, 512);

        for id_val in requested {
            let Some(trace_id) = id_val.as_str() else {
                continue;
            };
            if let Some(segs) = self.segments_by_trace.get(trace_id) {
                let min_start = segs
                    .iter()
                    .map(|s| s.start_time)
                    .fold(f64::INFINITY, f64::min);
                let max_end = segs
                    .iter()
                    .map(|s| s.end_time)
                    .fold(f64::NEG_INFINITY, f64::max);
                let seg_json: Vec<Value> = segs
                    .iter()
                    .map(|s| {
                        json!({
                            "Id": s.id,
                            "Document": s.raw_document,
                        })
                    })
                    .collect();
                traces_out.push(json!({
                    "Id": trace_id,
                    "Duration": (max_end - min_start).max(0.0),
                    "LimitExceeded": false,
                    "Segments": seg_json,
                }));
                continue;
            }
            let matching_gw: Vec<_> = gw_spans
                .iter()
                .filter(|sp| {
                    sp.trace_id == trace_id || format_xray_trace_id(&sp.trace_id) == trace_id
                })
                .collect();
            if matching_gw.is_empty() {
                unprocessed.push(Value::String(trace_id.to_owned()));
            } else {
                #[allow(clippy::cast_precision_loss)]
                let dur =
                    matching_gw.iter().map(|s| s.duration_us).sum::<u64>() as f64 / 1_000_000.0;
                let seg_json: Vec<Value> = matching_gw
                    .iter()
                    .map(|sp| {
                        #[allow(clippy::cast_precision_loss)]
                        let start_s = sp.start_ms as f64 / 1000.0;
                        #[allow(clippy::cast_precision_loss)]
                        let end_s = start_s + (sp.duration_us as f64 / 1_000_000.0);
                        let doc = json!({
                            "id": sp.span_id,
                            "trace_id": trace_id,
                            "name": sp.service,
                            "start_time": start_s,
                            "end_time": end_s,
                            "fault": sp.status >= 500 || sp.error.is_some(),
                            "error": (400..500).contains(&sp.status),
                            "http": { "response": { "status": sp.status } },
                            "annotations": {
                                "operation": sp.operation,
                                "resource": sp.resource,
                            }
                        })
                        .to_string();
                        json!({ "Id": sp.span_id, "Document": doc })
                    })
                    .collect();
                traces_out.push(json!({
                    "Id": trace_id,
                    "Duration": dur,
                    "LimitExceeded": false,
                    "Segments": seg_json,
                }));
            }
        }
        json!({
            "Traces": traces_out,
            "UnprocessedTraceIds": unprocessed,
        })
    }

    /// Build the fused AWS X-Ray `GetServiceGraph` dependency map from both ingested
    /// segments/subsegments and live gateway `TraceStore` spans.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub(crate) fn build_service_graph(&self) -> Value {
        #[derive(Default)]
        struct NodeStats {
            ok: u64,
            error: u64,
            fault: u64,
            throttle: u64,
            total: u64,
            total_response_secs: f64,
            edges: BTreeMap<String, EdgeStats>,
        }
        #[derive(Default)]
        struct EdgeStats {
            ok: u64,
            error: u64,
            fault: u64,
            total: u64,
            total_response_secs: f64,
        }

        let mut nodes: BTreeMap<String, NodeStats> = BTreeMap::new();

        // 1. Ingest explicit X-Ray segments & subsegment edges.
        for entry in &self.segments_by_trace {
            for seg in entry.value() {
                let dur = (seg.end_time - seg.start_time).max(0.0);
                let node = nodes.entry(seg.name.clone()).or_default();
                node.total += 1;
                node.total_response_secs += dur;
                if seg.fault {
                    node.fault += 1;
                } else if seg.error {
                    node.error += 1;
                } else {
                    node.ok += 1;
                }
                if seg.throttle {
                    node.throttle += 1;
                }
                for child in &seg.subsegments {
                    let edge = node.edges.entry(child.clone()).or_default();
                    edge.total += 1;
                    edge.total_response_secs += dur;
                    if seg.fault {
                        edge.fault += 1;
                    } else if seg.error {
                        edge.error += 1;
                    } else {
                        edge.ok += 1;
                    }
                }
                for child in &seg.subsegments {
                    nodes.entry(child.clone()).or_default();
                }
            }
        }

        // 2. Fuse live gateway TraceStore spans (Client -> AWS service + parent->child spans).
        let gw_spans = self.traces.query(None, None, 512);
        let span_by_id: HashMap<String, String> = gw_spans
            .iter()
            .map(|s| (s.span_id.clone(), s.service.clone()))
            .collect();
        for sp in &gw_spans {
            #[allow(clippy::cast_precision_loss)]
            let dur = sp.duration_us as f64 / 1_000_000.0;
            let is_fault = sp.status >= 500 || sp.error.is_some();
            let is_error = (400..500).contains(&sp.status);
            let is_throttle = sp.status == 429 || sp.status == 503;

            let target = nodes.entry(sp.service.clone()).or_default();
            target.total += 1;
            target.total_response_secs += dur;
            if is_fault {
                target.fault += 1;
            } else if is_error {
                target.error += 1;
            } else {
                target.ok += 1;
            }
            if is_throttle {
                target.throttle += 1;
            }

            let caller = sp
                .parent_span_id
                .as_ref()
                .and_then(|pid| span_by_id.get(pid))
                .cloned()
                .unwrap_or_else(|| "client".to_owned());
            if caller != sp.service {
                let caller_node = nodes.entry(caller).or_default();
                let edge = caller_node.edges.entry(sp.service.clone()).or_default();
                edge.total += 1;
                edge.total_response_secs += dur;
                if is_fault {
                    edge.fault += 1;
                } else if is_error {
                    edge.error += 1;
                } else {
                    edge.ok += 1;
                }
            }
        }

        let ref_ids: HashMap<String, usize> = nodes
            .keys()
            .enumerate()
            .map(|(i, name)| (name.clone(), i + 1))
            .collect();
        #[allow(clippy::cast_precision_loss)]
        let now_secs = sim_clock().now_millis() as f64 / 1000.0;

        let services_json: Vec<Value> = nodes
            .iter()
            .map(|(name, stats)| {
                let ref_id = ref_ids.get(name).copied().unwrap_or(0);
                let svc_type = if name == "client" {
                    "client"
                } else {
                    "AWS::Service"
                };
                let edges_json: Vec<Value> = stats
                    .edges
                    .iter()
                    .map(|(target, es)| {
                        json!({
                            "ReferenceId": ref_ids.get(target).copied().unwrap_or(0),
                            "StartTime": now_secs,
                            "EndTime": now_secs,
                            "SummaryStatistics": {
                                "OkCount": es.ok,
                                "ErrorStatistics": {
                                    "ThrottleCount": 0,
                                    "OtherCount": es.error,
                                    "TotalCount": es.error,
                                },
                                "FaultStatistics": {
                                    "OtherCount": es.fault,
                                    "TotalCount": es.fault,
                                },
                                "TotalCount": es.total,
                                "TotalResponseTime": es.total_response_secs,
                            }
                        })
                    })
                    .collect();
                json!({
                    "ReferenceId": ref_id,
                    "Name": name,
                    "Names": [name],
                    "Root": name == "client",
                    "AccountId": self.account_id,
                    "Type": svc_type,
                    "State": "active",
                    "StartTime": now_secs,
                    "EndTime": now_secs,
                    "SummaryStatistics": {
                        "OkCount": stats.ok,
                        "ErrorStatistics": {
                            "ThrottleCount": stats.throttle,
                            "OtherCount": stats.error,
                            "TotalCount": stats.error + stats.throttle,
                        },
                        "FaultStatistics": {
                            "OtherCount": stats.fault,
                            "TotalCount": stats.fault,
                        },
                        "TotalCount": stats.total,
                        "TotalResponseTime": stats.total_response_secs,
                    },
                    "Edges": edges_json,
                })
            })
            .collect();

        json!({
            "StartTime": now_secs,
            "EndTime": now_secs,
            "Services": services_json,
            "ContainsOldGroupVersions": false,
        })
    }

    fn create_sampling_rule(&self, body: &Value) -> Result<Value, (StatusCode, String)> {
        let Some(rule) = body.get("SamplingRule") else {
            return Err((
                StatusCode::BAD_REQUEST,
                "SamplingRule is required".to_owned(),
            ));
        };
        let rule_name = rule
            .get("RuleName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || format!("rule-{}", &Uuid::new_v4().simple().to_string()[..8]),
                str::to_owned,
            );
        let arn = format!(
            "arn:aws:xray:{}:{}:sampling-rule/{rule_name}",
            self.region, self.account_id
        );
        let record = SamplingRuleRecord {
            rule_name: rule_name.clone(),
            rule_arn: arn,
            resource_arn: rule
                .get("ResourceARN")
                .and_then(Value::as_str)
                .unwrap_or("*")
                .to_owned(),
            priority: i32::try_from(rule.get("Priority").and_then(Value::as_i64).unwrap_or(100))
                .unwrap_or(100),
            fixed_rate: rule
                .get("FixedRate")
                .and_then(Value::as_f64)
                .unwrap_or(0.05),
            reservoir_size: i32::try_from(
                rule.get("ReservoirSize")
                    .and_then(Value::as_i64)
                    .unwrap_or(1),
            )
            .unwrap_or(1),
            service_name: rule
                .get("ServiceName")
                .and_then(Value::as_str)
                .unwrap_or("*")
                .to_owned(),
            service_type: rule
                .get("ServiceType")
                .and_then(Value::as_str)
                .unwrap_or("*")
                .to_owned(),
            host: rule
                .get("Host")
                .and_then(Value::as_str)
                .unwrap_or("*")
                .to_owned(),
            http_method: rule
                .get("HTTPMethod")
                .and_then(Value::as_str)
                .unwrap_or("*")
                .to_owned(),
            url_path: rule
                .get("URLPath")
                .and_then(Value::as_str)
                .unwrap_or("*")
                .to_owned(),
            version: 1,
        };
        let now = sim_clock().now_secs();
        self.sampling_rules.insert(rule_name, record.clone());
        Ok(json!({
            "SamplingRuleRecord": {
                "SamplingRule": record,
                "CreatedAt": now,
                "ModifiedAt": now,
            }
        }))
    }

    fn get_sampling_rules(&self) -> Value {
        let now = sim_clock().now_secs();
        let records: Vec<Value> = self
            .sampling_rules
            .iter()
            .map(|e| {
                json!({
                    "SamplingRule": e.value(),
                    "CreatedAt": now,
                    "ModifiedAt": now,
                })
            })
            .collect();
        json!({ "SamplingRuleRecords": records })
    }

    fn delete_sampling_rule(&self, body: &Value) -> Value {
        let name = body.get("RuleName").and_then(Value::as_str).or_else(|| {
            body.get("RuleARN")
                .and_then(Value::as_str)
                .and_then(|arn| arn.rsplit('/').next())
        });
        let removed = name
            .and_then(|n| self.sampling_rules.remove(n))
            .map(|(_, r)| r);
        let now = sim_clock().now_secs();
        json!({
            "SamplingRuleRecord": removed.map(|r| json!({
                "SamplingRule": r,
                "CreatedAt": now,
                "ModifiedAt": now,
            }))
        })
    }

    fn dispatch(&self, path: &str, body: &Value) -> (StatusCode, Value) {
        match path {
            "/TraceSegments" => (StatusCode::OK, self.put_trace_segments(body)),
            "/TelemetryRecords" => {
                let count = body
                    .get("TelemetryRecords")
                    .and_then(Value::as_array)
                    .map_or(1, Vec::len);
                self.telemetry_records_total
                    .fetch_add(count as u64, Ordering::Relaxed);
                (StatusCode::OK, json!({}))
            }
            "/TraceSummaries" => (StatusCode::OK, self.get_trace_summaries(body)),
            "/Traces" => (StatusCode::OK, self.batch_get_traces(body)),
            "/ServiceGraph" => (StatusCode::OK, self.build_service_graph()),
            "/SamplingRules" => (StatusCode::OK, self.get_sampling_rules()),
            "/CreateSamplingRule" => match self.create_sampling_rule(body) {
                Ok(v) => (StatusCode::OK, v),
                Err((st, msg)) => (st, json!({ "Message": msg })),
            },
            "/DeleteSamplingRule" => (StatusCode::OK, self.delete_sampling_rule(body)),
            _ => (
                StatusCode::BAD_REQUEST,
                json!({ "Message": format!("Unsupported X-Ray endpoint: {path}") }),
            ),
        }
    }
}

fn format_xray_trace_id(hex32: &str) -> String {
    if hex32.starts_with("1-") {
        return hex32.to_owned();
    }
    let prefix = &hex32[..8.min(hex32.len())];
    let rest = &hex32[8.min(hex32.len())..];
    format!("1-{prefix}-{rest}")
}

fn extract_filter_service_name(expr: &str) -> Option<String> {
    let needle = "service(\"";
    let start = expr.find(needle)? + needle.len();
    let rest = expr.get(start..)?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn json_http_response(status: StatusCode, body: &Value) -> http::Response<GatewayBody> {
    let mut resp = http::Response::new(gateway_body_from_string(body.to_string()));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    resp
}

/// Gateway [`ServiceRouter`] adapter for AWS X-Ray.
pub(crate) struct XRayServiceRouter {
    provider: Arc<RustackXRay>,
}

impl XRayServiceRouter {
    pub(crate) fn new(provider: Arc<RustackXRay>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for XRayServiceRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::XRay
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        let path = req.uri().path();
        if matches!(
            path,
            "/TraceSegments"
                | "/TelemetryRecords"
                | "/TraceSummaries"
                | "/Traces"
                | "/ServiceGraph"
                | "/SamplingRules"
                | "/CreateSamplingRule"
                | "/DeleteSamplingRule"
        ) {
            return true;
        }
        req.headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|auth| auth.contains("/xray/aws4_request"))
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let path = req.uri().path().to_owned();
            if *req.method() != Method::POST {
                return Ok(json_http_response(
                    StatusCode::METHOD_NOT_ALLOWED,
                    &json!({ "Message": "X-Ray endpoints require POST" }),
                ));
            }
            let body_bytes = match Limited::new(req.into_body(), MAX_XRAY_BODY_BYTES)
                .collect()
                .await
            {
                Ok(c) => c.to_bytes(),
                Err(_) => {
                    return Ok(json_http_response(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        &json!({ "Message": "X-Ray request body exceeds limit" }),
                    ));
                }
            };
            let body: Value = if body_bytes.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(err) => {
                        return Ok(json_http_response(
                            StatusCode::BAD_REQUEST,
                            &json!({ "Message": format!("Invalid JSON body: {err}") }),
                        ));
                    }
                }
            };
            let (status, out) = provider.dispatch(&path, &body);
            Ok(json_http_response(status, &out))
        })
    }
}
