//! Lock-free atomic gateway metrics and OpenMetrics / Prometheus exposition.
//!
//! Tracks per-`(service, operation)` request counts, status classes, simulated
//! throttling, fault injections, and fixed-bucket latency histograms without
//! taking locks on the hot path after the first observation of a key.

use std::{
    fmt::Write as _,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use dashmap::DashMap;
use serde::Serialize;

/// Fixed latency histogram upper bounds in microseconds (14 finite buckets + `+Inf`).
const BUCKET_BOUNDS_US: [u64; 14] = [
    100,       // 0.0001s (100 us)
    250,       // 0.00025s
    500,       // 0.0005s
    1_000,     // 0.001s (1 ms)
    2_500,     // 0.0025s
    5_000,     // 0.005s
    10_000,    // 0.01s (10 ms)
    25_000,    // 0.025s
    50_000,    // 0.05s
    100_000,   // 0.1s (100 ms)
    250_000,   // 0.25s
    500_000,   // 0.5s
    1_000_000, // 1.0s
    5_000_000, // 5.0s
];

const BUCKET_LABELS_SECS: [&str; 14] = [
    "0.0001", "0.00025", "0.0005", "0.001", "0.0025", "0.005", "0.01", "0.025", "0.05", "0.1",
    "0.25", "0.5", "1", "5",
];

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct MetricKey {
    service: &'static str,
    operation: Box<str>,
}

#[derive(Debug, Default)]
struct OperationCounters {
    requests_2xx: AtomicU64,
    requests_4xx: AtomicU64,
    requests_5xx: AtomicU64,
    throttled: AtomicU64,
    fault_injected: AtomicU64,
    duration_sum_us: AtomicU64,
    duration_count: AtomicU64,
    /// Non-cumulative per-bucket counts (indices `0..14` match `BUCKET_BOUNDS_US`,
    /// index `14` is `> 5s`). Accumulated into cumulative Prometheus buckets at scrape time.
    buckets: [AtomicU64; 15],
}

impl OperationCounters {
    fn observe(&self, status: u16, latency_us: u64, throttled: bool, fault_injected: bool) {
        match status {
            200..=399 => {
                self.requests_2xx.fetch_add(1, Ordering::Relaxed);
            }
            400..=499 => {
                self.requests_4xx.fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                self.requests_5xx.fetch_add(1, Ordering::Relaxed);
            }
        }
        if throttled {
            self.throttled.fetch_add(1, Ordering::Relaxed);
        }
        if fault_injected {
            self.fault_injected.fetch_add(1, Ordering::Relaxed);
        }
        self.duration_sum_us
            .fetch_add(latency_us, Ordering::Relaxed);
        self.duration_count.fetch_add(1, Ordering::Relaxed);

        let idx = BUCKET_BOUNDS_US
            .iter()
            .position(|&bound| latency_us <= bound)
            .unwrap_or(14);
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
    }

    fn approx_quantile_us(&self, quantile: f64) -> u64 {
        let total = self.duration_count.load(Ordering::Relaxed);
        if total == 0 {
            return 0;
        }
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let target = ((total as f64) * quantile).ceil().max(1.0) as u64;
        let mut cumulative = 0u64;
        for (idx, bucket) in self.buckets.iter().enumerate() {
            cumulative += bucket.load(Ordering::Relaxed);
            if cumulative >= target {
                return BUCKET_BOUNDS_US.get(idx).copied().unwrap_or(10_000_000);
            }
        }
        10_000_000
    }
}

/// JSON summary of one `(service, operation)` metric series.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationMetricSnapshot {
    /// AWS service name.
    pub service: &'static str,
    /// Operation name.
    pub operation: String,
    /// Total requests across all status codes.
    pub total: u64,
    /// Successful (`2xx`/`3xx`) requests.
    pub ok: u64,
    /// Client error (`4xx`) requests.
    pub client_errors: u64,
    /// Server error (`5xx`) requests.
    pub server_errors: u64,
    /// Simulated AWS throttles.
    pub throttled: u64,
    /// Chaos fault hits.
    pub fault_injected: u64,
    /// Mean latency in microseconds.
    pub avg_latency_us: f64,
    /// Approximate P50 upper bound in microseconds.
    pub p50_us: u64,
    /// Approximate P99 upper bound in microseconds.
    pub p99_us: u64,
}

