//! Unified simulated clock (`SimClock`) supporting real-time, offset, and frozen
//! modes for deterministic time-travel testing (`/_rustack/clock`).
//!
//! When running at real time (`offset == 0` and unfrozen), [`SimClock::now_millis`]
//! performs two `Relaxed` atomic loads before reading the system clock.

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicI64, Ordering},
};

use chrono::{DateTime, TimeZone as _, Utc};
use serde::Serialize;

const NOT_FROZEN: i64 = i64::MIN;

static GLOBAL_CLOCK: OnceLock<Arc<SimClock>> = OnceLock::new();

/// Process-wide shared simulated clock used by all services unless overridden.
#[must_use]
pub fn global() -> &'static Arc<SimClock> {
    GLOBAL_CLOCK.get_or_init(|| Arc::new(SimClock::new()))
}

/// Snapshot of the simulated clock state returned by `GET /_rustack/clock`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClockSnapshot {
    /// Current effective Unix timestamp in milliseconds.
    pub now_ms: i64,
    /// Current effective Unix timestamp in whole seconds.
    pub now_secs: i64,
    /// ISO-8601 / RFC 3339 representation of `now_ms`.
    pub now_rfc3339: String,
    /// Active offset from wall-clock time in milliseconds (when unfrozen).
    pub offset_ms: i64,
    /// Whether the clock is currently frozen.
    pub frozen: bool,
}

/// Thread-safe simulated clock with zero-lock reads.
#[derive(Debug)]
pub struct SimClock {
    offset_ms: AtomicI64,
    frozen_epoch_ms: AtomicI64,
}

impl Default for SimClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SimClock {
    /// Create a new clock tracking real system UTC time.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            offset_ms: AtomicI64::new(0),
            frozen_epoch_ms: AtomicI64::new(NOT_FROZEN),
        }
    }

    /// Return the current effective Unix timestamp in milliseconds.
    #[must_use]
    #[inline]
    pub fn now_millis(&self) -> i64 {
        let frozen = self.frozen_epoch_ms.load(Ordering::Relaxed);
        if frozen != NOT_FROZEN {
            return frozen;
        }
        let offset = self.offset_ms.load(Ordering::Relaxed);
        let real = Utc::now().timestamp_millis();
        if offset == 0 {
            real
        } else {
            real.saturating_add(offset)
        }
    }

    /// Return the current effective Unix timestamp in seconds.
    #[must_use]
    #[inline]
    pub fn now_secs(&self) -> i64 {
        self.now_millis().div_euclid(1_000)
    }

    /// Return the current effective [`DateTime<Utc>`].
    #[must_use]
    pub fn now_utc(&self) -> DateTime<Utc> {
        Utc.timestamp_millis_opt(self.now_millis())
            .single()
            .unwrap_or_else(Utc::now)
    }

    /// Whether the clock is currently frozen.
    #[must_use]
    pub fn is_frozen(&self) -> bool {
        self.frozen_epoch_ms.load(Ordering::Acquire) != NOT_FROZEN
    }

    /// Advance the clock by `delta_ms` milliseconds (may be negative for rewind).
    /// Returns the new effective timestamp in milliseconds.
    pub fn advance_millis(&self, delta_ms: i64) -> i64 {
        let frozen = self.frozen_epoch_ms.load(Ordering::Acquire);
        if frozen == NOT_FROZEN {
            self.offset_ms.fetch_add(delta_ms, Ordering::AcqRel);
            self.now_millis()
        } else {
            let next = frozen.saturating_add(delta_ms);
            self.frozen_epoch_ms.store(next, Ordering::Release);
            next
        }
    }

    /// Freeze the clock at `epoch_ms` (or at the current effective time if `None`).
    pub fn freeze_at(&self, epoch_ms: Option<i64>) -> i64 {
        let target = epoch_ms.unwrap_or_else(|| self.now_millis());
        let clamped = if target == NOT_FROZEN {
            NOT_FROZEN + 1
        } else {
            target
        };
        self.frozen_epoch_ms.store(clamped, Ordering::Release);
        clamped
    }

    /// Unfreeze the clock, preserving the frozen instant as the new offset so
    /// time resumes smoothly from where it was frozen.
    pub fn resume(&self) -> i64 {
        let frozen = self.frozen_epoch_ms.swap(NOT_FROZEN, Ordering::AcqRel);
        if frozen != NOT_FROZEN {
            let real = Utc::now().timestamp_millis();
            self.offset_ms
                .store(frozen.saturating_sub(real), Ordering::Release);
        }
        self.now_millis()
    }

    /// Reset the clock back to real wall-clock UTC time (unfrozen, offset 0).
    pub fn reset(&self) -> i64 {
        self.offset_ms.store(0, Ordering::Release);
        self.frozen_epoch_ms.store(NOT_FROZEN, Ordering::Release);
        self.now_millis()
    }

    /// Return a serializable snapshot of the clock's state.
    #[must_use]
    pub fn snapshot(&self) -> ClockSnapshot {
        let now_ms = self.now_millis();
        let dt = Utc
            .timestamp_millis_opt(now_ms)
            .single()
            .unwrap_or_else(Utc::now);
        ClockSnapshot {
            now_ms,
            now_secs: now_ms.div_euclid(1_000),
            now_rfc3339: dt.to_rfc3339(),
            offset_ms: self.offset_ms.load(Ordering::Relaxed),
            frozen: self.is_frozen(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_advance_freeze_resume_and_reset_clock() {
        let clock = SimClock::new();
        let t0 = clock.now_millis();

        let t1 = clock.advance_millis(3_600_000);
        assert!(t1 >= t0 + 3_599_000);

        let frozen = clock.freeze_at(Some(1_700_000_000_000));
        assert_eq!(frozen, 1_700_000_000_000);
        assert!(clock.is_frozen());
        assert_eq!(clock.now_secs(), 1_700_000_000);

        let advanced_frozen = clock.advance_millis(86_400_000);
        assert_eq!(advanced_frozen, 1_700_086_400_000);
        assert_eq!(clock.now_millis(), 1_700_086_400_000);

        let _resumed = clock.resume();
        assert!(!clock.is_frozen());
        assert!(clock.now_millis() >= 1_700_086_400_000);

        let reset = clock.reset();
        assert!(!clock.is_frozen());
        assert!((reset - Utc::now().timestamp_millis()).abs() < 2_000);
    }
}
