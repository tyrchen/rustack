//! Process-wide deterministic simulation PRNG (`SimRng`).
//!
//! Backed by a lock-free `SplitMix64` counter so chaos probabilities, physics
//! latency jitter, and deterministic simulation IDs can be reproduced bit-for-bit
//! from a single integer seed (`--chaos-seed` / `RUSTACK_SIM_SEED` / repro bundles).

use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
};

const DEFAULT_SEED: u64 = 0x51A7_C0DE_2026_0001;
const GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

/// Deterministic lock-free `SplitMix64` generator.
#[derive(Debug)]
pub struct SimRng {
    seed: AtomicU64,
    state: AtomicU64,
}

impl SimRng {
    /// Create a new generator initialized with `seed`.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            seed: AtomicU64::new(seed),
            state: AtomicU64::new(seed),
        }
    }

    /// Return the configured initial seed.
    #[must_use]
    pub fn seed(&self) -> u64 {
        self.seed.load(Ordering::Acquire)
    }

    /// Reset the generator to a new deterministic seed.
    pub fn reseed(&self, seed: u64) {
        self.seed.store(seed, Ordering::Release);
        self.state.store(seed, Ordering::Release);
    }

    /// Generate the next deterministic `u64`.
    #[must_use]
    pub fn next_u64(&self) -> u64 {
        let mut z = self
            .state
            .fetch_add(GAMMA, Ordering::Relaxed)
            .wrapping_add(GAMMA);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Generate a deterministic float in `[0.0, 1.0)`.
    #[must_use]
    pub fn next_unit_f64(&self) -> f64 {
        #[allow(clippy::cast_precision_loss)]
        let unit = (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64);
        unit
    }

    /// Generate a deterministic RFC-4122 v4-formatted UUID string.
    #[must_use]
    pub fn next_uuid_v4(&self) -> String {
        let hi = self.next_u64();
        let lo = self.next_u64();
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&hi.to_be_bytes());
        bytes[8..].copy_from_slice(&lo.to_be_bytes());
        bytes[6] = (bytes[6] & 0x0F) | 0x40;
        bytes[8] = (bytes[8] & 0x3F) | 0x80;
        format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:\
             02x}{:02x}{:02x}",
            bytes[0],
            bytes[1],
            bytes[2],
            bytes[3],
            bytes[4],
            bytes[5],
            bytes[6],
            bytes[7],
            bytes[8],
            bytes[9],
            bytes[10],
            bytes[11],
            bytes[12],
            bytes[13],
            bytes[14],
            bytes[15],
        )
    }
}

/// Process-wide deterministic simulation RNG.
#[must_use]
pub fn global() -> &'static SimRng {
    static RNG: OnceLock<SimRng> = OnceLock::new();
    RNG.get_or_init(|| {
        let seed = crate::settings::var("RUSTACK_SIM_SEED")
            .ok()
            .or_else(|| crate::settings::var("RUSTACK_CHAOS_SEED").ok())
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(DEFAULT_SEED);
        SimRng::new(seed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_produce_identical_sequence_after_reseed() {
        let rng = SimRng::new(12345);
        let a1 = rng.next_u64();
        let a2 = rng.next_uuid_v4();
        rng.reseed(12345);
        assert_eq!(a1, rng.next_u64());
        assert_eq!(a2, rng.next_uuid_v4());
    }
}
