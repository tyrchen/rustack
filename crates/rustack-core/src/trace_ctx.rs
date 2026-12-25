//! Distributed W3C `traceparent` / AWS X-Ray trace context and bounded span store.
//!
//! Captures gateway and cross-service event-mesh spans (`S3 -> EventBridge /
//! SQS -> Lambda ESM -> DynamoDB`) into a bounded in-memory ring buffer exposed
//! via `GET /_rustack/traces`, with optional best-effort OTLP HTTP/JSON export
//! when `RUSTACK_OTLP_ENDPOINT` is configured.

use std::collections::VecDeque;

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

const DEFAULT_TRACE_CAPACITY: usize = 512;

/// Parsed or synthesized W3C `TraceContext` (`00-<trace_id>-<span_id>-01`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TraceContext {
    /// 32-hex-character trace ID.
    pub trace_id: String,
    /// 16-hex-character span ID.
    pub span_id: String,
    /// Optional 16-hex-character parent span ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
}

impl TraceContext {
    /// Parse an incoming W3C `traceparent` header or mint a fresh deterministic
    /// child/root span using [`crate::rng::global`].
    #[must_use]
    pub fn from_traceparent_or_new(header: Option<&str>) -> Self {
        let span_id = format!("{:016x}", crate::rng::global().next_u64());
        if let Some(raw) = header {
            let mut parts = raw.trim().split('-');
            let _version = parts.next();
            if let (Some(trace_id), Some(parent_span)) = (parts.next(), parts.next())
                && trace_id.len() == 32
                && parent_span.len() == 16
                && trace_id.bytes().all(|b| b.is_ascii_hexdigit())
                && parent_span.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Self {
                    trace_id: trace_id.to_ascii_lowercase(),
                    span_id,
                    parent_span_id: Some(parent_span.to_ascii_lowercase()),
                };
            }
        }
        let hi = crate::rng::global().next_u64();
        let lo = crate::rng::global().next_u64();
        Self {
            trace_id: format!("{hi:016x}{lo:016x}"),
            span_id,
            parent_span_id: None,
        }
    }

    /// Format as W3C `traceparent` header value.
    #[must_use]
    pub fn to_traceparent(&self) -> String {
        format!("00-{}-{}-01", self.trace_id, self.span_id)
    }

    /// Format as AWS X-Ray `X-Amzn-Trace-Id` header value.
    #[must_use]
    pub fn to_xray_header(&self) -> String {
        let t0 = &self.trace_id[..8.min(self.trace_id.len())];
        let rest = &self.trace_id[8.min(self.trace_id.len())..];
        format!("Root=1-{t0}-{rest};Parent={};Sampled=1", self.span_id)
    }

    /// Spawn a child span under the same trace ID (for async event mesh hops).
    #[must_use]
    pub fn child(&self) -> Self {
        Self {
            trace_id: self.trace_id.clone(),
            span_id: format!("{:016x}", crate::rng::global().next_u64()),
            parent_span_id: Some(self.span_id.clone()),
        }
    }
}

/// One completed distributed trace span.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceSpan {
    /// 32-hex trace ID.
    pub trace_id: String,
    /// 16-hex span ID.
    pub span_id: String,
    /// Optional 16-hex parent span ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    /// Service name (`"dynamodb"`, `"s3"`, `"sqs"`, `"events"`, `"lambda"`, ...).
    pub service: String,
    /// Operation name.
    pub operation: String,
    /// Optional target resource.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// Start timestamp in epoch milliseconds (`SimClock`).
    pub start_ms: i64,
    /// Duration in microseconds.
    pub duration_us: u64,
    /// HTTP status code (or `0` for internal async deliveries).
    pub status: u16,
    /// Optional error/fault annotation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Bounded ring-buffer store of recent distributed trace spans with optional
/// non-blocking OTLP push channel.
#[derive(Debug)]
pub struct TraceStore {
    capacity: usize,
    spans: Mutex<VecDeque<TraceSpan>>,
    otlp_tx: RwLock<Option<tokio::sync::mpsc::Sender<TraceSpan>>>,
}

impl Default for TraceStore {
    fn default() -> Self {
        Self::new(DEFAULT_TRACE_CAPACITY)
    }
}

