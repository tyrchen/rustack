//! Core types, configuration, and state management for Rustack.
//!
//! This crate provides the foundational building blocks shared across all
//! Rustack service implementations, including canonical service identities,
//! validated domain value types, lifecycle trait contracts, multi-account/
//! multi-region state management, configuration, and telemetry.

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
pub mod lifecycle;
pub mod memory_governor;
pub mod metrics;
pub mod physics;
pub mod recorder;
pub mod rng;
pub mod service_id;
pub mod settings;
mod state;
pub mod telemetry;
pub mod tenant;
pub mod trace_ctx;
mod types;

pub use config::RustackConfig;
pub use error::{RustackError, RustackResult};
pub use lifecycle::{
    BackgroundWorker, LifecycleReport, QuiesceStage, ResettableService, ServiceHealth,
    ServiceLifecycleStatus,
};
pub use service_id::{LifecycleCapabilities, ServiceDescriptor, ServiceId, WireProtocol};
pub use state::AccountRegionStore;
pub use types::{AccountId, Arn, AwsRegion, NamespaceName, OperationName, SnapshotName};
