//! AWS Physics Engine (`/_rustack/physics`).
//!
//! Models realistic AWS service constraints that pure-memory emulators normally
//! hide: per-partition `DynamoDB` WCU/RCU token buckets, per-prefix S3 PUT/GET
//! throttling, Log-Normal network tail latency, and `DynamoDB` eventual
//! consistency replication lag.
//!
//! In the default [`PhysicsProfile::Instant`] mode, [`PhysicsEngine::evaluate`]
//! executes a single `Relaxed` atomic load and returns immediately with zero
//! allocations or locks.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

/// Preset simulation fidelity profiles.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhysicsProfile {
    /// Zero artificial delay, infinite capacity, strong consistency (default).
    #[default]
    Instant,
    /// Realistic single-region AWS baseline (1000 WCU / 3000 RCU per partition,
    /// 3500 PUT / 5500 GET per S3 prefix, 25 ms GSI replication lag, realistic p50/p99 latency).
    AwsRealistic,
    /// Tightened quotas & elevated tail latency for stress/resilience testing.
    AwsStressed,
}

impl PhysicsProfile {
    /// Parse from CLI / environment string.
    #[must_use]
    pub fn from_env_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "aws_realistic" | "aws-realistic" | "realistic" => Self::AwsRealistic,
            "aws_stressed" | "aws-stressed" | "stressed" => Self::AwsStressed,
            _ => Self::Instant,
        }
    }
}

/// Configurable AWS physical constraints and latency curves.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhysicsConfig {
    /// Active profile preset.
    pub profile: PhysicsProfile,
    /// Per-partition `DynamoDB` WCU/s limit (`0.0` = unlimited).
    pub ddb_partition_wcu_per_sec: f64,
    /// Per-partition `DynamoDB` RCU/s limit (`0.0` = unlimited).
    pub ddb_partition_rcu_per_sec: f64,
    /// `DynamoDB` burst bucket duration in seconds (AWS default is `300.0`s; `1.0` for strict 1s
    /// bucket).
    #[serde(default = "default_burst_seconds")]
    pub ddb_burst_seconds: f64,
    /// Simulated `DynamoDB` eventual consistency / GSI lag in milliseconds.
    pub ddb_eventual_consistency_ms: u64,
    /// Per-prefix S3 write (PUT/POST/DELETE) requests/s limit (`0.0` = unlimited).
    pub s3_prefix_write_per_sec: f64,
    /// Per-prefix S3 read (GET/HEAD) requests/s limit (`0.0` = unlimited).
    pub s3_prefix_read_per_sec: f64,
    /// `DynamoDB` base network latency in microseconds.
    pub ddb_base_latency_us: u64,
    /// `DynamoDB` additional jitter scale in microseconds.
    pub ddb_jitter_us: u64,
    /// S3 base network latency in microseconds.
    pub s3_base_latency_us: u64,
    /// S3 additional jitter scale in microseconds.
    pub s3_jitter_us: u64,
}

const fn default_burst_seconds() -> f64 {
    1.0
}

impl PhysicsConfig {
    /// Build a configuration from a preset [`PhysicsProfile`].
    #[must_use]
    pub const fn for_profile(profile: PhysicsProfile) -> Self {
        match profile {
            PhysicsProfile::Instant => Self {
                profile,
                ddb_partition_wcu_per_sec: 0.0,
                ddb_partition_rcu_per_sec: 0.0,
                ddb_burst_seconds: 1.0,
                ddb_eventual_consistency_ms: 0,
                s3_prefix_write_per_sec: 0.0,
                s3_prefix_read_per_sec: 0.0,
                ddb_base_latency_us: 0,
                ddb_jitter_us: 0,
                s3_base_latency_us: 0,
                s3_jitter_us: 0,
            },
            PhysicsProfile::AwsRealistic => Self {
                profile,
                ddb_partition_wcu_per_sec: 1_000.0,
                ddb_partition_rcu_per_sec: 3_000.0,
                ddb_burst_seconds: 300.0,
                ddb_eventual_consistency_ms: 25,
                s3_prefix_write_per_sec: 3_500.0,
                s3_prefix_read_per_sec: 5_500.0,
                ddb_base_latency_us: 2_000,
                ddb_jitter_us: 4_000,
                s3_base_latency_us: 8_000,
                s3_jitter_us: 15_000,
            },
            PhysicsProfile::AwsStressed => Self {
                profile,
                ddb_partition_wcu_per_sec: 200.0,
                ddb_partition_rcu_per_sec: 600.0,
                ddb_burst_seconds: 10.0,
                ddb_eventual_consistency_ms: 150,
                s3_prefix_write_per_sec: 500.0,
                s3_prefix_read_per_sec: 1_000.0,
                ddb_base_latency_us: 8_000,
                ddb_jitter_us: 20_000,
                s3_base_latency_us: 25_000,
                s3_jitter_us: 50_000,
            },
        }
    }

