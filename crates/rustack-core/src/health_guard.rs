//! Benchmark Validity Guard (`rustack-core::health_guard`).
//!
//! Continuously monitors emulator self-health during high-concurrency load and
//! chaos runs so engineers never mistake simulator saturation (Tokio worker
//! starvation, FD exhaustion, disk spill pressure, or internal admission
//! overload) for a bottleneck in the system under test.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use serde::Serialize;

const PROBE_INTERVAL_MS: u64 = 250;
const STALL_WINDOW_SLOTS: usize = 16; // 16 * 250ms = 4s rolling window
const STALL_THRESHOLD_US: u64 = 50_000; // 50 ms Tokio wake-up overshoot
const FD_WARNING_THRESHOLD: u64 = 4_096;

/// Snapshot of emulator self-health and benchmark validity status.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthGuardSnapshot {
    /// Most recent Tokio timer wake-up overshoot in microseconds.
    pub scheduler_stall_us: u64,
    /// Peak Tokio timer overshoot observed within the rolling 4-second window.
    pub window_max_scheduler_stall_us: u64,
    /// Lifetime peak Tokio timer overshoot observed since startup or reset.
    pub max_scheduler_stall_us: u64,
    /// Current count of open file descriptors (best-effort, `0` if unavailable).
    pub open_fds: u64,
    /// Whether any storage layer has spilled cold data to disk under memory pressure.
    pub spill_active: bool,
    /// Count of internal Rustack admission overloads (distinct from simulated AWS throttles).
    pub internal_overload_total: u64,
    /// `true` if benchmark results may be distorted by emulator resource pressure.
    pub benchmark_distorted: bool,
    /// Human-readable reasons when `benchmark_distorted` is `true`.
    pub reasons: Vec<&'static str>,
}

/// Lock-free self-health monitor for the Rustack gateway process.
#[derive(Debug, Default)]
pub struct BenchmarkHealthGuard {
    scheduler_stall_us: AtomicU64,
    max_scheduler_stall_us: AtomicU64,
    recent_stalls: [AtomicU64; STALL_WINDOW_SLOTS],
    recent_cursor: AtomicUsize,
    open_fds: AtomicU64,
    spill_active: AtomicBool,
}

impl BenchmarkHealthGuard {
    /// Create a new health guard.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark whether storage disk spillover is currently active.
    pub fn set_spill_active(&self, active: bool) {
        self.spill_active.store(active, Ordering::Release);
    }

    /// Record a measured Tokio scheduler stall sample in microseconds.
    pub fn record_stall_us(&self, stall_us: u64) {
        self.scheduler_stall_us.store(stall_us, Ordering::Relaxed);
        self.max_scheduler_stall_us
            .fetch_max(stall_us, Ordering::Relaxed);
        let slot = self.recent_cursor.fetch_add(1, Ordering::Relaxed) % STALL_WINDOW_SLOTS;
        self.recent_stalls[slot].store(stall_us, Ordering::Relaxed);
    }

    /// Refresh open file-descriptor count asynchronously without blocking Tokio workers.
    pub async fn sample_open_fds(&self) {
        if let Some(count) = count_open_fds().await {
            self.open_fds.store(count, Ordering::Relaxed);
        }
    }

    /// Reset peak stall counters and rolling window (e.g. on `/_rustack/admin/reset`).
    pub fn reset(&self) {
        self.scheduler_stall_us.store(0, Ordering::Relaxed);
        self.max_scheduler_stall_us.store(0, Ordering::Relaxed);
        for slot in &self.recent_stalls {
            slot.store(0, Ordering::Relaxed);
        }
        self.recent_cursor.store(0, Ordering::Relaxed);
        self.spill_active.store(false, Ordering::Release);
    }

    /// Compute the current health & benchmark-validity snapshot.
    #[must_use]
    pub fn snapshot(&self, internal_overload_total: u64) -> HealthGuardSnapshot {
        let stall_us = self.scheduler_stall_us.load(Ordering::Relaxed);
        let max_stall_us = self.max_scheduler_stall_us.load(Ordering::Relaxed);
        let window_max_stall_us = self
            .recent_stalls
            .iter()
            .map(|slot| slot.load(Ordering::Relaxed))
            .max()
            .unwrap_or(0);
        let open_fds = self.open_fds.load(Ordering::Relaxed);
        let spill_active = self.spill_active.load(Ordering::Acquire)
            || crate::memory_governor::GlobalMemoryGovernor::global()
                .snapshot()
                .spill_events
                > 0;

        let mut reasons = Vec::new();
        if window_max_stall_us > STALL_THRESHOLD_US {
            reasons.push("tokio_scheduler_stall_exceeded_50ms");
        }
        if internal_overload_total > 0 {
            reasons.push("gateway_internal_overload_rejections");
        }
        if open_fds > FD_WARNING_THRESHOLD {
            reasons.push("high_open_file_descriptor_count");
        }
        if spill_active {
            reasons.push("storage_disk_spill_active");
        }

        HealthGuardSnapshot {
            scheduler_stall_us: stall_us,
            window_max_scheduler_stall_us: window_max_stall_us,
            max_scheduler_stall_us: max_stall_us,
            open_fds,
            spill_active,
            internal_overload_total,
            benchmark_distorted: !reasons.is_empty(),
            reasons,
        }
    }

    /// Spawn a lightweight background Tokio task that measures timer wake-up
    /// overshoot every 250 ms and samples open FDs every 2 s.
    #[must_use]
    pub fn spawn_monitor(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let guard = Arc::clone(self);
        Some(handle.spawn(async move {
            let interval = Duration::from_millis(PROBE_INTERVAL_MS);
            let mut ticks: u64 = 0;
            loop {
                let before = Instant::now();
                tokio::time::sleep(interval).await;
                let elapsed = before.elapsed();
                let overshoot = elapsed.saturating_sub(interval);
                let stall_us = u64::try_from(overshoot.as_micros()).unwrap_or(u64::MAX);
                guard.record_stall_us(stall_us);
                if ticks.is_multiple_of(8) {
                    guard.sample_open_fds().await;
                }
                ticks = ticks.wrapping_add(1);
            }
        }))
    }
}

async fn count_open_fds() -> Option<u64> {
    for dir in ["/dev/fd", "/proc/self/fd"] {
        if let Ok(mut entries) = tokio::fs::read_dir(dir).await {
            let mut count = 0u64;
            while let Ok(Some(_)) = entries.next_entry().await {
                count += 1;
            }
            return Some(count);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_flag_benchmark_distortion_on_stall_or_overload() {
        let guard = BenchmarkHealthGuard::new();
        let clean = guard.snapshot(0);
        assert!(!clean.benchmark_distorted);
        assert_eq!(clean.reasons, [] as [&str; 0]);

        guard.record_stall_us(75_000);
        let stalled = guard.snapshot(2);
        assert!(stalled.benchmark_distorted);
        assert_eq!(stalled.reasons.len(), 2);

        // After 16 clean ticks (4s rolling window), the transient startup stall ages out
        // while lifetime max_scheduler_stall_us stays preserved for diagnostics.
        for _ in 0..STALL_WINDOW_SLOTS {
            guard.record_stall_us(120);
        }
        let recovered = guard.snapshot(0);
        assert!(!recovered.benchmark_distorted);
        assert_eq!(recovered.window_max_scheduler_stall_us, 120);
        assert_eq!(recovered.max_scheduler_stall_us, 75_000);

        guard.reset();
        assert!(!guard.snapshot(0).benchmark_distorted);
        assert_eq!(guard.snapshot(0).max_scheduler_stall_us, 0);
    }
}
