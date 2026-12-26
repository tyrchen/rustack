//! Server-side chaos fault injection registry (`/_rustack/faults`).
//!
//! Designed for zero overhead on the hot path: when fault injection is disabled
//! or no rules are installed, [`FaultRegistry::evaluate`] executes a single
//! `AtomicUsize::load(Ordering::Relaxed)` and returns `None` without locking or
//! allocating.

use std::{
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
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
    /// Cascading blast-radius chaos: simulate an upstream dependency outage (e.g.
    /// `"kms"` or `"cognito-idp"`) that automatically propagates into dependent
    /// AWS services (SSM `SecureString`, Secrets Manager, API Gateway JWT authorizers,
    /// STS `AssumeRoleWithWebIdentity`).
    #[serde(rename_all = "camelCase")]
    DependencyOutage {
        /// Upstream dependency wire name (e.g., `"kms"`, `"cognito-idp"`, `"*"`).
        dependency: String,
        /// Modeled AWS error code (e.g., `"KMSThrottlingException"`, `"KMSDisabledException"`).
        code: String,
        /// Optional human-readable message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// Async consumer poison-pill chaos: corrupt an async message payload (e.g.
    /// malformed JSON) to verify `ReportBatchItemFailures` and DLQ routing.
    #[serde(rename_all = "camelCase")]
    PoisonPill {
        /// Optional replacement payload (defaults to malformed JSON).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        corrupt_body: Option<String>,
    },
    /// Async SQS lease-expiry chaos: force immediate visibility release (`VisibilityTimeout=0`)
    /// so a second concurrent consumer receives the same in-flight message.
    SqsLeaseExpiryRace,
    /// Metastable overload / retry-storm chaos (AWS Builders' Library): once concurrent
    /// in-flight requests reach `concurrency_threshold`, the rule latches into a collapsed
    /// state injecting nonlinear queueing latency and `shed_probability` 503 load-shedding
    /// until concurrency drops to `recovery_threshold` or below.
    #[serde(rename_all = "camelCase")]
    MetastableOverload {
        /// In-flight concurrency threshold that triggers overload collapse.
        concurrency_threshold: u32,
        /// Lower hysteresis concurrency threshold required to recover from collapse.
        #[serde(default)]
        recovery_threshold: u32,
        /// Base queuing delay in milliseconds added per excess in-flight request while collapsed.
        #[serde(default)]
        base_delay_ms: u64,
        /// Probability (`0.0..=1.0`) of load-shedding with an error while collapsed.
        #[serde(default = "default_shed_probability")]
        shed_probability: f64,
        /// Optional AWS error code (defaults to `ServiceUnavailable`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        /// Optional HTTP status code (defaults to `503`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status_code: Option<u16>,
    },
    /// Keep-Alive connection-pool poisoning: silently reset the TCP connection when the
    /// same persistent HTTP connection handles its `after_requests`-th reused request.
    #[serde(rename_all = "camelCase")]
    StaleConnectionReset {
        /// 1-based request sequence number on the same TCP connection to reset (>= 1).
        after_requests: u64,
    },
    /// Regional failover chaos: reject all mutating (write) requests targeting `region`
    /// while continuing to serve read requests.
    #[serde(rename_all = "camelCase")]
    RegionReadOnly {
        /// Target AWS region (e.g., `"us-east-1"`, or `"*"`).
        region: String,
        /// Optional AWS error code (defaults to `ReadOnlyRegionException`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    /// Regional blackout chaos: reject both read and write requests targeting `region`.
    #[serde(rename_all = "camelCase")]
    RegionBlackout {
        /// Target AWS region (e.g., `"us-east-1"`, or `"*"`).
        region: String,
        /// Optional AWS error code (defaults to `RegionUnavailableException`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
    /// Deterministic concurrency race barrier: holds the first `parties` matching requests
    /// at the pre-execution boundary and releases them simultaneously on the same microsecond
    /// to reliably expose TOCTOU, lost-update, and oversell bugs.
    #[serde(rename_all = "camelCase")]
    BarrierRace {
        /// Number of concurrent requests required to trip the barrier (minimum `2`).
        parties: u32,
        /// Maximum milliseconds to wait before releasing early (defaults to `2000`).
        #[serde(default = "default_barrier_timeout_ms")]
        timeout_ms: u64,
    },
    /// Mid-flight credential expiry chaos: returns authentic AWS `ExpiredTokenException`
    /// (or `ExpiredToken` on S3) to verify SDK and application automatic credential refresh.
    #[serde(rename_all = "camelCase")]
    CredentialExpiry {
        /// Optional AWS error code override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        /// Optional human-readable error message.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

const fn default_shed_probability() -> f64 {
    0.5
}

const fn default_barrier_timeout_ms() -> u64 {
    2_000
}

/// Ticket returned by [`FaultRegistry::evaluate_barrier_race`] and awaited by the gateway
/// immediately prior to invoking the target AWS service provider.
#[derive(Debug, Clone)]
pub struct BarrierTicket {
    slot_key: String,
    parties: usize,
    timeout_ms: u64,
}

#[derive(Debug)]
struct RaceBarrierState {
    target: usize,
    arrived: AtomicUsize,
    released: AtomicBool,
    notify: Notify,
}

impl RaceBarrierState {
    fn new(target: usize) -> Self {
        Self {
            target,
            arrived: AtomicUsize::new(0),
            released: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }
}

/// Time-varying incident probability waveform evaluated deterministically
/// against [`crate::clock::SimClock`].
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum FaultWaveform {
    /// Constant probability across the rule's active window (default).
    #[default]
    Constant,
    /// Linearly ramp firing probability from `start_probability` to `end_probability`
    /// over `duration_ms` (tests circuit-breaker trip & backoff thresholds).
    #[serde(rename_all = "camelCase")]
    RampUp {
        /// Probability at `t = 0` (`0.0..=1.0`).
        start_probability: f64,
        /// Probability at `t >= duration_ms` (`0.0..=1.0`).
        end_probability: f64,
        /// Ramp duration in milliseconds.
        duration_ms: u64,
    },
    /// Periodic sawtooth wave climbing from `0.0` to `peak_probability` every `period_ms`.
    #[serde(rename_all = "camelCase")]
    Sawtooth {
        /// Cycle period in milliseconds.
        period_ms: u64,
        /// Peak probability at the end of each cycle (`0.0..=1.0`).
        peak_probability: f64,
    },
    /// Periodic brownout spike firing at `spike_probability` for `spike_duration_ms`
    /// every `period_ms`, and `0.0` outside the spike.
    #[serde(rename_all = "camelCase")]
    Spike {
        /// Firing probability during the spike (`0.0..=1.0`).
        spike_probability: f64,
        /// Active spike width in milliseconds.
        spike_duration_ms: u64,
        /// Total cycle period in milliseconds.
        period_ms: u64,
    },
}

impl FaultWaveform {
    /// Compute effective firing probability in `0.0..=1.0` at `elapsed_ms`.
    #[must_use]
    pub fn probability_at(self, elapsed_ms: i64, base_probability: f64) -> f64 {
        let elapsed = elapsed_ms.max(0).cast_unsigned();
        match self {
            Self::Constant => base_probability.clamp(0.0, 1.0),
            Self::RampUp {
                start_probability,
                end_probability,
                duration_ms,
            } => {
                let start = start_probability.clamp(0.0, 1.0);
                let end = end_probability.clamp(0.0, 1.0);
                if duration_ms == 0 || elapsed >= duration_ms {
                    return end;
                }
                #[allow(clippy::cast_precision_loss)]
                let frac = (elapsed as f64 / duration_ms as f64).clamp(0.0, 1.0);
                (start + (end - start) * frac).clamp(0.0, 1.0)
            }
            Self::Sawtooth {
                period_ms,
                peak_probability,
            } => {
                let peak = peak_probability.clamp(0.0, 1.0);
                if period_ms == 0 {
                    return peak;
                }
                let pos = elapsed % period_ms;
                #[allow(clippy::cast_precision_loss)]
                let frac = pos as f64 / period_ms as f64;
                (peak * frac).clamp(0.0, 1.0)
            }
            Self::Spike {
                spike_probability,
                spike_duration_ms,
                period_ms,
            } => {
                let peak = spike_probability.clamp(0.0, 1.0);
                if period_ms == 0 || (elapsed % period_ms) < spike_duration_ms {
                    peak
                } else {
                    0.0
                }
            }
        }
    }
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
    /// Deterministic `BarrierRace` full-party simultaneous collisions triggered.
    pub barrier_collisions: u64,
    /// `BarrierRace` waits released early due to `timeout_ms`.
    pub barrier_timeouts: u64,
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
    /// Optional time-varying probability waveform driven by [`crate::clock::SimClock`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waveform: Option<FaultWaveform>,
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
    collapsed: AtomicBool,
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

/// RAII guard tracking one active in-flight request for [`FaultAction::MetastableOverload`].
#[derive(Debug)]
pub struct InFlightGuard {
    counter: Arc<AtomicU64>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared fault injection registry with a zero-cost fast path when idle.
#[derive(Debug)]
pub struct FaultRegistry {
    enabled: bool,
    active_count: AtomicUsize,
    post_exec_count: AtomicUsize,
    stale_read_count: AtomicUsize,
    dependency_count: AtomicUsize,
    metastable_count: AtomicUsize,
    barrier_count: AtomicUsize,
    in_flight: Arc<AtomicU64>,
    barriers: DashMap<String, Arc<RaceBarrierState>>,
    rules: RwLock<Vec<InstalledRule>>,
    prng_state: AtomicU64,
    total_requests: AtomicU64,
    fault_injected_requests: AtomicU64,
    post_execution_faults: AtomicU64,
    stale_reads_served: AtomicU64,
    requests_during_chaos: AtomicU64,
    errors_during_chaos: AtomicU64,
    barrier_collisions: AtomicU64,
    barrier_timeouts: AtomicU64,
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
            dependency_count: AtomicUsize::new(0),
            metastable_count: AtomicUsize::new(0),
            barrier_count: AtomicUsize::new(0),
            in_flight: Arc::new(AtomicU64::new(0)),
            barriers: DashMap::new(),
            rules: RwLock::new(Vec::new()),
            prng_state: AtomicU64::new(seed | 1),
            total_requests: AtomicU64::new(0),
            fault_injected_requests: AtomicU64::new(0),
            post_execution_faults: AtomicU64::new(0),
            stale_reads_served: AtomicU64::new(0),
            requests_during_chaos: AtomicU64::new(0),
            errors_during_chaos: AtomicU64::new(0),
            barrier_collisions: AtomicU64::new(0),
            barrier_timeouts: AtomicU64::new(0),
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
            collapsed: AtomicBool::new(false),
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
        if rules.len() == before {
            false
        } else {
            self.release_barriers_for_prefix(id);
            true
        }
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
        self.release_all_barriers();
        count
    }

    fn release_barriers_for_prefix(&self, rule_id: &str) {
        let prefix = format!("{rule_id}:");
        let keys: Vec<String> = self
            .barriers
            .iter()
            .filter(|e| e.key().starts_with(&prefix))
            .map(|e| e.key().clone())
            .collect();
        for key in keys {
            if let Some((_, state)) = self.barriers.remove(&key) {
                state.released.store(true, Ordering::Release);
                state.notify.notify_waiters();
            }
        }
    }

    fn release_all_barriers(&self) {
        let keys: Vec<String> = self.barriers.iter().map(|e| e.key().clone()).collect();
        for key in keys {
            if let Some((_, state)) = self.barriers.remove(&key) {
                state.released.store(true, Ordering::Release);
                state.notify.notify_waiters();
            }
        }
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
        let deps = rules
            .iter()
            .filter(|r| matches!(r.spec.action, FaultAction::DependencyOutage { .. }))
            .count();
        self.dependency_count.store(deps, Ordering::Release);
        let metastable = rules
            .iter()
            .filter(|r| matches!(r.spec.action, FaultAction::MetastableOverload { .. }))
            .count();
        self.metastable_count.store(metastable, Ordering::Release);
        let barrier = rules
            .iter()
            .filter(|r| matches!(r.spec.action, FaultAction::BarrierRace { .. }))
            .count();
        self.barrier_count.store(barrier, Ordering::Release);
    }

    /// Returns `true` when at least one `FaultAction::BarrierRace` rule is active.
    #[must_use]
    #[inline]
    pub fn has_barrier_rules(&self) -> bool {
        self.enabled && self.barrier_count.load(Ordering::Relaxed) > 0
    }

    /// Evaluate whether `ctx` should enter a deterministic `BarrierRace` synchronization slot.
    #[must_use]
    pub fn evaluate_barrier_race(&self, ctx: &FaultContext<'_>) -> Option<BarrierTicket> {
        if !self.has_barrier_rules() {
            return None;
        }
        let now_ms = crate::clock::global().now_millis();
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for rule in rules.iter() {
            let FaultAction::BarrierRace {
                parties,
                timeout_ms,
            } = rule.spec.action
            else {
                continue;
            };
            if rule.spec.phase != FaultPhase::PreExecution
                || !rule.is_within_window(now_ms)
                || !rule.matches(ctx)
            {
                continue;
            }
            if self.try_trigger_rule(rule) {
                let slot_key = format!(
                    "{}:{}:{}:{}",
                    rule.id,
                    ctx.service,
                    ctx.operation.unwrap_or("*"),
                    ctx.resource.unwrap_or("*"),
                );
                return Some(BarrierTicket {
                    slot_key,
                    parties: usize::try_from(parties).unwrap_or(2).max(2),
                    timeout_ms: timeout_ms.clamp(10, 30_000),
                });
            }
        }
        None
    }

    /// Wait until all `parties` arrive at the barrier (returning `true` on simultaneous release)
    /// or `timeout_ms` elapses (returning `false` so callers never deadlock).
    pub async fn await_barrier(&self, ticket: BarrierTicket) -> bool {
        let state = {
            let mut entry = self
                .barriers
                .entry(ticket.slot_key.clone())
                .or_insert_with(|| Arc::new(RaceBarrierState::new(ticket.parties)));
            if entry.released.load(Ordering::Acquire) {
                *entry = Arc::new(RaceBarrierState::new(ticket.parties));
            }
            Arc::clone(&entry)
        };

        let notified = state.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let arrived = state.arrived.fetch_add(1, Ordering::AcqRel) + 1;
        if arrived >= state.target {
            state.released.store(true, Ordering::Release);
            self.barriers
                .remove_if(&ticket.slot_key, |_, v| Arc::ptr_eq(v, &state));
            state.notify.notify_waiters();
            self.barrier_collisions.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        if state.released.load(Ordering::Acquire) {
            return true;
        }

        if tokio::time::timeout(Duration::from_millis(ticket.timeout_ms), notified)
            .await
            .is_ok()
        {
            true
        } else {
            state.released.store(true, Ordering::Release);
            self.barriers
                .remove_if(&ticket.slot_key, |_, v| Arc::ptr_eq(v, &state));
            state.notify.notify_waiters();
            self.barrier_timeouts.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    /// Side-effect-free check indicating whether an active `RegionBlackout` rule currently
    /// blacks out `region` (used by Route 53 failover health checks).
    #[must_use]
    pub fn is_region_blackout(&self, region: &str) -> bool {
        if !self.has_active_rules() {
            return false;
        }
        let now_ms = crate::clock::global().now_millis();
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        rules.iter().any(|rule| {
            rule.is_within_window(now_ms)
                && matches!(
                    &rule.spec.action,
                    FaultAction::RegionBlackout { region: r, .. }
                        if r == "*" || r.eq_ignore_ascii_case(region)
                )
        })
    }

    /// Returns `true` when at least one `FaultAction::MetastableOverload` rule is active.
    #[must_use]
    #[inline]
    pub fn has_metastable_rules(&self) -> bool {
        self.enabled && self.metastable_count.load(Ordering::Relaxed) > 0
    }

    /// Enter an in-flight request scope when metastable overload rules are active.
    /// Zero-cost (`None`) when no metastable rules are installed.
    #[must_use]
    #[inline]
    pub fn enter_in_flight(&self) -> Option<InFlightGuard> {
        if !self.has_metastable_rules() {
            return None;
        }
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        Some(InFlightGuard {
            counter: Arc::clone(&self.in_flight),
        })
    }

    /// Current tracked in-flight request count (populated when metastable rules are active).
    #[must_use]
    pub fn current_in_flight(&self) -> u64 {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Returns `true` when at least one `FaultAction::DependencyOutage` rule is active.
    #[must_use]
    #[inline]
    pub fn has_dependency_rules(&self) -> bool {
        self.enabled && self.dependency_count.load(Ordering::Relaxed) > 0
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
        self.barrier_collisions.store(0, Ordering::Relaxed);
        self.barrier_timeouts.store(0, Ordering::Relaxed);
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
        let barrier_collisions = self.barrier_collisions.load(Ordering::Relaxed);
        let barrier_timeouts = self.barrier_timeouts.load(Ordering::Relaxed);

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
            barrier_collisions,
            barrier_timeouts,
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
                        | FaultAction::DependencyOutage { .. }
                        | FaultAction::PoisonPill { .. }
                        | FaultAction::SqsLeaseExpiryRace
                        | FaultAction::MetastableOverload { .. }
                        | FaultAction::StaleConnectionReset { .. }
                        | FaultAction::RegionReadOnly { .. }
                        | FaultAction::RegionBlackout { .. }
                        | FaultAction::BarrierRace { .. }
                )
        })
    }

    /// Evaluate regional failover rules (`RegionBlackout` and `RegionReadOnly`).
    #[must_use]
    pub fn evaluate_region_fault(
        &self,
        ctx: &FaultContext<'_>,
        is_write: bool,
    ) -> Option<FaultAction> {
        if !self.has_active_rules() {
            return None;
        }
        let req_region = ctx.region.unwrap_or("us-east-1");
        let now_ms = crate::clock::global().now_millis();
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for rule in rules.iter() {
            if rule.spec.phase != FaultPhase::PreExecution || !rule.is_within_window(now_ms) {
                continue;
            }
            if rule.spec.service != "*" && !rule.spec.service.eq_ignore_ascii_case(ctx.service) {
                continue;
            }
            match &rule.spec.action {
                FaultAction::RegionBlackout { region, code }
                    if (region == "*" || region.eq_ignore_ascii_case(req_region))
                        && self.try_trigger_rule(rule) =>
                {
                    return Some(FaultAction::Error {
                        code: code
                            .clone()
                            .unwrap_or_else(|| "RegionUnavailableException".to_owned()),
                        message: Some(format!(
                            "Simulated region blackout in '{req_region}' (all read/write traffic \
                             rejected)"
                        )),
                        status_code: Some(503),
                        cancellation_reason: None,
                    });
                }
                FaultAction::RegionReadOnly { region, code }
                    if is_write
                        && (region == "*" || region.eq_ignore_ascii_case(req_region))
                        && self.try_trigger_rule(rule) =>
                {
                    return Some(FaultAction::Error {
                        code: code
                            .clone()
                            .unwrap_or_else(|| "ReadOnlyRegionException".to_owned()),
                        message: Some(format!(
                            "Simulated read-only failover degradation in '{req_region}' (writes \
                             rejected, reads allowed)"
                        )),
                        status_code: Some(503),
                        cancellation_reason: None,
                    });
                }
                _ => {}
            }
        }
        None
    }

    /// Evaluate Keep-Alive connection-pool poisoning (`StaleConnectionReset`) on a
    /// persistent TCP connection's 1-based request sequence number `conn_req_seq`.
    #[must_use]
    pub fn evaluate_stale_connection_reset(
        &self,
        ctx: &FaultContext<'_>,
        conn_req_seq: u64,
    ) -> bool {
        if !self.has_active_rules() {
            return false;
        }
        let now_ms = crate::clock::global().now_millis();
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for rule in rules.iter() {
            let FaultAction::StaleConnectionReset { after_requests } = rule.spec.action else {
                continue;
            };
            if conn_req_seq < after_requests.max(1)
                || !rule.matches(ctx)
                || !rule.is_within_window(now_ms)
            {
                continue;
            }
            if self.try_trigger_rule(rule) {
                return true;
            }
        }
        false
    }

    /// Evaluate `FaultAction::MetastableOverload` hysteresis collapse state machine.
    #[must_use]
    pub fn evaluate_metastable(&self, ctx: &FaultContext<'_>) -> Option<FaultAction> {
        if !self.has_metastable_rules() {
            return None;
        }
        let in_flight = self.in_flight.load(Ordering::Acquire);
        let now_ms = crate::clock::global().now_millis();
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for rule in rules.iter() {
            let FaultAction::MetastableOverload {
                concurrency_threshold,
                recovery_threshold,
                base_delay_ms,
                shed_probability,
                ref code,
                status_code,
            } = rule.spec.action
            else {
                continue;
            };
            if !rule.matches(ctx) || !rule.is_within_window(now_ms) {
                continue;
            }
            let trigger_at = u64::from(concurrency_threshold.max(1));
            let recover_at = u64::from(recovery_threshold).min(trigger_at.saturating_sub(1));
            let was_collapsed = rule.collapsed.load(Ordering::Acquire);
            let is_collapsed = if in_flight >= trigger_at {
                rule.collapsed.store(true, Ordering::Release);
                true
            } else if was_collapsed && in_flight <= recover_at {
                rule.collapsed.store(false, Ordering::Release);
                false
            } else {
                was_collapsed
            };
            if !is_collapsed {
                continue;
            }
            rule.matched.fetch_add(1, Ordering::Relaxed);
            rule.hits.fetch_add(1, Ordering::Relaxed);
            let shed_p = shed_probability.clamp(0.0, 1.0);
            if shed_p >= 1.0 || (shed_p > 0.0 && self.next_unit_f64() < shed_p) {
                return Some(FaultAction::Error {
                    code: code
                        .clone()
                        .unwrap_or_else(|| "ServiceUnavailable".to_owned()),
                    message: Some(format!(
                        "Simulated metastable overload collapse (in_flight={in_flight}, \
                         threshold={trigger_at}, recovery<={recover_at})"
                    )),
                    status_code: Some(status_code.unwrap_or(503)),
                    cancellation_reason: None,
                });
            }
            if base_delay_ms > 0 {
                let excess = in_flight.saturating_sub(recover_at).max(1);
                return Some(FaultAction::Delay {
                    delay_ms: base_delay_ms.saturating_mul(excess),
                });
            }
        }
        None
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

    /// Evaluate `FaultAction::DependencyOutage` rules for an upstream AWS dependency
    /// (e.g. `"kms"` or `"cognito-idp"`), returning `(code, message)` when triggered.
    #[must_use]
    pub fn evaluate_dependency(&self, dependency: &str) -> Option<(String, String)> {
        if !self.has_dependency_rules() {
            return None;
        }
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now_ms = crate::clock::global().now_millis();
        for rule in rules.iter() {
            let FaultAction::DependencyOutage {
                dependency: ref target_dep,
                ref code,
                ref message,
            } = rule.spec.action
            else {
                continue;
            };
            if target_dep != "*" && !target_dep.eq_ignore_ascii_case(dependency) {
                continue;
            }
            if !rule.is_within_window(now_ms) {
                continue;
            }
            if self.try_trigger_rule(rule) {
                let msg = message
                    .clone()
                    .unwrap_or_else(|| format!("Cascading dependency outage in '{dependency}'"));
                return Some((code.clone(), msg));
            }
        }
        None
    }

    /// Evaluate `FaultAction::PoisonPill` rules for an async consumer queue/stream,
    /// returning the corrupted replacement payload when triggered.
    #[must_use]
    pub fn evaluate_poison_pill(&self, service: &str, resource: Option<&str>) -> Option<String> {
        if !self.has_active_rules() {
            return None;
        }
        let ctx = FaultContext {
            service,
            operation: Some("ReceiveMessage"),
            resource,
            key: None,
            region: None,
            az: None,
        };
        match self.evaluate_filtered(&ctx, |rule| {
            matches!(rule.spec.action, FaultAction::PoisonPill { .. })
        }) {
            Some(FaultAction::PoisonPill { corrupt_body }) => {
                Some(corrupt_body.unwrap_or_else(|| "{\"poisonPill\":".to_owned()))
            }
            _ => None,
        }
    }

    /// Evaluate `FaultAction::SqsLeaseExpiryRace` rules for an SQS queue.
    #[must_use]
    pub fn evaluate_sqs_lease_expiry_race(&self, queue_name: &str) -> bool {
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
                matches!(rule.spec.action, FaultAction::SqsLeaseExpiryRace)
            }),
            Some(FaultAction::SqsLeaseExpiryRace)
        )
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
                        | FaultAction::DependencyOutage { .. }
                        | FaultAction::PoisonPill { .. }
                        | FaultAction::SqsLeaseExpiryRace
                        | FaultAction::MetastableOverload { .. }
                        | FaultAction::StaleConnectionReset { .. }
                        | FaultAction::RegionReadOnly { .. }
                        | FaultAction::RegionBlackout { .. }
                        | FaultAction::BarrierRace { .. }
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
        let now_ms = crate::clock::global().now_millis();
        if !rule.is_within_window(now_ms) {
            return false;
        }
        let prev_matched = rule.matched.fetch_add(1, Ordering::AcqRel);
        if prev_matched < rule.spec.after {
            return false;
        }
        let base_prob = rule.spec.probability.unwrap_or(1.0);
        let eff_prob = rule.spec.waveform.map_or(base_prob, |wf| {
            let start_ms = rule
                .installed_at_ms
                .saturating_add(rule.spec.start_after_ms.unwrap_or(0).cast_signed());
            wf.probability_at(now_ms.saturating_sub(start_ms), base_prob)
        });
        if eff_prob <= 0.0 || (eff_prob < 1.0 && self.next_unit_f64() >= eff_prob) {
            return false;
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
                waveform: None,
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
                waveform: None,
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

    #[test]
    fn test_should_compute_waveform_probabilities_deterministically() {
        let ramp = FaultWaveform::RampUp {
            start_probability: 0.0,
            end_probability: 1.0,
            duration_ms: 10_000,
        };
        assert!((ramp.probability_at(0, 1.0) - 0.0).abs() < 1e-9);
        assert!((ramp.probability_at(5_000, 1.0) - 0.5).abs() < 1e-9);
        assert!((ramp.probability_at(10_000, 1.0) - 1.0).abs() < 1e-9);

        let spike = FaultWaveform::Spike {
            spike_probability: 0.9,
            spike_duration_ms: 2_000,
            period_ms: 10_000,
        };
        assert!((spike.probability_at(500, 1.0) - 0.9).abs() < 1e-9);
        assert!((spike.probability_at(5_000, 1.0) - 0.0).abs() < 1e-9);
        assert!((spike.probability_at(10_500, 1.0) - 0.9).abs() < 1e-9);
    }

    #[test]
    fn test_should_evaluate_dependency_outage_poison_pill_and_lease_race() {
        let registry = FaultRegistry::new(true);
        registry
            .add_rule(FaultRuleSpec {
                service: "*".to_owned(),
                operation: None,
                resource: None,
                key_prefix: None,
                region: None,
                az: None,
                after: 0,
                count: None,
                probability: None,
                start_after_ms: None,
                duration_ms: None,
                phase: FaultPhase::PreExecution,
                waveform: None,
                action: FaultAction::DependencyOutage {
                    dependency: "kms".to_owned(),
                    code: "KMSThrottlingException".to_owned(),
                    message: Some("KMS down".to_owned()),
                },
            })
            .unwrap();
        assert_eq!(
            registry.evaluate_dependency("kms"),
            Some(("KMSThrottlingException".to_owned(), "KMS down".to_owned()))
        );
        assert!(registry.evaluate_dependency("cognito-idp").is_none());
    }

    #[tokio::test]
    async fn test_should_synchronize_barrier_race_and_timeout_safely() {
        let registry = Arc::new(FaultRegistry::new(true));
        registry
            .add_rule(FaultRuleSpec {
                service: "dynamodb".to_owned(),
                operation: Some("PutItem".to_owned()),
                resource: Some("inventory".to_owned()),
                key_prefix: None,
                region: None,
                az: None,
                after: 0,
                count: None,
                probability: None,
                start_after_ms: None,
                duration_ms: None,
                phase: FaultPhase::PreExecution,
                waveform: None,
                action: FaultAction::BarrierRace {
                    parties: 3,
                    timeout_ms: 500,
                },
            })
            .unwrap();

        let ctx = FaultContext {
            service: "dynamodb",
            operation: Some("PutItem"),
            resource: Some("inventory"),
            key: None,
            region: None,
            az: None,
        };
        let mut handles = Vec::new();
        for _ in 0..3 {
            let reg = Arc::clone(&registry);
            let ticket = reg.evaluate_barrier_race(&ctx).expect("barrier ticket");
            handles.push(tokio::spawn(async move { reg.await_barrier(ticket).await }));
        }
        for h in handles {
            assert!(
                h.await.unwrap(),
                "all 3 parties should collide simultaneously"
            );
        }
        assert_eq!(registry.scorecard().barrier_collisions, 1);
        assert_eq!(registry.scorecard().barrier_timeouts, 0);

        // Single caller must time out cleanly rather than deadlocking.
        let single_ticket = registry.evaluate_barrier_race(&ctx).expect("single ticket");
        let short_ticket = BarrierTicket {
            timeout_ms: 30,
            ..single_ticket
        };
        assert!(!registry.await_barrier(short_ticket).await);
        assert_eq!(registry.scorecard().barrier_timeouts, 1);
    }
}