    fn is_active(&self) -> bool {
        self.profile != PhysicsProfile::Instant
            || self.ddb_partition_wcu_per_sec > 0.0
            || self.ddb_partition_rcu_per_sec > 0.0
            || self.ddb_eventual_consistency_ms > 0
            || self.s3_prefix_write_per_sec > 0.0
            || self.s3_prefix_read_per_sec > 0.0
            || self.ddb_base_latency_us > 0
            || self.s3_base_latency_us > 0
    }
}

impl Default for PhysicsConfig {
    fn default() -> Self {
        Self::for_profile(PhysicsProfile::Instant)
    }
}

/// Decision returned by [`PhysicsEngine::evaluate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhysicsDecision {
    /// Proceed with optional simulated network latency in microseconds.
    Allow {
        /// Artificial latency to sleep before completing the request.
        delay_us: u64,
    },
    /// Reject with an AWS-modeled throttling error.
    Throttle {
        /// AWS error code (`ProvisionedThroughputExceededException` or `SlowDown`).
        code: &'static str,
        /// HTTP status code (`400` for `DynamoDB`, `503` for S3).
        status: u16,
        /// Human-readable error message.
        message: String,
    },
}

#[derive(Debug)]
struct TokenBucket {
    tokens: f64,
    capacity: f64,
    rate_per_sec: f64,
    last_refill_ms: i64,
    requests: u64,
    throttled: u64,
}

impl TokenBucket {
    fn new(rate_per_sec: f64, burst_seconds: f64, now_ms: i64) -> Self {
        let cap = (rate_per_sec * burst_seconds.max(1.0)).max(rate_per_sec);
        Self {
            tokens: cap,
            capacity: cap,
            rate_per_sec,
            last_refill_ms: now_ms,
            requests: 0,
            throttled: 0,
        }
    }

    fn try_consume(&mut self, cost: f64, now_ms: i64) -> bool {
        self.requests += 1;
        let elapsed_ms = now_ms.saturating_sub(self.last_refill_ms).max(0);
        if elapsed_ms > 0 {
            #[allow(clippy::cast_precision_loss)]
            let added = (elapsed_ms as f64 / 1000.0) * self.rate_per_sec;
            self.tokens = (self.tokens + added).min(self.capacity);
            self.last_refill_ms = now_ms;
        }
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            self.throttled += 1;
            false
        }
    }
}

/// One hot partition / prefix tracked by the physics engine.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HotPartitionEntry {
    /// Partition / prefix key (`ddb:w:{table}:{pk}`, `s3:r:{bucket}/{prefix}`, ...).
    pub bucket_key: String,
    /// Total requests evaluated against this partition bucket.
    pub requests: u64,
    /// Requests rejected with throttling on this partition bucket.
    pub throttled: u64,
    /// Remaining burst tokens at snapshot time.
    pub remaining_tokens: f64,
}

/// Process-wide eventual-consistency lag cache (milliseconds) so data-plane
/// storage layers can check lag in one `Relaxed` atomic load with zero coupling.
static GLOBAL_EVENTUAL_CONSISTENCY_MS: AtomicU64 = AtomicU64::new(0);

/// Read the active process-wide `DynamoDB` eventual consistency lag in milliseconds.
#[must_use]
#[inline]
pub fn global_eventual_consistency_ms() -> u64 {
    GLOBAL_EVENTUAL_CONSISTENCY_MS.load(Ordering::Relaxed)
}

