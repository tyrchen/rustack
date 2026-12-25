//! Server-side chaos fault injection registry (`/_rustack/faults`).
//!
//! Designed for zero overhead on the hot path: when fault injection is disabled
//! or no rules are installed, [`FaultRegistry::evaluate`] executes a single
//! `AtomicUsize::load(Ordering::Relaxed)` and returns `None` without locking or
//! allocating.

use std::sync::{
    RwLock,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Action taken when a fault rule fires.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum FaultAction {
    /// Return a modeled AWS wire error immediately before invoking the service.
    #[serde(rename_all = "camelCase")]
    Error {
        /// AWS error code (e.g., `ProvisionedThroughputExceededException`,
        /// `TransactionCanceledException`, `SlowDown`, `InternalServerError`).
        code: String,
        /// Optional human-readable error message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// Optional HTTP status override (defaults based on service & code).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status_code: Option<u16>,
        /// Optional `DynamoDB` `CancellationReasons` code (e.g., `TransactionConflict`)
        /// when injecting `TransactionCanceledException`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancellation_reason: Option<String>,
    },
    /// Sleep `delay_ms` before forwarding the request (tests Hedged Read / timeouts).
    #[serde(rename_all = "camelCase")]
    Delay {
        /// Artificial latency in milliseconds.
        delay_ms: u64,
    },
    /// Truncate an HTTP response body after `after_bytes` while keeping the
    /// declared `Content-Length` (tests client checksum & retry handling).
    #[serde(rename_all = "camelCase")]
    TruncateBody {
        /// Maximum response bytes delivered before terminating the stream with an I/O error.
        after_bytes: usize,
    },
    /// `DynamoDB` batch partial-success injection: leave up to `unprocessed_count`
    /// items unprocessed in `BatchWriteItem` (`UnprocessedItems`) or
    /// `BatchGetItem` (`UnprocessedKeys`).
    #[serde(rename_all = "camelCase")]
    PartialBatch {
        /// Number of trailing batch items to return as unprocessed.
        unprocessed_count: usize,
    },
    /// Flip a byte in the response payload at `offset` (tests client checksum validation).
    #[serde(rename_all = "camelCase")]
    CorruptBody {
        /// Byte offset to flip (`0` = first byte).
        #[serde(default)]
        offset: usize,
    },
    /// Throttle HTTP response streaming to `bytes_per_sec` (tests read timeouts & slow consumers).
    #[serde(rename_all = "camelCase")]
    BandwidthThrottle {
        /// Target streaming rate in bytes per second.
        bytes_per_sec: u64,
    },
    /// Abruptly reset/abort the HTTP response stream before delivering any body
    /// bytes (simulates transport-level TCP RST / broken pipe).
    TcpReset,
    /// Hold the response stream silent (half-open blackhole) for `duration_ms`
    /// before failing with `TimedOut` (tests SDK read timeouts & pool recovery).
    #[serde(rename_all = "camelCase")]
    Blackhole {
        /// Milliseconds to stall before terminating the stream.
        duration_ms: u64,
    },
    /// Layer-4 transport fault: abruptly drop TCP connection immediately after accept
    /// before HTTP/TLS handshake completes.
    AcceptReset,
    /// Mid-request upload fault: reject request before invoking the backend service.
    RequestBodyReset,
    /// Async Event-Mesh chaos: deliver `copies` duplicate SQS messages (tests idempotency).
    #[serde(rename_all = "camelCase")]
    SqsDuplicate {
        /// Total copies to deliver (default `2`).
        copies: u8,
    },
    /// Async Event-Mesh chaos: silently drop an `EventBridge` target delivery.
    EventBridgeDrop,
    /// Async Lambda chaos: inject simulated cold-start initialization latency.
    #[serde(rename_all = "camelCase")]
    LambdaColdStart {
        /// Cold-start latency in milliseconds.
        delay_ms: u64,
    },
    /// Async Lambda chaos: reject invocation with `429 TooManyRequestsException`.
    LambdaThrottle429,
    /// Semantic `DynamoDB` chaos: serve a real historical/pre-update item (or phantom
    /// miss) from `now - lag_ms` on eventually consistent (`ConsistentRead=false`) reads.
    #[serde(rename_all = "camelCase")]
    StaleRead {
        /// Replication lag window in milliseconds.
        lag_ms: u64,
    },
    /// Semantic auth/clock chaos: return `RequestTimeTooSkewed` simulating client/server
    /// clock drift exceeding AWS's 5-minute `SigV4` tolerance window.
    #[serde(rename_all = "camelCase")]
    ClockSkew {
        /// Simulated clock skew in seconds (e.g. `360` or `-360`).
        drift_seconds: i64,
    },
    /// Async SQS chaos: deterministically reorder messages returned by `ReceiveMessage`
    /// on standard (non-FIFO) queues to verify out-of-order consumer resilience.
    SqsReorder,
}

/// Execution phase at which a fault rule fires.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FaultPhase {
    /// Intercept before dispatching to the AWS service provider (default).
    #[default]
    PreExecution,
    /// Allow the AWS service provider to commit/execute first, then inject the fault
    /// before returning the response (tests client idempotency under ambiguous outcomes).
    PostExecution,
}

