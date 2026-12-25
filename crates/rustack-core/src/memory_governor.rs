//! Unified process-wide memory budget governor (`GlobalMemoryGovernor`).
//!
//! Coordinates in-memory capacity across `DynamoDB` cold-partition spilling,
//! S3 staged payloads, and control-plane buffers so large-scale soak and
//! benchmark workloads degrade gracefully to disk spill instead of `OOMing`.

use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
};

use serde::Serialize;

/// Default unified memory budget (1 GiB).
const DEFAULT_MEMORY_BUDGET_BYTES: u64 = 1024 * 1024 * 1024;

/// Snapshot of current memory governor accounting.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryGovernorSnapshot {
    /// Currently accounted in-memory bytes.
    pub used_bytes: u64,
    /// Configured soft limit before cold spilling activates.
    pub limit_bytes: u64,
    /// Total number of spill events triggered.
    pub spill_events: u64,
    /// Whether `used_bytes >= limit_bytes`.
    pub under_pressure: bool,
}

/// Lock-free atomic memory budget tracker.
#[derive(Debug)]
pub struct GlobalMemoryGovernor {
    used: AtomicU64,
    limit: AtomicU64,
    spill_events: AtomicU64,
}

impl GlobalMemoryGovernor {
    /// Create a new governor with an explicit byte limit (`0` = unlimited).
    #[must_use]
    pub const fn new(limit_bytes: u64) -> Self {
        Self {
            used: AtomicU64::new(0),
            limit: AtomicU64::new(limit_bytes),
            spill_events: AtomicU64::new(0),
        }
    }

    /// Return the process-wide memory governor configured via
    /// `RUSTACK_MEMORY_BUDGET_BYTES`.
    #[must_use]
    pub fn global() -> &'static Self {
        static GOV: OnceLock<GlobalMemoryGovernor> = OnceLock::new();
        GOV.get_or_init(|| {
            let limit = crate::settings::var("RUSTACK_MEMORY_BUDGET_BYTES")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(DEFAULT_MEMORY_BUDGET_BYTES);
            Self::new(limit)
        })
    }

    /// Update the configured memory limit at runtime.
    pub fn set_limit_bytes(&self, limit_bytes: u64) {
        self.limit.store(limit_bytes, Ordering::Release);
    }

    /// Configured memory budget in bytes.
    #[must_use]
    pub fn limit_bytes(&self) -> u64 {
        self.limit.load(Ordering::Relaxed)
    }

    /// Currently accounted bytes.
    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// Account newly allocated bytes; returns `true` if within budget, or
    /// `false` if the budget is exceeded (signaling caller to spill cold data).
    #[must_use]
    pub fn try_account(&self, bytes: u64) -> bool {
        if bytes == 0 {
            return true;
        }
        let limit = self.limit.load(Ordering::Relaxed);
        let prev = self.used.fetch_add(bytes, Ordering::Relaxed);
        let next = prev.saturating_add(bytes);
        if limit > 0 && next > limit {
            self.spill_events.fetch_add(1, Ordering::Relaxed);
            false
        } else {
            true
        }
    }

    /// Release previously accounted bytes.
    pub fn release(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let _ = self
            .used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(bytes))
            });
    }

    /// Whether current usage meets or exceeds the configured limit.
    #[must_use]
    pub fn is_under_pressure(&self) -> bool {
        let limit = self.limit.load(Ordering::Relaxed);
        limit > 0 && self.used.load(Ordering::Relaxed) >= limit
    }

    /// Return a structured snapshot for diagnostics and Inspector UI.
    #[must_use]
    pub fn snapshot(&self) -> MemoryGovernorSnapshot {
        let used = self.used_bytes();
        let limit = self.limit_bytes();
        MemoryGovernorSnapshot {
            used_bytes: used,
            limit_bytes: limit,
            spill_events: self.spill_events.load(Ordering::Relaxed),
            under_pressure: limit > 0 && used >= limit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_signal_spill_pressure_and_recover_on_release() {
        let gov = GlobalMemoryGovernor::new(1024);
        assert!(gov.try_account(512));
        assert!(!gov.is_under_pressure());
        assert!(!gov.try_account(600));
        assert!(gov.is_under_pressure());
        assert_eq!(gov.snapshot().spill_events, 1);

        gov.release(600);
        assert!(!gov.is_under_pressure());
        assert_eq!(gov.used_bytes(), 512);
    }
}