/// Update the process-wide `DynamoDB` eventual consistency lag in milliseconds.
pub fn set_global_eventual_consistency_ms(lag_ms: u64) {
    GLOBAL_EVENTUAL_CONSISTENCY_MS.store(lag_ms, Ordering::Release);
}

const MAX_BUCKET_KEYS: usize = 16_384;

/// Runtime AWS Physics Engine.
#[derive(Debug)]
pub struct PhysicsEngine {
    active: AtomicBool,
    config: RwLock<PhysicsConfig>,
    buckets: DashMap<String, Mutex<TokenBucket>>,
    prng_state: AtomicU64,
    throttled_total: AtomicU64,
    stale_reads_total: AtomicU64,
}

impl Default for PhysicsEngine {
    fn default() -> Self {
        Self::new(PhysicsConfig::default(), 0x51A7_C0DE_1234_5678)
    }
}

impl PhysicsEngine {
    /// Create a new physics engine with an explicit config and deterministic PRNG seed.
    #[must_use]
    pub fn new(config: PhysicsConfig, seed: u64) -> Self {
        let is_active = config.is_active();
        let lag = if is_active {
            config.ddb_eventual_consistency_ms
        } else {
            0
        };
        set_global_eventual_consistency_ms(lag);
        Self {
            active: AtomicBool::new(is_active),
            config: RwLock::new(config),
            buckets: DashMap::new(),
            prng_state: AtomicU64::new(seed | 1),
            throttled_total: AtomicU64::new(0),
            stale_reads_total: AtomicU64::new(0),
        }
    }

    /// Zero-cost check whether any physics rule is enabled.
    #[must_use]
    #[inline]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Return the current physics configuration.
    #[must_use]
    pub fn config(&self) -> PhysicsConfig {
        self.config.read().clone()
    }

    /// Update the physics configuration at runtime and clear stale token buckets.
    pub fn set_config(&self, config: PhysicsConfig) {
        let is_active = config.is_active();
        let lag = if is_active {
            config.ddb_eventual_consistency_ms
        } else {
            0
        };
        *self.config.write() = config;
        self.buckets.clear();
        self.active.store(is_active, Ordering::Release);
        set_global_eventual_consistency_ms(lag);
    }

    /// Reset internal token buckets, throttle counters, and stale-read counters.
    pub fn reset(&self) {
        self.buckets.clear();
        self.throttled_total.store(0, Ordering::Relaxed);
        self.stale_reads_total.store(0, Ordering::Relaxed);
    }

    /// Total throttled requests recorded by the physics engine.
    #[must_use]
    pub fn throttled_total(&self) -> u64 {
        self.throttled_total.load(Ordering::Relaxed)
    }