/// Quantitative resilience assessment returned by `GET /_rustack/chaos/scorecard`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChaosScorecardSnapshot {
    /// Total AWS requests observed since server start or last reset.
    pub total_requests: u64,
    /// Requests where a chaos fault fired.
    pub fault_injected_requests: u64,
    /// Post-execution ambiguous-outcome faults (write committed, response failed).
    pub post_execution_faults: u64,
    /// Eventually consistent `DynamoDB` stale reads served.
    pub stale_reads_served: u64,
    /// Requests observed while at least one fault rule was active.
    pub requests_during_chaos: u64,
    /// Client/server errors (`4xx`/`5xx`) observed during active chaos.
    pub errors_during_chaos: u64,
    /// Observed client retry burst ratio (`requests_during_chaos / fault_injected_requests`).
    pub retry_amplification_ratio: f64,
    /// Overall resilience score in `0..=100`.
    pub resilience_score: u8,
    /// Letter grade (`"A"`, `"B"`, `"C"`, `"D"`, or `"F"`).
    pub grade: &'static str,
    /// Actionable resilience recommendations derived from observed traffic.
    pub recommendations: Vec<String>,
}

/// Request payload for `POST /_rustack/faults`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FaultRuleSpec {
    /// Target AWS service name (`"dynamodb"`, `"s3"`, or `"*"`).
    pub service: String,
    /// Optional AWS operation name (e.g., `"TransactWriteItems"`, `"BatchWriteItem"`,
    /// `"GetObject"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// Optional table name (`DynamoDB`) or bucket name (S3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    /// Optional S3 object key prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_prefix: Option<String>,
    /// Optional AWS region filter for regional gray-failure simulation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Optional availability-zone filter (`X-Rustack-Az`) for AZ gray-failure simulation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub az: Option<String>,
    /// Skip the first `after` matching requests before triggering (default `0`).
    #[serde(default)]
    pub after: u64,
    /// Maximum number of times this rule should trigger (`None` = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// Trigger probability in `0.0..=1.0` (default `1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probability: Option<f64>,
    /// Optional scenario timeline delay (ms after rule installation before active, using
    /// [`crate::clock::SimClock`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_after_ms: Option<u64>,
    /// Optional scenario timeline active duration in milliseconds (after `start_after_ms`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Execution phase at which the fault fires (`preExecution` default or `postExecution`).
    #[serde(default)]
    pub phase: FaultPhase,
    /// Fault effect to inject.
    pub action: FaultAction,
}

/// Snapshot view of an installed fault rule returned by `GET /_rustack/faults`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FaultRuleView {
    /// Unique rule ID.
    pub id: String,
    /// Rule specification.
    pub spec: FaultRuleSpec,
    /// Total number of requests that matched the rule selector.
    pub matched: u64,
    /// Total number of times the fault action actually fired.
    pub hits: u64,
}