impl TraceStore {
    /// Create a new trace store holding up to `capacity` recent spans.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(16);
        Self {
            capacity: cap,
            spans: Mutex::new(VecDeque::with_capacity(cap.min(256))),
            otlp_tx: RwLock::new(None),
        }
    }

    /// Attach a non-blocking channel feeding a background OTLP HTTP/JSON pusher.
    pub fn set_otlp_sender(&self, tx: tokio::sync::mpsc::Sender<TraceSpan>) {
        *self.otlp_tx.write() = Some(tx);
    }

    /// Record a completed span (and best-effort forward to OTLP pusher if attached).
    pub fn record(&self, span: TraceSpan) {
        if let Some(ref tx) = *self.otlp_tx.read() {
            let _ = tx.try_send(span.clone());
        }
        let mut guard = self.spans.lock();
        if guard.len() >= self.capacity {
            guard.pop_front();
        }
        guard.push_back(span);
    }

    /// Clear all stored spans.
    pub fn clear(&self) {
        self.spans.lock().clear();
    }

    /// Query recent spans (newest first), optionally filtered by `trace_id` or `service`.
    #[must_use]
    pub fn query(
        &self,
        trace_id: Option<&str>,
        service: Option<&str>,
        limit: usize,
    ) -> Vec<TraceSpan> {
        let guard = self.spans.lock();
        guard
            .iter()
            .rev()
            .filter(|s| {
                trace_id.is_none_or(|tid| s.trace_id == tid)
                    && service.is_none_or(|svc| s.service.eq_ignore_ascii_case(svc))
            })
            .take(limit)
            .cloned()
            .collect()
    }

    /// Total spans currently buffered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.spans.lock().len()
    }

    /// Whether the span buffer is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Render matching spans in standard OpenTelemetry OTLP/JSON (`resourceSpans`) format.
    #[must_use]
    pub fn to_otlp_json(
        &self,
        trace_id: Option<&str>,
        service: Option<&str>,
        limit: usize,
    ) -> serde_json::Value {
        let list = self.query(trace_id, service, limit);
        spans_to_otlp_json(&list)
    }
}

/// Convert an arbitrary slice of [`TraceSpan`]s into standard OTLP/JSON `resourceSpans`.
#[must_use]
pub fn spans_to_otlp_json(list: &[TraceSpan]) -> serde_json::Value {
    let spans: Vec<serde_json::Value> = list
        .iter()
        .map(|s| {
            let start_ns = s.start_ms.saturating_mul(1_000_000);
            let end_ns = start_ns
                .saturating_add(i64::try_from(s.duration_us.saturating_mul(1_000)).unwrap_or(0));
            let mut attrs = vec![
                serde_json::json!({"key": "aws.service", "value": {"stringValue": s.service}}),
                serde_json::json!({"key": "aws.operation", "value": {"stringValue": s.operation}}),
                serde_json::json!({"key": "http.status_code", "value": {"intValue": i64::from(s.status)}}),
            ];
            if let Some(ref res) = s.resource {
                attrs.push(serde_json::json!({"key": "aws.resource", "value": {"stringValue": res}}));
            }
            if let Some(ref err) = s.error {
                attrs.push(serde_json::json!({"key": "rustack.fault", "value": {"stringValue": err}}));
            }
            serde_json::json!({
                "traceId": s.trace_id,
                "spanId": s.span_id,
                "parentSpanId": s.parent_span_id.as_deref().unwrap_or(""),
                "name": format!("{}:{}", s.service, s.operation),
                "kind": 2,
                "startTimeUnixNano": start_ns.to_string(),
                "endTimeUnixNano": end_ns.to_string(),
                "attributes": attrs,
            })
        })
        .collect();

    serde_json::json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [{
                    "key": "service.name",
                    "value": { "stringValue": "rustack" }
                }]
            },
            "scopeSpans": [{
                "scope": { "name": "rustack.gateway", "version": env!("CARGO_PKG_VERSION") },
                "spans": spans,
            }]
        }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_parse_w3c_traceparent_and_create_child_spans() {
        let parent = TraceContext::from_traceparent_or_new(Some(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        ));
        assert_eq!(parent.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(parent.parent_span_id.as_deref(), Some("00f067aa0ba902b7"));

        let child = parent.child();
        assert_eq!(child.trace_id, parent.trace_id);
        assert_eq!(
            child.parent_span_id.as_deref(),
            Some(parent.span_id.as_str())
        );
        assert!(child.to_xray_header().starts_with("Root=1-4bf92f35-"));
    }
}