    /// Record an eventually-consistent stale read served by a data-plane store.
    pub fn record_stale_read(&self) {
        self.stale_reads_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Total eventually-consistent stale reads served during this run.
    #[must_use]
    pub fn stale_reads_total(&self) -> u64 {
        self.stale_reads_total.load(Ordering::Relaxed)
    }

    /// Return the top `limit` hottest partition/prefix buckets sorted by
    /// throttles descending, then request count descending.
    #[must_use]
    pub fn top_hot_partitions(&self, limit: usize) -> Vec<HotPartitionEntry> {
        let mut entries: Vec<HotPartitionEntry> = self
            .buckets
            .iter()
            .map(|e| {
                let guard = e.value().lock();
                HotPartitionEntry {
                    bucket_key: e.key().clone(),
                    requests: guard.requests,
                    throttled: guard.throttled,
                    remaining_tokens: guard.tokens,
                }
            })
            .collect();
        entries.sort_by(|a, b| {
            b.throttled
                .cmp(&a.throttled)
                .then_with(|| b.requests.cmp(&a.requests))
                .then_with(|| a.bucket_key.cmp(&b.bucket_key))
        });
        entries.truncate(limit);
        entries
    }

    /// Configured `DynamoDB` eventual consistency replication lag in milliseconds.
    #[must_use]
    pub fn ddb_eventual_consistency_ms(&self) -> u64 {
        if !self.is_active() {
            return 0;
        }
        self.config.read().ddb_eventual_consistency_ms
    }

    /// Sample simulated network latency (microseconds) for a service without
    /// charging a token bucket (used when the data-plane service already
    /// enforced per-partition token buckets).
    #[must_use]
    pub fn sample_service_latency(&self, service: &str) -> u64 {
        if !self.is_active() {
            return 0;
        }
        let cfg = self.config.read();
        match service {
            "dynamodb" => self.sample_latency(cfg.ddb_base_latency_us, cfg.ddb_jitter_us),
            "s3" => self.sample_latency(cfg.s3_base_latency_us, cfg.s3_jitter_us),
            _ => 0,
        }
    }

    /// Evaluate throttling and simulated latency for a request.
    #[must_use]
    pub fn evaluate(
        &self,
        service: &str,
        operation: &str,
        bucket_key: &str,
        is_write: bool,
        cost: f64,
        now_ms: i64,
    ) -> PhysicsDecision {
        if !self.is_active() {
            return PhysicsDecision::Allow { delay_us: 0 };
        }
        let cfg = self.config.read().clone();
        match service {
            "dynamodb" => {
                let limit = if is_write {
                    cfg.ddb_partition_wcu_per_sec
                } else {
                    cfg.ddb_partition_rcu_per_sec
                };
                if limit > 0.0
                    && !self.consume_token(
                        "ddb",
                        is_write,
                        bucket_key,
                        limit,
                        cfg.ddb_burst_seconds,
                        cost,
                        now_ms,
                    )
                {
                    self.throttled_total.fetch_add(1, Ordering::Relaxed);
                    return PhysicsDecision::Throttle {
                        code: "ProvisionedThroughputExceededException",
                        status: 400,
                        message: format!(
                            "The level of configured provisioned throughput for partition \
                             '{bucket_key}' on {operation} was exceeded (limit {limit:.0}/s)"
                        ),
                    };
                }
                let delay_us = self.sample_latency(cfg.ddb_base_latency_us, cfg.ddb_jitter_us);
                PhysicsDecision::Allow { delay_us }
            }
            "s3" => {
                let limit = if is_write {
                    cfg.s3_prefix_write_per_sec
                } else {
                    cfg.s3_prefix_read_per_sec
                };
                if limit > 0.0
                    && !self.consume_token("s3", is_write, bucket_key, limit, 1.0, cost, now_ms)
                {
                    self.throttled_total.fetch_add(1, Ordering::Relaxed);
                    return PhysicsDecision::Throttle {
                        code: "SlowDown",
                        status: 503,
                        message: format!(
                            "Please reduce your request rate for S3 prefix '{bucket_key}' \
                             ({operation} exceeded {limit:.0} req/s)"
                        ),
                    };
                }
                let delay_us = self.sample_latency(cfg.s3_base_latency_us, cfg.s3_jitter_us);
                PhysicsDecision::Allow { delay_us }
            }
            _ => PhysicsDecision::Allow { delay_us: 0 },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn consume_token(
        &self,
        svc: &str,
        is_write: bool,
        bucket_key: &str,
        rate_per_sec: f64,
        burst_seconds: f64,
        cost: f64,
        now_ms: i64,
    ) -> bool {
        if self.buckets.len() >= MAX_BUCKET_KEYS {
            self.buckets.clear();
        }
        let dir = if is_write { "w" } else { "r" };
        let full_key = format!("{svc}:{dir}:{bucket_key}");
        let entry = self
            .buckets
            .entry(full_key)
            .or_insert_with(|| Mutex::new(TokenBucket::new(rate_per_sec, burst_seconds, now_ms)));
        let mut bucket = entry.lock();
        if (bucket.rate_per_sec - rate_per_sec).abs() > f64::EPSILON {
            *bucket = TokenBucket::new(rate_per_sec, burst_seconds, now_ms);
        }
        bucket.try_consume(cost.max(0.5), now_ms)
    }

    fn sample_latency(&self, base_us: u64, jitter_us: u64) -> u64 {
        if base_us == 0 && jitter_us == 0 {
            return 0;
        }
        if jitter_us == 0 {
            return base_us;
        }
        // Heavy-tailed quadratic skew (approximates p50 low, p99 tail) without
        // needing libm transcendentals.
        let u = self.next_unit_f64();
        let skewed = u * u * u;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let jitter = (skewed * (jitter_us as f64)) as u64;
        base_us.saturating_add(jitter)
    }

    fn next_unit_f64(&self) -> f64 {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_throttle_hot_partition_and_refill_over_virtual_time() {
        let mut cfg = PhysicsConfig::for_profile(PhysicsProfile::AwsRealistic);
        cfg.ddb_partition_wcu_per_sec = 10.0;
        cfg.ddb_burst_seconds = 1.0;
        cfg.ddb_base_latency_us = 100;
        cfg.ddb_jitter_us = 50;
        let engine = PhysicsEngine::new(cfg, 42);

        let now = 1_700_000_000_000i64;
        for _ in 0..10 {
            assert!(matches!(
                engine.evaluate("dynamodb", "PutItem", "orders#hot", true, 1.0, now),
                PhysicsDecision::Allow { .. }
            ));
        }
        // 11th write in same millisecond exhausts partition token bucket -> throttle!
        assert!(matches!(
            engine.evaluate("dynamodb", "PutItem", "orders#hot", true, 1.0, now),
            PhysicsDecision::Throttle {
                code: "ProvisionedThroughputExceededException",
                status: 400,
                ..
            }
        ));
        // Cold partition remains unaffected while hot partition is throttled.
        assert!(matches!(
            engine.evaluate("dynamodb", "PutItem", "orders#cold", true, 1.0, now),
            PhysicsDecision::Allow { .. }
        ));
        // Advance virtual clock by 500ms -> refills 5 WCU.
        assert!(matches!(
            engine.evaluate("dynamodb", "PutItem", "orders#hot", true, 1.0, now + 500),
            PhysicsDecision::Allow { .. }
        ));
        assert_eq!(engine.throttled_total(), 1);
        let top = engine.top_hot_partitions(5);
        assert_eq!(top[0].bucket_key, "ddb:w:orders#hot");
        assert_eq!(top[0].throttled, 1);
    }

    #[test]
    fn test_should_allow_aws_burst_bucket_capacity_before_throttling() {
        let mut cfg = PhysicsConfig::for_profile(PhysicsProfile::AwsRealistic);
        cfg.ddb_partition_wcu_per_sec = 10.0;
        cfg.ddb_burst_seconds = 3.0; // 30 WCU burst capacity
        let engine = PhysicsEngine::new(cfg, 99);
        let now = 1_700_000_000_000i64;
        for _ in 0..30 {
            assert!(matches!(
                engine.evaluate("dynamodb", "PutItem", "tbl:burst_pk", true, 1.0, now),
                PhysicsDecision::Allow { .. }
            ));
        }
        assert!(matches!(
            engine.evaluate("dynamodb", "PutItem", "tbl:burst_pk", true, 1.0, now),
            PhysicsDecision::Throttle { .. }
        ));
    }

    #[test]
    fn test_should_throttle_s3_prefix_with_slowdown_503() {
        let mut cfg = PhysicsConfig::for_profile(PhysicsProfile::AwsStressed);
        cfg.s3_prefix_write_per_sec = 2.0;
        let engine = PhysicsEngine::new(cfg, 7);
        let now = 1_700_000_000_000i64;
        assert!(matches!(
            engine.evaluate("s3", "PutObject", "bucket/prefix/", true, 1.0, now),
            PhysicsDecision::Allow { .. }
        ));
        assert!(matches!(
            engine.evaluate("s3", "PutObject", "bucket/prefix/", true, 1.0, now),
            PhysicsDecision::Allow { .. }
        ));
        assert!(matches!(
            engine.evaluate("s3", "PutObject", "bucket/prefix/", true, 1.0, now),
            PhysicsDecision::Throttle {
                code: "SlowDown",
                status: 503,
                ..
            }
        ));
    }
}