/// Context describing an incoming request evaluated against installed rules.
#[derive(Debug, Clone, Copy)]
pub struct FaultContext<'a> {
    /// Normalized service name (e.g., `"dynamodb"`, `"s3"`).
    pub service: &'a str,
    /// Optional operation name (e.g., `"BatchWriteItem"`, `"GetObject"`).
    pub operation: Option<&'a str>,
    /// Optional table or bucket name.
    pub resource: Option<&'a str>,
    /// Optional S3 object key.
    pub key: Option<&'a str>,
    /// Optional AWS region (`SigV4` credential scope).
    pub region: Option<&'a str>,
    /// Optional simulated availability zone (`X-Rustack-Az` header).
    pub az: Option<&'a str>,
}

#[derive(Debug)]
struct InstalledRule {
    id: String,
    spec: FaultRuleSpec,
    installed_at_ms: i64,
    matched: AtomicU64,
    hits: AtomicU64,
}

impl InstalledRule {
    fn is_within_window(&self, now_ms: i64) -> bool {
        if let Some(start_after) = self.spec.start_after_ms {
            let start_ms = self
                .installed_at_ms
                .saturating_add(start_after.cast_signed());
            if now_ms < start_ms {
                return false;
            }
            if let Some(dur) = self.spec.duration_ms
                && now_ms >= start_ms.saturating_add(dur.cast_signed())
            {
                return false;
            }
        } else if let Some(dur) = self.spec.duration_ms
            && now_ms >= self.installed_at_ms.saturating_add(dur.cast_signed())
        {
            return false;
        }
        true
    }

    fn matches(&self, ctx: &FaultContext<'_>) -> bool {
        if self.spec.service != "*" && !self.spec.service.eq_ignore_ascii_case(ctx.service) {
            return false;
        }
        if let Some(ref op) = self.spec.operation {
            if !ctx
                .operation
                .is_some_and(|actual| actual.eq_ignore_ascii_case(op))
            {
                return false;
            }
        }
        if let Some(ref res) = self.spec.resource {
            if ctx.resource != Some(res.as_str()) {
                return false;
            }
        }
        if let Some(ref prefix) = self.spec.key_prefix {
            if !ctx.key.is_some_and(|k| k.starts_with(prefix.as_str())) {
                return false;
            }
        }
        if let Some(ref region) = self.spec.region {
            if !ctx
                .region
                .is_some_and(|actual| actual.eq_ignore_ascii_case(region))
            {
                return false;
            }
        }
        if let Some(ref az) = self.spec.az {
            if !ctx.az.is_some_and(|actual| actual.eq_ignore_ascii_case(az)) {
                return false;
            }
        }
        true
    }
}

/// Shared fault injection registry with a zero-cost fast path when idle.
#[derive(Debug)]
pub struct FaultRegistry {
    enabled: bool,
    active_count: AtomicUsize,
    post_exec_count: AtomicUsize,
    stale_read_count: AtomicUsize,
    rules: RwLock<Vec<InstalledRule>>,
    prng_state: AtomicU64,
    total_requests: AtomicU64,
    fault_injected_requests: AtomicU64,
    post_execution_faults: AtomicU64,
    stale_reads_served: AtomicU64,
    requests_during_chaos: AtomicU64,
    errors_during_chaos: AtomicU64,
}

impl Default for FaultRegistry {
    fn default() -> Self {
        Self::new(false)
    }
}

impl FaultRegistry {
    /// Create a new fault registry with an explicit deterministic PRNG seed.
    #[must_use]
    pub fn with_seed(enabled: bool, seed: u64) -> Self {
        Self {
            enabled,
            active_count: AtomicUsize::new(0),
            post_exec_count: AtomicUsize::new(0),
            stale_read_count: AtomicUsize::new(0),
            rules: RwLock::new(Vec::new()),
            prng_state: AtomicU64::new(seed | 1),
            total_requests: AtomicU64::new(0),
            fault_injected_requests: AtomicU64::new(0),
            post_execution_faults: AtomicU64::new(0),
            stale_reads_served: AtomicU64::new(0),
            requests_during_chaos: AtomicU64::new(0),
            errors_during_chaos: AtomicU64::new(0),
        }
    }

