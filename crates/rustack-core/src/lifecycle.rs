//! First-class service lifecycle traits and full-lifecycle closure reporting.
//!
//! Every service hosted inside Rustack registers against these trait boundaries
//! so that readiness, state reset, background worker teardown, and full
//! 9-dimension lifecycle closure are enforced uniformly by the type system and
//! observable via `GET /_rustack/lifecycle`.

use std::{collections::BTreeSet, future::Future, pin::Pin};

use serde::Serialize;

use crate::service_id::{LifecycleCapabilities, ServiceId, WireProtocol};

/// Quiescence phase ordering during graceful shutdown and cold snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum QuiesceStage {
    /// Upstream event/timer producers (must stop before downstream consumers).
    Producer,
    /// Downstream executors/queues (stay available until producers & workflows drain).
    Consumer,
    /// Stateless routers with no background work.
    Stateless,
}

/// Object-safe trait for services participating in `POST /_rustack/admin/reset`.
pub trait ResettableService: Send + Sync {
    /// Canonical service identifier.
    fn service_id(&self) -> ServiceId;

    /// Clear all mutable in-memory state for this service.
    fn reset_state(&self);
}

/// Object-safe trait for services reporting live worker readiness.
pub trait ServiceHealth: Send + Sync {
    /// Canonical service identifier.
    fn service_id(&self) -> ServiceId;

    /// Returns `true` when the service's supervision and runtime are healthy.
    fn is_ready(&self) -> bool {
        true
    }
}

/// Object-safe trait for background tasks (TTL reaper, `EventBridge` scheduler,
/// ESM supervisor) that must be stopped and joined before snapshot or exit.
pub trait BackgroundWorker: Send + Sync {
    /// Human-readable worker name for diagnostics and shutdown logs.
    fn name(&self) -> &'static str;

    /// Signal the worker to stop and await clean completion.
    fn stop(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// Observed lifecycle status of a single service in the running runtime.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceLifecycleStatus {
    /// Canonical service identifier.
    pub service: ServiceId,
    /// Wire protocol family.
    pub protocol: WireProtocol,
    /// Whether this service owns mutable state.
    pub stateful: bool,
    /// Declared 9-dimension lifecycle capabilities.
    pub capabilities: LifecycleCapabilities,
    /// Whether a reset hook is actually wired for this service at runtime.
    pub reset_wired: bool,
    /// Whether this service currently reports healthy.
    pub ready: bool,
}

/// Runtime-wide full-lifecycle closure report exposed at `GET /_rustack/lifecycle`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleReport {
    /// Total enabled services in this runtime.
    pub enabled_count: usize,
    /// Count of enabled services with `reset_wired == true`.
    pub reset_wired_count: usize,
    /// Names of active background workers registered for clean teardown.
    pub background_workers: Vec<&'static str>,
    /// Per-service lifecycle matrix in canonical [`ServiceId`] order.
    pub services: Vec<ServiceLifecycleStatus>,
    /// Any lifecycle closure gap (e.g. a service declared `resettable: true`
    /// without a runtime reset hook wired). Empty means 100% closed.
    pub closure_gaps: Vec<String>,
    /// Whether `--strict-aws` production alignment mode is currently active.
    pub strict_aws: bool,
    /// `true` iff `closure_gaps` is empty and all enabled services are ready.
    pub closed: bool,
}

impl LifecycleReport {
    /// Build a [`LifecycleReport`] by comparing enabled services against
    /// actually wired reset hooks, readiness states, and background workers.
    #[must_use]
    pub fn build(
        enabled: &[ServiceId],
        reset_wired: &BTreeSet<ServiceId>,
        unhealthy: &BTreeSet<ServiceId>,
        background_workers: Vec<&'static str>,
    ) -> Self {
        let mut enabled_sorted: Vec<ServiceId> = enabled.to_vec();
        enabled_sorted.sort();
        enabled_sorted.dedup();

        let mut services = Vec::with_capacity(enabled_sorted.len());
        let mut closure_gaps = Vec::new();
        let mut reset_wired_count = 0usize;

        for id in enabled_sorted {
            let desc = id.descriptor();
            let is_reset_wired = reset_wired.contains(&id);
            if is_reset_wired {
                reset_wired_count += 1;
            }
            if desc.lifecycle.resettable && !is_reset_wired {
                closure_gaps.push(format!(
                    "service '{}' declares resettable=true but has no runtime reset hook wired",
                    desc.wire_name
                ));
            }
            let ready = !unhealthy.contains(&id);
            if !ready {
                closure_gaps.push(format!(
                    "service '{}' is not ready in live health diagnostics",
                    desc.wire_name
                ));
            }
            services.push(ServiceLifecycleStatus {
                service: id,
                protocol: desc.protocol,
                stateful: desc.stateful,
                capabilities: desc.lifecycle,
                reset_wired: is_reset_wired,
                ready,
            });
        }

        let closed = closure_gaps.is_empty();
        Self {
            enabled_count: services.len(),
            reset_wired_count,
            background_workers,
            services,
            closure_gaps,
            strict_aws: crate::settings::is_strict_aws(),
            closed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_flag_unwired_resettable_service_as_closure_gap() {
        let enabled = vec![ServiceId::DynamoDb, ServiceId::S3];
        let mut wired = BTreeSet::new();
        wired.insert(ServiceId::DynamoDb);

        let report = LifecycleReport::build(&enabled, &wired, &BTreeSet::new(), vec![]);
        assert!(!report.closed);
        assert_eq!(report.closure_gaps.len(), 1);
        assert!(report.closure_gaps[0].contains("s3"));
    }

    #[test]
    fn test_should_report_closed_when_all_resettable_services_wired_and_ready() {
        let enabled = vec![ServiceId::DynamoDb, ServiceId::ApiGatewayV2Execution];
        let mut wired = BTreeSet::new();
        wired.insert(ServiceId::DynamoDb);

        let report = LifecycleReport::build(
            &enabled,
            &wired,
            &BTreeSet::new(),
            vec!["dynamodb-ttl-reaper"],
        );
        assert!(report.closed);
        assert_eq!(report.closure_gaps.len(), 0);
        assert_eq!(report.reset_wired_count, 1);
    }
}
