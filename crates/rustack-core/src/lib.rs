//! Core types, configuration, and state management for Rustack.
//!
//! This crate provides the foundational building blocks shared across all
//! Rustack service implementations, including multi-account/multi-region
//! state management, configuration, and common AWS type definitions.

#![forbid(unsafe_code)]

pub mod clock;
mod config;
mod error;
pub mod faults;
pub mod finops;
pub mod health_guard;
pub mod http;
pub mod iam_eval;
pub mod json;
pub mod memory_governor;
pub mod metrics;
pub mod physics;
pub mod recorder;
pub mod rng;
pub mod settings;
mod state;
pub mod telemetry;
pub mod tenant;
pub mod trace_ctx;
mod types;

pub use config::RustackConfig;
pub use error::{RustackError, RustackResult};
pub use state::AccountRegionStore;
pub use types::{AccountId, AwsRegion};