    /// Reset the deterministic PRNG seed at runtime.
    pub fn set_seed(&self, seed: u64) {
        self.prng_state.store(seed | 1, Ordering::Release);
    }

    /// Create a new fault registry. When `enabled` is `false`, management APIs
    /// should reject rule writes and `evaluate` always returns `None`.
    #[must_use]
    pub fn new(enabled: bool) -> Self {
        let seed_bytes = *Uuid::new_v4().as_bytes();
        let seed = u64::from_le_bytes([
            seed_bytes[0],
            seed_bytes[1],
            seed_bytes[2],
            seed_bytes[3],
            seed_bytes[4],
            seed_bytes[5],
            seed_bytes[6],
            seed_bytes[7],
        ]) | 1;
        Self::with_seed(enabled, seed)
    }

    /// Whether fault injection control plane is enabled on this server.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns `true` when at least one fault rule is installed.
    #[must_use]
    #[inline]
    pub fn has_active_rules(&self) -> bool {
        self.enabled && self.active_count.load(Ordering::Relaxed) > 0
    }

    /// Install a new fault rule and return its view.
    ///
    /// # Errors
    /// Returns an error if the rule specification is invalid (e.g. out-of-range
    /// probability or empty error code).
    pub fn add_rule(&self, spec: FaultRuleSpec) -> Result<FaultRuleView, String> {
        if let Some(p) = spec.probability {
            if !p.is_finite() || !(0.0..=1.0).contains(&p) {
                return Err("probability must be within 0.0..=1.0".to_owned());
            }
        }
        if let FaultAction::Error { ref code, .. } = spec.action {
            if code.trim().is_empty() {
                return Err("error action code must not be empty".to_owned());
            }
        }
        let id = Uuid::new_v4().simple().to_string();
        let view = FaultRuleView {
            id: id.clone(),
            spec: spec.clone(),
            matched: 0,
            hits: 0,
        };
        let installed_at_ms = crate::clock::global().now_millis();
        let mut rules = self
            .rules
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rules.push(InstalledRule {
            id,
            spec,
            installed_at_ms,
            matched: AtomicU64::new(0),
            hits: AtomicU64::new(0),
        });
        self.sync_rule_counters(&rules);
        Ok(view)
    }

    /// Install a batch of timeline scenario rules in one call.
    ///
    /// # Errors
    /// Returns an error if any rule specification is invalid.
    pub fn add_scenario(&self, specs: Vec<FaultRuleSpec>) -> Result<Vec<FaultRuleView>, String> {
        let mut views = Vec::with_capacity(specs.len());
        for spec in specs {
            views.push(self.add_rule(spec)?);
        }
        Ok(views)
    }

    /// List all currently installed rules with hit counters.
    #[must_use]
    pub fn list_rules(&self) -> Vec<FaultRuleView> {
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rules
            .iter()
            .map(|r| FaultRuleView {
                id: r.id.clone(),
                spec: r.spec.clone(),
                matched: r.matched.load(Ordering::Relaxed),
                hits: r.hits.load(Ordering::Relaxed),
            })
            .collect()
    }

    /// Remove a rule by ID. Returns `true` if a rule was removed.
    #[must_use]
    pub fn remove_rule(&self, id: &str) -> bool {
        let mut rules = self
            .rules
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = rules.len();
        rules.retain(|r| r.id != id);
        self.sync_rule_counters(&rules);
        rules.len() != before
    }

    /// Remove all installed rules and return how many were cleared.
    pub fn clear(&self) -> usize {
        let mut rules = self
            .rules
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = rules.len();
        rules.clear();
        self.sync_rule_counters(&rules);
        count
    }

