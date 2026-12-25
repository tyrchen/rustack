//! Bounded ring-buffer AWS request recorder (`/_rustack/recorder`).
//!
//! Designed for zero hot-path overhead when disabled: [`RequestRecorder::is_enabled`]
//! executes a single `Relaxed` atomic load and short-circuits before allocating.

use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use parking_lot::Mutex;
use serde::Serialize;

/// Default maximum number of recent requests retained in memory.
pub const DEFAULT_RECORDER_CAPACITY: usize = 1_000;

/// One recorded AWS request/response exchange.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedRequest {
    /// Monotonically increasing sequence ID.
    pub seq: u64,
    /// Wall-clock or virtual timestamp in Unix milliseconds.
    pub timestamp_ms: i64,
    /// HTTP method (`GET`, `POST`, `PUT`, ...).
    pub method: String,
    /// Request path (query string stripped or preserved, bounded length).
    pub path: String,
    /// Matched AWS service name.
    pub service: String,
    /// Inferred or header-declared AWS operation name.
    pub operation: String,
    /// Optional target resource (bucket/table name).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// HTTP response status code.
    pub status: u16,
    /// End-to-end latency in microseconds.
    pub latency_us: u64,
    /// Optional fault action triggered on this request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
    /// Optional physics throttling or delay marker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub physics: Option<String>,
    /// Optional `X-Amz-Target` header value for faithful JSON-RPC replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Optional bounded, secret-redacted request body preview for replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
}

/// Redact sensitive AWS credential/secret JSON fields before storing a request
/// body in the recorder or `.rustack-repro` export.
#[must_use]
pub fn redact_sensitive_body(raw: &str, max_bytes: usize) -> String {
    let trimmed = if raw.len() > max_bytes {
        &raw[..raw.floor_char_boundary(max_bytes)]
    } else {
        raw
    };
    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return trimmed.to_owned();
    };
    redact_json_value(&mut val);
    serde_json::to_string(&val).unwrap_or_else(|_| trimmed.to_owned())
}

fn redact_json_value(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if matches!(
                    k.as_str(),
                    "SecretString"
                        | "SecretBinary"
                        | "Plaintext"
                        | "SecretAccessKey"
                        | "SessionToken"
                        | "Password"
                        | "Authorization"
                ) {
                    *v = serde_json::Value::String("[REDACTED]".to_owned());
                } else {
                    redact_json_value(v);
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                redact_json_value(item);
            }
        }
        _ => {}
    }
}

/// Filter options for querying recorded requests.
#[derive(Debug, Default, Clone)]
pub struct RecorderFilter<'a> {
    /// Maximum number of entries to return (newest first).
    pub limit: usize,
    /// Optional service filter (case-insensitive).
    pub service: Option<&'a str>,
    /// Optional operation filter (case-insensitive).
    pub operation: Option<&'a str>,
    /// Optional minimum HTTP status filter (e.g. `400` for errors only).
    pub min_status: Option<u16>,
}

static BODY_CAPTURE_ENABLED: AtomicBool = AtomicBool::new(false);

/// Lock-free check whether any active recorder wants bounded redacted request
/// bodies attached via [`crate::telemetry::RequestTelemetry`].
#[must_use]
#[inline]
pub fn is_body_capture_enabled() -> bool {
    BODY_CAPTURE_ENABLED.load(Ordering::Relaxed)
}

/// Bounded ring-buffer request recorder.
#[derive(Debug)]
pub struct RequestRecorder {
    enabled: AtomicBool,
    capacity: usize,
    next_seq: AtomicU64,
    entries: Mutex<VecDeque<RecordedRequest>>,
}

impl Default for RequestRecorder {
    fn default() -> Self {
        Self::new(false, DEFAULT_RECORDER_CAPACITY)
    }
}

impl RequestRecorder {
    /// Create a new recorder with the given initial state and ring capacity.
    #[must_use]
    pub fn new(enabled: bool, capacity: usize) -> Self {
        let cap = capacity.clamp(16, 100_000);
        if enabled {
            BODY_CAPTURE_ENABLED.store(true, Ordering::Release);
        }
        Self {
            enabled: AtomicBool::new(enabled),
            capacity: cap,
            next_seq: AtomicU64::new(1),
            entries: Mutex::new(VecDeque::with_capacity(cap.min(1024))),
        }
    }

    /// Whether request recording is currently enabled.
    #[must_use]
    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Enable or disable recording at runtime.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
        BODY_CAPTURE_ENABLED.store(enabled, Ordering::Release);
    }

    /// Configured ring capacity.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Current number of buffered records.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    /// Whether no records are currently buffered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }

    /// Append a record to the ring buffer, evicting the oldest if at capacity.
    pub fn record(&self, mut entry: RecordedRequest) {
        if !self.is_enabled() {
            return;
        }
        entry.seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.entries.lock();
        if guard.len() >= self.capacity {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    /// Query buffered entries matching the filter, ordered newest-first.
    #[must_use]
    pub fn query(&self, filter: &RecorderFilter<'_>) -> Vec<RecordedRequest> {
        let limit = if filter.limit == 0 {
            100
        } else {
            filter.limit.min(self.capacity)
        };
        let guard = self.entries.lock();
        guard
            .iter()
            .rev()
            .filter(|item| {
                if let Some(svc) = filter.service
                    && !item.service.eq_ignore_ascii_case(svc)
                {
                    return false;
                }
                if let Some(op) = filter.operation
                    && !item.operation.eq_ignore_ascii_case(op)
                {
                    return false;
                }
                if let Some(min_status) = filter.min_status
                    && item.status < min_status
                {
                    return false;
                }
                true
            })
            .take(limit)
            .cloned()
            .collect()
    }

    /// Clear all buffered records and return how many were dropped.
    pub fn clear(&self) -> usize {
        let mut guard = self.entries.lock();
        let n = guard.len();
        guard.clear();
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_evict_oldest_entries_and_filter_newest_first() {
        let recorder = RequestRecorder::new(true, 16);
        for i in 0..20u64 {
            recorder.record(RecordedRequest {
                seq: 0,
                timestamp_ms: 1_700_000_000_000 + i.cast_signed(),
                method: "POST".to_owned(),
                path: "/".to_owned(),
                service: if i % 2 == 0 { "dynamodb" } else { "s3" }.to_owned(),
                operation: "GetItem".to_owned(),
                resource: Some("orders".to_owned()),
                status: if i == 19 { 503 } else { 200 },
                latency_us: 100 + i,
                fault: None,
                physics: None,
                target: None,
                request_body: None,
            });
        }

        assert_eq!(recorder.len(), 16);
        let latest = recorder.query(&RecorderFilter {
            limit: 5,
            service: Some("s3"),
            operation: None,
            min_status: Some(500),
        });
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].seq, 20);
        assert_eq!(latest[0].status, 503);
    }
}