/// JSON summary returned to the Inspector UI and diagnostic APIs.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricsSnapshot {
    /// Total requests completed across all services.
    pub total_requests: u64,
    /// Currently in-flight requests.
    pub active_requests: u64,
    /// Internal emulator overload rejections (distinct from simulated AWS throttles).
    pub internal_overload_total: u64,
    /// Total S3 bytes ingested.
    pub s3_bytes_in_total: u64,
    /// Total S3 bytes served.
    pub s3_bytes_out_total: u64,
    /// Per-operation breakdown sorted by service and operation name.
    pub operations: Vec<OperationMetricSnapshot>,
}

/// Shared lock-free gateway metrics collector.
#[derive(Debug, Default)]
pub struct GatewayMetrics {
    operations: DashMap<MetricKey, Arc<OperationCounters>>,
    active_requests: AtomicU64,
    internal_overload_total: AtomicU64,
    s3_bytes_in_total: AtomicU64,
    s3_bytes_out_total: AtomicU64,
}

impl GatewayMetrics {
    /// Create a new metrics collector.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Increment the in-flight request gauge.
    pub fn inc_active(&self) {
        self.active_requests.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrement the in-flight request gauge.
    pub fn dec_active(&self) {
        let _ = self
            .active_requests
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
    }

    /// Record an emulator internal overload rejection (`503` due to Rustack admission caps).
    pub fn record_internal_overload(&self) {
        self.internal_overload_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Record S3 ingress bytes.
    pub fn add_s3_bytes_in(&self, bytes: u64) {
        self.s3_bytes_in_total.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Record S3 egress bytes.
    pub fn add_s3_bytes_out(&self, bytes: u64) {
        self.s3_bytes_out_total.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Observe one completed AWS service request.
    pub fn observe(
        &self,
        service: &'static str,
        operation: &str,
        status: u16,
        latency_us: u64,
        throttled: bool,
        fault_injected: bool,
    ) {
        let key = MetricKey {
            service,
            operation: operation.into(),
        };
        if let Some(entry) = self.operations.get(&key) {
            entry.observe(status, latency_us, throttled, fault_injected);
            return;
        }
        let counters = self
            .operations
            .entry(key)
            .or_insert_with(|| Arc::new(OperationCounters::default()))
            .clone();
        counters.observe(status, latency_us, throttled, fault_injected);
    }

    /// Reset all counters (for example on `/_rustack/admin/reset`).
    pub fn reset(&self) {
        self.operations.clear();
        self.internal_overload_total.store(0, Ordering::Relaxed);
        self.s3_bytes_in_total.store(0, Ordering::Relaxed);
        self.s3_bytes_out_total.store(0, Ordering::Relaxed);
    }

    /// Return a structured JSON snapshot of current metrics.
    #[must_use]
    pub fn snapshot(&self) -> MetricsSnapshot {
        let mut entries: Vec<(MetricKey, Arc<OperationCounters>)> = self
            .operations
            .iter()
            .map(|e| (e.key().clone(), Arc::clone(e.value())))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut total_requests = 0u64;
        let mut ops = Vec::with_capacity(entries.len());
        for (key, counters) in entries {
            let ok = counters.requests_2xx.load(Ordering::Relaxed);
            let client_errors = counters.requests_4xx.load(Ordering::Relaxed);
            let server_errors = counters.requests_5xx.load(Ordering::Relaxed);
            let total = ok + client_errors + server_errors;
            total_requests += total;
            let sum_us = counters.duration_sum_us.load(Ordering::Relaxed);
            let count = counters.duration_count.load(Ordering::Relaxed);
            #[allow(clippy::cast_precision_loss)]
            let avg_latency_us = if count > 0 {
                sum_us as f64 / count as f64
            } else {
                0.0
            };
            ops.push(OperationMetricSnapshot {
                service: key.service,
                operation: key.operation.into_string(),
                total,
                ok,
                client_errors,
                server_errors,
                throttled: counters.throttled.load(Ordering::Relaxed),
                fault_injected: counters.fault_injected.load(Ordering::Relaxed),
                avg_latency_us,
                p50_us: counters.approx_quantile_us(0.50),
                p99_us: counters.approx_quantile_us(0.99),
            });
        }

        MetricsSnapshot {
            total_requests,
            active_requests: self.active_requests.load(Ordering::Relaxed),
            internal_overload_total: self.internal_overload_total.load(Ordering::Relaxed),
            s3_bytes_in_total: self.s3_bytes_in_total.load(Ordering::Relaxed),
            s3_bytes_out_total: self.s3_bytes_out_total.load(Ordering::Relaxed),
            operations: ops,
        }
    }

    /// Render Prometheus / OpenMetrics text exposition format (`0.0.4`).
    #[must_use]
    pub fn render_prometheus(&self, extra_gauges: &[(&str, &str, u64)]) -> String {
        let mut out = String::with_capacity(4096);
        let _ = writeln!(
            out,
            "# HELP rustack_active_requests In-flight requests currently executing in the gateway."
        );
        let _ = writeln!(out, "# TYPE rustack_active_requests gauge");
        let _ = writeln!(
            out,
            "rustack_active_requests {}",
            self.active_requests.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP rustack_internal_overload_total Requests rejected by Rustack internal \
             admission limits."
        );
        let _ = writeln!(out, "# TYPE rustack_internal_overload_total counter");
        let _ = writeln!(
            out,
            "rustack_internal_overload_total {}",
            self.internal_overload_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP rustack_s3_bytes_in_total Total S3 object payload bytes ingested."
        );
        let _ = writeln!(out, "# TYPE rustack_s3_bytes_in_total counter");
        let _ = writeln!(
            out,
            "rustack_s3_bytes_in_total {}",
            self.s3_bytes_in_total.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            out,
            "# HELP rustack_s3_bytes_out_total Total S3 object payload bytes served."
        );
        let _ = writeln!(out, "# TYPE rustack_s3_bytes_out_total counter");
        let _ = writeln!(
            out,
            "rustack_s3_bytes_out_total {}",
            self.s3_bytes_out_total.load(Ordering::Relaxed)
        );

        for (name, help, value) in extra_gauges {
            let _ = writeln!(out, "# HELP {name} {help}");
            let _ = writeln!(out, "# TYPE {name} gauge");
            let _ = writeln!(out, "{name} {value}");
        }

        let mut entries: Vec<(MetricKey, Arc<OperationCounters>)> = self
            .operations
            .iter()
            .map(|e| (e.key().clone(), Arc::clone(e.value())))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        if !entries.is_empty() {
            render_operation_counters(&mut out, &entries);
            render_operation_histograms(&mut out, &entries);
        }

        out
    }
}

fn render_operation_counters(out: &mut String, entries: &[(MetricKey, Arc<OperationCounters>)]) {
    let _ = writeln!(
        out,
        "# HELP rustack_requests_total Completed AWS requests by service, operation, and status \
         class."
    );
    let _ = writeln!(out, "# TYPE rustack_requests_total counter");
    for (key, c) in entries {
        let svc = escape_label(key.service);
        let op = escape_label(&key.operation);
        let ok = c.requests_2xx.load(Ordering::Relaxed);
        let e4 = c.requests_4xx.load(Ordering::Relaxed);
        let e5 = c.requests_5xx.load(Ordering::Relaxed);
        if ok > 0 {
            let _ = writeln!(
                out,
                "rustack_requests_total{{service=\"{svc}\",operation=\"{op}\",status_class=\"2xx\"\
                 }} {ok}"
            );
        }
        if e4 > 0 {
            let _ = writeln!(
                out,
                "rustack_requests_total{{service=\"{svc}\",operation=\"{op}\",status_class=\"4xx\"\
                 }} {e4}"
            );
        }
        if e5 > 0 {
            let _ = writeln!(
                out,
                "rustack_requests_total{{service=\"{svc}\",operation=\"{op}\",status_class=\"5xx\"\
                 }} {e5}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP rustack_simulated_throttles_total Requests throttled by simulated AWS physics \
         limits."
    );
    let _ = writeln!(out, "# TYPE rustack_simulated_throttles_total counter");
    for (key, c) in entries {
        let t = c.throttled.load(Ordering::Relaxed);
        if t > 0 {
            let svc = escape_label(key.service);
            let op = escape_label(&key.operation);
            let _ = writeln!(
                out,
                "rustack_simulated_throttles_total{{service=\"{svc}\",operation=\"{op}\"}} {t}"
            );
        }
    }

    let _ = writeln!(
        out,
        "# HELP rustack_fault_injections_total Requests affected by /_rustack/faults rules."
    );
    let _ = writeln!(out, "# TYPE rustack_fault_injections_total counter");
    for (key, c) in entries {
        let f = c.fault_injected.load(Ordering::Relaxed);
        if f > 0 {
            let svc = escape_label(key.service);
            let op = escape_label(&key.operation);
            let _ = writeln!(
                out,
                "rustack_fault_injections_total{{service=\"{svc}\",operation=\"{op}\"}} {f}"
            );
        }
    }
}

fn render_operation_histograms(out: &mut String, entries: &[(MetricKey, Arc<OperationCounters>)]) {
    let _ = writeln!(
        out,
        "# HELP rustack_request_duration_seconds End-to-end gateway latency histogram."
    );
    let _ = writeln!(out, "# TYPE rustack_request_duration_seconds histogram");
    for (key, c) in entries {
        let svc = escape_label(key.service);
        let op = escape_label(&key.operation);
        let mut cumulative = 0u64;
        for (idx, le) in BUCKET_LABELS_SECS.iter().enumerate() {
            cumulative += c.buckets[idx].load(Ordering::Relaxed);
            let _ = writeln!(
                out,
                "rustack_request_duration_seconds_bucket{{service=\"{svc}\",operation=\"{op}\",\
                 le=\"{le}\"}} {cumulative}"
            );
        }
        cumulative += c.buckets[14].load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "rustack_request_duration_seconds_bucket{{service=\"{svc}\",operation=\"{op}\",le=\"\
             +Inf\"}} {cumulative}"
        );
        #[allow(clippy::cast_precision_loss)]
        let sum_secs = c.duration_sum_us.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        let count = c.duration_count.load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "rustack_request_duration_seconds_sum{{service=\"{svc}\",operation=\"{op}\"}} \
             {sum_secs:.6}"
        );
        let _ = writeln!(
            out,
            "rustack_request_duration_seconds_count{{service=\"{svc}\",operation=\"{op}\"}} \
             {count}"
        );
    }
}

fn escape_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_record_and_render_prometheus_metrics() {
        let metrics = GatewayMetrics::new();
        metrics.inc_active();
        metrics.observe("dynamodb", "GetItem", 200, 180, false, false);
        metrics.observe("dynamodb", "GetItem", 400, 1_200, true, false);
        metrics.observe("s3", "PutObject", 503, 500, false, true);
        metrics.record_internal_overload();
        metrics.add_s3_bytes_in(4096);
        metrics.dec_active();

        let snap = metrics.snapshot();
        assert_eq!(snap.total_requests, 3);
        assert_eq!(snap.active_requests, 0);
        assert_eq!(snap.internal_overload_total, 1);
        assert_eq!(snap.s3_bytes_in_total, 4096);
        assert_eq!(snap.operations.len(), 2);

        let prom = metrics.render_prometheus(&[("rustack_dynamodb_items", "Total items", 42)]);
        assert!(prom.contains("rustack_internal_overload_total 1"));
        assert!(prom.contains("rustack_dynamodb_items 42"));
        assert!(prom.contains(
            r#"rustack_requests_total{service="dynamodb",operation="GetItem",status_class="2xx"} 1"#
        ));
        assert!(prom.contains(
            r#"rustack_simulated_throttles_total{service="dynamodb",operation="GetItem"} 1"#
        ));
        assert!(
            prom.contains(
                r#"rustack_fault_injections_total{service="s3",operation="PutObject"} 1"#
            )
        );
        assert!(prom.contains(
            r#"rustack_request_duration_seconds_count{service="dynamodb",operation="GetItem"} 2"#
        ));
    }
}