    fn sync_rule_counters(&self, rules: &[InstalledRule]) {
        self.active_count.store(rules.len(), Ordering::Release);
        let post_exec = rules
            .iter()
            .filter(|r| r.spec.phase == FaultPhase::PostExecution)
            .count();
        self.post_exec_count.store(post_exec, Ordering::Release);
        let stale_reads = rules
            .iter()
            .filter(|r| matches!(r.spec.action, FaultAction::StaleRead { .. }))
            .count();
        self.stale_read_count.store(stale_reads, Ordering::Release);
    }

    /// Returns `true` when at least one `FaultPhase::PostExecution` rule is active.
    #[must_use]
    #[inline]
    pub fn has_post_execution_rules(&self) -> bool {
        self.enabled && self.post_exec_count.load(Ordering::Relaxed) > 0
    }

    /// Returns `true` when at least one `FaultAction::StaleRead` rule is active.
    #[must_use]
    #[inline]
    pub fn has_stale_read_rules(&self) -> bool {
        self.enabled && self.stale_read_count.load(Ordering::Relaxed) > 0
    }

    /// Observe one completed AWS request for the live Chaos Resilience Scorecard.
    pub fn record_request(&self, status: u16, fault_injected: bool) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        if fault_injected {
            self.fault_injected_requests.fetch_add(1, Ordering::Relaxed);
        }
        if self.has_active_rules() || fault_injected {
            self.requests_during_chaos.fetch_add(1, Ordering::Relaxed);
            if status >= 400 {
                self.errors_during_chaos.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Increment the counter of post-execution ambiguous-outcome faults injected.
    pub fn record_post_execution_fault(&self) {
        self.post_execution_faults.fetch_add(1, Ordering::Relaxed);
    }

    /// Increment the counter of stale `DynamoDB` reads served under chaos/physics.
    pub fn record_stale_read(&self) {
        self.stale_reads_served.fetch_add(1, Ordering::Relaxed);
    }

    /// Reset all Chaos Resilience Scorecard counters.
    pub fn reset_scorecard(&self) {
        self.total_requests.store(0, Ordering::Relaxed);
        self.fault_injected_requests.store(0, Ordering::Relaxed);
        self.post_execution_faults.store(0, Ordering::Relaxed);
        self.stale_reads_served.store(0, Ordering::Relaxed);
        self.requests_during_chaos.store(0, Ordering::Relaxed);
        self.errors_during_chaos.store(0, Ordering::Relaxed);
    }

    /// Build a live snapshot of the Chaos Resilience Scorecard (`GET /_rustack/chaos/scorecard`).
    #[must_use]
    pub fn scorecard(&self) -> ChaosScorecardSnapshot {
        let total = self.total_requests.load(Ordering::Relaxed);
        let faults = self.fault_injected_requests.load(Ordering::Relaxed);
        let post_exec = self.post_execution_faults.load(Ordering::Relaxed);
        let stale = self.stale_reads_served.load(Ordering::Relaxed);
        let during = self.requests_during_chaos.load(Ordering::Relaxed);
        let errors = self.errors_during_chaos.load(Ordering::Relaxed);

        #[allow(clippy::cast_precision_loss)]
        let retry_amplification_ratio = if faults > 0 {
            during as f64 / faults as f64
        } else {
            1.0
        };

        let mut penalty: u8 = 0;
        let mut recommendations = Vec::new();
        if faults > 0 && retry_amplification_ratio > 5.0 {
            penalty = penalty.saturating_add(35);
            recommendations.push(
                "Detected high retry amplification (>5x) during chaos; configure exponential \
                 backoff with jitter and adaptive retry budgets."
                    .to_owned(),
            );
        } else if faults > 0 && retry_amplification_ratio > 3.0 {
            penalty = penalty.saturating_add(15);
            recommendations.push(
                "Elevated retry amplification (>3x) observed; review max retry attempts and \
                 circuit breaker thresholds."
                    .to_owned(),
            );
        }
        if during > 0 && errors.saturating_mul(100) / during > 50 {
            penalty = penalty.saturating_add(25);
            recommendations.push(
                "Over 50% of requests failed during chaos; add graceful degradation, hedged \
                 reads, or fallback caches."
                    .to_owned(),
            );
        }
        if post_exec > 0 {
            recommendations.push(format!(
                "Verified {post_exec} post-execution ambiguous-outcome fault(s); ensure \
                 idempotency tokens/conditions guarded against duplicate side effects."
            ));
        }
        if stale > 0 {
            recommendations.push(format!(
                "Served {stale} eventually consistent stale read(s); use ConsistentRead=true for \
                 read-after-write critical paths."
            ));
        }
        let resilience_score = 100u8.saturating_sub(penalty);
        let grade = match resilience_score {
            90..=100 => "A",
            80..=89 => "B",
            70..=79 => "C",
            60..=69 => "D",
            _ => "F",
        };
        ChaosScorecardSnapshot {
            total_requests: total,
            fault_injected_requests: faults,
            post_execution_faults: post_exec,
            stale_reads_served: stale,
            requests_during_chaos: during,
            errors_during_chaos: errors,
            retry_amplification_ratio,
            resilience_score,
            grade,
            recommendations,
        }
    }

    /// Evaluate the request context against installed rules and return the first
    /// matching [`FaultAction`] that triggers, or `None`.
    #[must_use]
    pub fn evaluate(&self, ctx: &FaultContext<'_>) -> Option<FaultAction> {
        self.evaluate_filtered(ctx, |_| true)
    }

    /// Evaluate the request context for pre-execution gateway-level faults (`Error`, `Delay`,
    /// `TruncateBody`, `ClockSkew`, etc.), leaving `PostExecution`, `PartialBatch`,
    /// `AcceptReset`, `StaleRead`, and `SqsReorder` rules untouched.
    #[must_use]
    pub fn evaluate_gateway(&self, ctx: &FaultContext<'_>) -> Option<FaultAction> {
        self.evaluate_filtered(ctx, |rule| {
            rule.spec.phase == FaultPhase::PreExecution
                && !matches!(
                    rule.spec.action,
                    FaultAction::PartialBatch { .. }
                        | FaultAction::AcceptReset
                        | FaultAction::StaleRead { .. }
                        | FaultAction::SqsReorder
                )
        })
    }

    /// Evaluate `FaultPhase::PostExecution` rules after the AWS service provider
    /// has already executed/committed state (tests client idempotency under
    /// ambiguous write outcomes).
    #[must_use]
    pub fn evaluate_post_execution(&self, ctx: &FaultContext<'_>) -> Option<FaultAction> {
        if !self.has_post_execution_rules() {
            return None;
        }
        self.evaluate_filtered(ctx, |rule| rule.spec.phase == FaultPhase::PostExecution)
    }

    /// Evaluate `FaultAction::StaleRead` rules for a `DynamoDB` table and return
    /// the configured replication lag in milliseconds when triggered.
    #[must_use]
    pub fn evaluate_stale_read(&self, table_name: &str) -> Option<u64> {
        if !self.has_stale_read_rules() {
            return None;
        }
        let ctx = FaultContext {
            service: "dynamodb",
            operation: Some("GetItem"),
            resource: Some(table_name),
            key: None,
            region: None,
            az: None,
        };
        match self.evaluate_filtered(&ctx, |rule| {
            matches!(rule.spec.action, FaultAction::StaleRead { .. })
        }) {
            Some(FaultAction::StaleRead { lag_ms }) => Some(lag_ms),
            _ => None,
        }
    }

    /// Evaluate `FaultAction::SqsReorder` rules for a standard SQS queue.
    #[must_use]
    pub fn evaluate_sqs_reorder(&self, queue_name: &str) -> bool {
        if !self.has_active_rules() {
            return false;
        }
        let ctx = FaultContext {
            service: "sqs",
            operation: Some("ReceiveMessage"),
            resource: Some(queue_name),
            key: None,
            region: None,
            az: None,
        };
        matches!(
            self.evaluate_filtered(&ctx, |rule| {
                matches!(rule.spec.action, FaultAction::SqsReorder)
            }),
            Some(FaultAction::SqsReorder)
        )
    }

    /// Evaluate only L4 TCP `FaultAction::AcceptReset` rules at connection accept
    /// time, never touching or consuming `matched`/`hits` on HTTP fault rules
    /// (including wildcard `service: "*"` rules).
    #[must_use]
    pub fn evaluate_accept_reset(&self) -> bool {
        if !self.has_active_rules() {
            return false;
        }
        let ctx = FaultContext {
            service: "tcp",
            operation: Some("Accept"),
            resource: None,
            key: None,
            region: None,
            az: None,
        };
        matches!(
            self.evaluate_filtered(&ctx, |rule| {
                matches!(rule.spec.action, FaultAction::AcceptReset)
            }),
            Some(FaultAction::AcceptReset)
        )
    }

    /// Evaluate only resource-scoped rules (`rule.spec.resource.is_some()`)
    /// inside a service provider (e.g. `DynamoDB` table-scoped rules where the
    /// resource name lives in the JSON request body rather than the HTTP URL).
    #[must_use]
    pub fn evaluate_resource_scoped(&self, ctx: &FaultContext<'_>) -> Option<FaultAction> {
        self.evaluate_filtered(ctx, |rule| {
            rule.spec.phase == FaultPhase::PreExecution
                && rule.spec.resource.is_some()
                && !matches!(
                    rule.spec.action,
                    FaultAction::PartialBatch { .. }
                        | FaultAction::StaleRead { .. }
                        | FaultAction::SqsReorder
                        | FaultAction::AcceptReset
                )
        })
    }

    /// Evaluate only `FaultAction::PartialBatch` rules (used inside `DynamoDB`
    /// `BatchWriteItem` / `BatchGetItem`). Accepts all table names touched by
    /// the batch so each request is counted at most once.
    #[must_use]
    pub fn evaluate_partial_batch(&self, operation: &str, table_names: &[&str]) -> Option<usize> {
        if !self.has_active_rules() {
            return None;
        }
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for rule in rules.iter() {
            let FaultAction::PartialBatch { unprocessed_count } = rule.spec.action else {
                continue;
            };
            if rule.spec.service != "*" && !rule.spec.service.eq_ignore_ascii_case("dynamodb") {
                continue;
            }
            if let Some(ref op) = rule.spec.operation {
                if !operation.eq_ignore_ascii_case(op) {
                    continue;
                }
            }
            if let Some(ref res) = rule.spec.resource {
                if !table_names.contains(&res.as_str()) {
                    continue;
                }
            }
            if self.try_trigger_rule(rule) {
                return Some(unprocessed_count);
            }
        }
        None
    }

    fn evaluate_filtered(
        &self,
        ctx: &FaultContext<'_>,
        rule_filter: impl Fn(&InstalledRule) -> bool,
    ) -> Option<FaultAction> {
        if !self.has_active_rules() {
            return None;
        }
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now_ms = crate::clock::global().now_millis();
        for rule in rules.iter() {
            if !rule_filter(rule) || !rule.is_within_window(now_ms) || !rule.matches(ctx) {
                continue;
            }
            if self.try_trigger_rule(rule) {
                return Some(rule.spec.action.clone());
            }
        }
        None
    }

    fn try_trigger_rule(&self, rule: &InstalledRule) -> bool {
        if !rule.is_within_window(crate::clock::global().now_millis()) {
            return false;
        }
        let prev_matched = rule.matched.fetch_add(1, Ordering::AcqRel);
        if prev_matched < rule.spec.after {
            return false;
        }
        if let Some(p) = rule.spec.probability {
            if p < 1.0 && self.next_unit_f64() >= p {
                return false;
            }
        }
        if let Some(limit) = rule.spec.count {
            let mut current = rule.hits.load(Ordering::Acquire);
            while current < limit {
                match rule.hits.compare_exchange_weak(
                    current,
                    current + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => return true,
                    Err(actual) => current = actual,
                }
            }
            false
        } else {
            rule.hits.fetch_add(1, Ordering::AcqRel);
            true
        }
    }

    fn next_unit_f64(&self) -> f64 {
        // SplitMix64 step on atomic state.
        let mut z = self
            .prng_state
            .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
            .wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        #[allow(clippy::cast_precision_loss)]
        let unit = (z >> 11) as f64 / ((1u64 << 53) as f64);
        unit
    }
}

/// Fast, allocation-minimal scan extracting the `"TableName"` string value
/// from a `DynamoDB` JSON request payload without full JSON deserialization.
#[must_use]
pub fn extract_dynamodb_table_name(body: &[u8]) -> Option<String> {
    let needle = b"\"TableName\"";
    let pos = body.windows(needle.len()).position(|w| w == needle)?;
    let mut rest = body.get(pos.saturating_add(needle.len())..)?;
    while let Some((&b, tail)) = rest.split_first() {
        rest = tail;
        if b == b':' {
            break;
        }
    }
    while let Some((&b, tail)) = rest.split_first() {
        if !b.is_ascii_whitespace() {
            break;
        }
        rest = tail;
    }
    let rest = rest.strip_prefix(b"\"")?;
    let end = rest.iter().position(|&b| b == b'"')?;
    let name_bytes = rest.get(..end)?;
    std::str::from_utf8(name_bytes).ok().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_trigger_once_after_skipping_initial_matches() {
        let registry = FaultRegistry::new(true);
        let rule = registry
            .add_rule(FaultRuleSpec {
                service: "dynamodb".to_owned(),
                operation: Some("TransactWriteItems".to_owned()),
                resource: None,
                key_prefix: None,
                region: None,
                az: None,
                after: 1,
                count: Some(1),
                probability: None,
                start_after_ms: None,
                duration_ms: None,
                phase: FaultPhase::PreExecution,
                action: FaultAction::Error {
                    code: "TransactionCanceledException".to_owned(),
                    message: Some("injected conflict".to_owned()),
                    status_code: Some(400),
                    cancellation_reason: Some("TransactionConflict".to_owned()),
                },
            })
            .unwrap();

        let ctx = FaultContext {
            service: "dynamodb",
            operation: Some("TransactWriteItems"),
            resource: Some("orders"),
            key: None,
            region: None,
            az: None,
        };
        assert!(registry.evaluate(&ctx).is_none());
        assert!(matches!(
            registry.evaluate(&ctx),
            Some(FaultAction::Error { .. })
        ));
        assert!(registry.evaluate(&ctx).is_none());

        let views = registry.list_rules();
        assert_eq!(views[0].id, rule.id);
        assert_eq!(views[0].matched, 3);
        assert_eq!(views[0].hits, 1);
    }

    #[test]
    fn test_should_support_partial_batch_fault_injection() {
        let registry = FaultRegistry::new(true);
        registry
            .add_rule(FaultRuleSpec {
                service: "dynamodb".to_owned(),
                operation: Some("BatchWriteItem".to_owned()),
                resource: Some("items".to_owned()),
                key_prefix: None,
                region: None,
                az: None,
                after: 0,
                count: Some(1),
                probability: None,
                start_after_ms: None,
                duration_ms: None,
                phase: FaultPhase::PreExecution,
                action: FaultAction::PartialBatch {
                    unprocessed_count: 3,
                },
            })
            .unwrap();

        assert!(
            registry
                .evaluate_gateway(&FaultContext {
                    service: "dynamodb",
                    operation: Some("BatchWriteItem"),
                    resource: Some("items"),
                    key: None,
                    region: None,
                    az: None,
                })
                .is_none()
        );
        assert_eq!(
            registry.evaluate_partial_batch("BatchWriteItem", &["items"]),
            Some(3)
        );
        assert_eq!(
            registry.evaluate_partial_batch("BatchWriteItem", &["items"]),
            None
        );
    }
}
