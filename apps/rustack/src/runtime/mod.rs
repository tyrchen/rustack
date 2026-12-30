//! Runtime worker ownership, typed lifecycle closure, quiescence, and shutdown.
//!
//! Submodules separate orthogonal responsibilities:
//! - [`workers`]: Background task handles implementing [`rustack_core::BackgroundWorker`].
//! - [`hot_snapshot`]: Named in-memory hot snapshots and structural diffing.
//! - [`browse`]: Data browser projections, Prometheus gauges, and namespace cleanup.

mod browse;
mod hot_snapshot;
mod workers;

#[cfg(not(all(
    any(feature = "events", feature = "sns", feature = "dynamodb"),
    any(feature = "lambda", feature = "sqs")
)))]
use std::future::{Ready, ready};
use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet},
    fmt,
    future::Future,
    pin::Pin,
    sync::Arc,
};

#[cfg(any(
    feature = "events",
    feature = "sns",
    feature = "dynamodb",
    feature = "sqs"
))]
use anyhow::Context;
use anyhow::Result;
pub(crate) use hot_snapshot::HotSnapshotEntry;
#[cfg(any(feature = "dynamodb", feature = "events"))]
use rustack_core::BackgroundWorker;
use rustack_core::{LifecycleReport, ResettableService, ServiceId};
#[cfg(feature = "lambda")]
use rustack_lambda_core::diagnostics::InvocationWorkStatus;
use serde::Serialize;
use tokio::runtime::Handle;
#[cfg(feature = "events")]
pub(crate) use workers::EventSchedulerHandle;
#[cfg(feature = "dynamodb")]
pub(crate) use workers::TtlReaperHandle;

/// Opaque type-erased in-memory snapshot payload for one service.
pub(crate) type SnapshotBlob = Arc<dyn Any + Send + Sync>;

/// Boxed future returned by async hot-snapshot participants.
pub(crate) type SnapshotBoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Uniform lifecycle boundary for any service participating in microsecond
/// in-memory hot snapshots (`/_rustack/snapshots/hot/{name}/take|restore`).
pub(crate) trait HotSnapshotParticipant: Send + Sync {
    fn service_id(&self) -> ServiceId;
    fn capture(&self) -> SnapshotBoxFuture<'_, Result<SnapshotBlob>>;
    fn restore(&self, blob: SnapshotBlob) -> SnapshotBoxFuture<'_, Result<()>>;
}

struct SyncHotSnapshotAdapter<T, S> {
    service_id: ServiceId,
    provider: Arc<T>,
    export_fn: fn(&T) -> S,
    import_fn: fn(&T, S),
}

impl<T, S> HotSnapshotParticipant for SyncHotSnapshotAdapter<T, S>
where
    T: Send + Sync + 'static,
    S: Clone + Send + Sync + 'static,
{
    fn service_id(&self) -> ServiceId {
        self.service_id
    }

    fn capture(&self) -> SnapshotBoxFuture<'_, Result<SnapshotBlob>> {
        let snap = (self.export_fn)(self.provider.as_ref());
        Box::pin(async move { Ok(Arc::new(snap) as SnapshotBlob) })
    }

    fn restore(&self, blob: SnapshotBlob) -> SnapshotBoxFuture<'_, Result<()>> {
        let id = self.service_id;
        let result = blob
            .downcast_ref::<S>()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("hot snapshot type mismatch for service '{id}'"));
        match result {
            Ok(snap) => {
                (self.import_fn)(self.provider.as_ref(), snap);
                Box::pin(async { Ok(()) })
            }
            Err(err) => Box::pin(async move { Err(err) }),
        }
    }
}

#[cfg(feature = "stepfunctions")]
pub(crate) struct StepFunctionsHotSnapshotParticipant {
    api: Arc<crate::stepfunctions_api::StepFunctionsApi>,
}

#[cfg(feature = "stepfunctions")]
impl StepFunctionsHotSnapshotParticipant {
    pub(crate) const fn new(api: Arc<crate::stepfunctions_api::StepFunctionsApi>) -> Self {
        Self { api }
    }
}

#[cfg(feature = "stepfunctions")]
impl HotSnapshotParticipant for StepFunctionsHotSnapshotParticipant {
    fn service_id(&self) -> ServiceId {
        ServiceId::StepFunctions
    }

    fn capture(&self) -> SnapshotBoxFuture<'_, Result<SnapshotBlob>> {
        Box::pin(async move {
            let machines = self
                .api
                .export_hot_snapshot()
                .await
                .map_err(|err| anyhow::anyhow!(err))?;
            Ok(Arc::new(machines) as SnapshotBlob)
        })
    }

    fn restore(&self, blob: SnapshotBlob) -> SnapshotBoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let machines = blob
                .downcast_ref::<Vec<rustack_stepfunctions_core::MachineSnapshot>>()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("stepfunctions hot snapshot type mismatch"))?;
            self.api
                .import_hot_snapshot(machines)
                .await
                .map_err(|err| anyhow::anyhow!(err))
        })
    }
}

/// Zero-boilerplate adapter binding any `Arc<T>` service provider to the
/// [`ResettableService`] lifecycle boundary.
struct ResettableAdapter<T> {
    service_id: ServiceId,
    provider: Arc<T>,
    reset_fn: fn(&T),
}

impl<T: Send + Sync + 'static> ResettableService for ResettableAdapter<T> {
    fn service_id(&self) -> ServiceId {
        self.service_id
    }

    fn reset_state(&self) {
        (self.reset_fn)(self.provider.as_ref());
    }
}

/// Handles retained until quiescence, snapshot publication, and final shutdown.
#[derive(Default)]
pub(crate) struct RuntimeWorkers {
    /// Canonical list of enabled [`ServiceId`]s hosted by this runtime.
    pub(crate) enabled_services: Vec<ServiceId>,
    /// Typed resettable service registry closing `POST /_rustack/admin/reset`
    /// across every stateful AWS service.
    pub(crate) resettables: Vec<Arc<dyn ResettableService>>,
    /// Uniform in-memory hot-snapshot participants closing
    /// `/_rustack/snapshots/hot/{name}/take|restore` across all 31 stateful services.
    pub(crate) hot_snapshot_participants: Vec<Arc<dyn HotSnapshotParticipant>>,
    #[cfg(feature = "stepfunctions")]
    pub(crate) workflows: Option<crate::workflows::WorkflowStatus>,
    #[cfg(feature = "dynamodb")]
    pub(crate) dynamodb: Option<Arc<rustack_dynamodb_core::provider::RustackDynamoDB>>,
    #[cfg(feature = "dynamodb")]
    pub(crate) dynamodb_ttl_reaper: Option<TtlReaperHandle>,
    #[cfg(feature = "dynamodbstreams")]
    pub(crate) dynamodb_streams: Option<Arc<rustack_dynamodbstreams_core::storage::StreamStore>>,
    #[cfg(feature = "s3")]
    pub(crate) s3: Option<Arc<rustack_s3_core::RustackS3>>,
    #[cfg(feature = "events")]
    pub(crate) events: Option<Arc<rustack_events_core::provider::RustackEvents>>,
    #[cfg(feature = "events")]
    pub(crate) events_scheduler: Option<EventSchedulerHandle>,
    #[cfg(feature = "sns")]
    pub(crate) sns: Option<Arc<rustack_sns_core::provider::RustackSns>>,
    #[cfg(feature = "lambda")]
    pub(crate) lambda: Option<Arc<rustack_lambda_core::provider::RustackLambda>>,
    #[cfg(feature = "lambda")]
    pub(crate) esm_supervisor: Option<crate::esm_supervisor::EsmSupervisorHandle>,
    #[cfg(all(feature = "lambda", unix))]
    pub(crate) docker: Option<rustack_lambda_core::docker::DockerRuntimeStatus>,
    #[cfg(feature = "sqs")]
    pub(crate) sqs: Option<Arc<rustack_sqs_core::provider::RustackSqs>>,
    #[cfg(feature = "ssm")]
    pub(crate) ssm: Option<Arc<rustack_ssm_core::provider::RustackSsm>>,
    #[cfg(feature = "iam")]
    pub(crate) iam: Option<Arc<rustack_iam_core::provider::RustackIam>>,
    #[cfg(feature = "sts")]
    pub(crate) sts: Option<Arc<rustack_sts_core::provider::RustackSts>>,
    #[cfg(feature = "secretsmanager")]
    pub(crate) secretsmanager:
        Option<Arc<rustack_secretsmanager_core::provider::RustackSecretsManager>>,
    pub(crate) cognito: Option<Arc<crate::services::cognito::RustackCognito>>,
    pub(crate) scheduler: Option<Arc<crate::services::scheduler::RustackScheduler>>,
    pub(crate) bedrock: Option<Arc<crate::services::bedrock::RustackBedrock>>,
    pub(crate) firehose: Option<Arc<crate::services::firehose::RustackFirehose>>,
    pub(crate) pipes: Option<Arc<crate::services::pipes::RustackPipes>>,
    pub(crate) appconfig: Option<Arc<crate::services::appconfig::RustackAppConfig>>,
    pub(crate) xray: Option<Arc<crate::services::xray::RustackXRay>>,
    pub(crate) route53: Option<Arc<crate::services::route53::RustackRoute53>>,
    pub(crate) cognito_identity:
        Option<Arc<crate::services::cognito_identity::RustackCognitoIdentity>>,
    pub(crate) bedrock_agent: Option<Arc<crate::services::bedrock_agent::RustackBedrockAgent>>,
    pub(crate) hot_snapshots: tokio::sync::Mutex<BTreeMap<String, HotSnapshotEntry>>,
}

impl fmt::Debug for RuntimeWorkers {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RuntimeWorkers")
            .field("enabled_services", &self.enabled_services)
            .field("resettable_count", &self.resettables.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeliverySummary {
    accepted: u64,
    delivered: u64,
    failed: u64,
    rejected: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerDiagnostics {
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_tasks: Option<usize>,
    #[cfg(feature = "lambda")]
    #[serde(skip_serializing_if = "Option::is_none")]
    lambda_admission: Option<InvocationWorkStatus>,
    #[cfg(all(feature = "lambda", unix))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) docker: Option<rustack_lambda_core::docker::DockerCapabilities>,
    pub(crate) ready: bool,
    pub(crate) services: BTreeMap<&'static str, &'static str>,
    delivery: BTreeMap<&'static str, DeliverySummary>,
}

impl RuntimeWorkers {
    /// Register a synchronous stateful service provider into in-memory hot snapshots.
    pub(crate) fn register_hot_snapshot<T, S>(
        &mut self,
        service_id: ServiceId,
        provider: Arc<T>,
        export_fn: fn(&T) -> S,
        import_fn: fn(&T, S),
    ) where
        T: Send + Sync + 'static,
        S: Clone + Send + Sync + 'static,
    {
        self.hot_snapshot_participants
            .push(Arc::new(SyncHotSnapshotAdapter {
                service_id,
                provider,
                export_fn,
                import_fn,
            }));
    }

    /// Register a custom async hot-snapshot participant.
    #[cfg(feature = "stepfunctions")]
    pub(crate) fn register_async_hot_snapshot(
        &mut self,
        participant: Arc<dyn HotSnapshotParticipant>,
    ) {
        self.hot_snapshot_participants.push(participant);
    }

    /// Register a stateful service provider into the typed [`ResettableService`]
    /// closure so `POST /_rustack/admin/reset` and `GET /_rustack/lifecycle`
    /// observe it uniformly.
    pub(crate) fn register_resettable<T: Send + Sync + 'static>(
        &mut self,
        service_id: ServiceId,
        provider: Arc<T>,
        reset_fn: fn(&T),
    ) {
        self.resettables.push(Arc::new(ResettableAdapter {
            service_id,
            provider,
            reset_fn,
        }));
    }

    /// Build the live 9-dimension full-lifecycle closure report for `GET /_rustack/lifecycle`.
    pub(crate) fn lifecycle_report(&self) -> LifecycleReport {
        let reset_wired: BTreeSet<ServiceId> =
            self.resettables.iter().map(|r| r.service_id()).collect();
        let diag = self.diagnostics();
        let unhealthy: BTreeSet<ServiceId> = diag
            .services
            .iter()
            .filter(|(_, state)| **state != "running")
            .filter_map(|(name, _)| name.parse::<ServiceId>().ok())
            .collect();
        #[cfg_attr(
            not(any(feature = "dynamodb", feature = "events", feature = "lambda")),
            allow(unused_mut)
        )]
        let mut workers = Vec::new();
        #[cfg(feature = "dynamodb")]
        if let Some(ref reaper) = self.dynamodb_ttl_reaper {
            workers.push(BackgroundWorker::name(reaper));
        }
        #[cfg(feature = "events")]
        if let Some(ref sched) = self.events_scheduler {
            workers.push(BackgroundWorker::name(sched));
        }
        #[cfg(feature = "lambda")]
        if self.esm_supervisor.is_some() {
            workers.push("lambda-esm-supervisor");
        }
        LifecycleReport::build(&self.enabled_services, &reset_wired, &unhealthy, workers)
    }

    /// Report live supervisor state, independently of historical delivery failures.
    pub(crate) fn diagnostics(&self) -> WorkerDiagnostics {
        let readiness: &[Option<(&'static str, bool)>] = &[
            #[cfg(feature = "lambda")]
            self.lambda
                .as_ref()
                .map(|provider| ("lambda", provider.is_ready())),
            #[cfg(feature = "stepfunctions")]
            self.workflows
                .as_ref()
                .map(|workflow| ("stepfunctions", workflow.is_ready())),
            #[cfg(feature = "events")]
            self.events
                .as_ref()
                .map(|provider| ("events", provider.is_ready())),
            #[cfg(feature = "sns")]
            self.sns
                .as_ref()
                .map(|provider| ("sns", provider.is_ready())),
            #[cfg(feature = "dynamodb")]
            self.dynamodb
                .as_ref()
                .map(|provider| ("dynamodb", provider.is_ready())),
            #[cfg(feature = "sqs")]
            self.sqs
                .as_ref()
                .map(|provider| ("sqs", provider.is_ready())),
        ];
        let deliveries: &[Option<(&'static str, DeliverySummary)>] = &[
            #[cfg(feature = "events")]
            self.events.as_ref().map(|provider| {
                let stats = provider.delivery_stats();
                (
                    "events",
                    DeliverySummary {
                        accepted: stats.accepted,
                        delivered: stats.delivered,
                        failed: stats.failed,
                        rejected: stats.rejected,
                    },
                )
            }),
            #[cfg(feature = "sns")]
            self.sns.as_ref().map(|provider| {
                let stats = provider.delivery_stats();
                (
                    "sns",
                    DeliverySummary {
                        accepted: stats.accepted,
                        delivered: stats.delivered,
                        failed: stats.failed,
                        rejected: stats.rejected,
                    },
                )
            }),
        ];
        WorkerDiagnostics {
            runtime_tasks: Handle::try_current()
                .ok()
                .map(|handle| handle.metrics().num_alive_tasks()),
            #[cfg(feature = "lambda")]
            lambda_admission: self.lambda.as_ref().map(|provider| provider.work_status()),
            #[cfg(all(feature = "lambda", unix))]
            docker: self
                .docker
                .as_ref()
                .map(rustack_lambda_core::docker::DockerRuntimeStatus::capabilities),
            ready: readiness.iter().flatten().all(|(_, ready)| *ready),
            services: readiness
                .iter()
                .flatten()
                .map(|(name, ready)| (*name, if *ready { "running" } else { "failed" }))
                .collect(),
            delivery: deliveries.iter().flatten().copied().collect(),
        }
    }

    #[cfg(feature = "stepfunctions")]
    pub(crate) fn workflow_capabilities(&self) -> Option<serde_json::Value> {
        self.workflows
            .as_ref()
            .map(crate::workflows::WorkflowStatus::capabilities)
    }

    /// Trigger an immediate EventBridge, Scheduler, Firehose, Pipes, and AppConfig
    /// evaluation against `now_ms`.
    pub(crate) async fn fire_due_events_now(&self, now_ms: i64) -> usize {
        let mut fired = 0usize;
        #[cfg(feature = "events")]
        let mut events_fired = 0usize;
        #[cfg(feature = "events")]
        if let Some(events) = &self.events {
            events_fired = events.fire_due_scheduled_rules(now_ms);
            fired = fired.saturating_add(events_fired);
        }
        let scheduler_fired = if let Some(scheduler) = &self.scheduler {
            scheduler.fire_due_schedules(now_ms).await
        } else {
            0
        };
        fired = fired.saturating_add(scheduler_fired);
        #[cfg(feature = "events")]
        if (events_fired > 0 || scheduler_fired > 0)
            && let Some(events) = &self.events
        {
            events.flush_deliveries().await;
        }
        if let Some(pipes) = &self.pipes {
            fired = fired.saturating_add(pipes.poll_running_pipes().await);
        }
        if let Some(firehose) = &self.firehose {
            fired = fired.saturating_add(firehose.flush_due_streams(now_ms).await);
        }
        if let Some(appconfig) = &self.appconfig {
            fired = fired.saturating_add(appconfig.evaluate_deployments(now_ms));
        }
        fired
    }

    /// Trigger an immediate DynamoDB TTL expiration sweep (used after virtual clock advance).
    #[cfg_attr(not(feature = "dynamodb"), allow(clippy::unused_self))]
    pub(crate) fn reap_ttl_now(&self) -> usize {
        #[cfg(feature = "dynamodb")]
        if let Some(ddb) = &self.dynamodb {
            let mut total = 0usize;
            loop {
                let reaped = ddb.reap_expired_ttl_items(1024);
                total += reaped;
                if reaped < 1024 {
                    break;
                }
            }
            return total;
        }
        0
    }

    /// Collect live data-plane statistics for `GET /_rustack/admin/stats`.
    #[cfg_attr(
        not(any(feature = "dynamodb", feature = "dynamodbstreams", feature = "s3")),
        allow(clippy::unused_self)
    )]
    pub(crate) fn admin_stats(&self) -> serde_json::Value {
        let mut out = serde_json::Map::new();
        out.insert(
            "version".to_owned(),
            serde_json::json!(env!("CARGO_PKG_VERSION")),
        );
        #[cfg(feature = "dynamodb")]
        if let Some(dynamodb) = &self.dynamodb {
            out.insert("dynamodb".to_owned(), serde_json::json!(dynamodb.stats()));
        }
        #[cfg(feature = "dynamodbstreams")]
        if let Some(streams) = &self.dynamodb_streams {
            out.insert(
                "dynamodbStreams".to_owned(),
                serde_json::json!(streams.stats()),
            );
        }
        #[cfg(feature = "s3")]
        if let Some(s3) = &self.s3 {
            out.insert("s3".to_owned(), serde_json::json!(s3.stats()));
        }
        if let Some(firehose) = &self.firehose {
            out.insert(
                "firehose".to_owned(),
                serde_json::json!(firehose.snapshot_streams()),
            );
        }
        if let Some(pipes) = &self.pipes {
            out.insert(
                "pipes".to_owned(),
                serde_json::json!(pipes.snapshot_pipes()),
            );
        }
        if let Some(appconfig) = &self.appconfig {
            out.insert(
                "appconfig".to_owned(),
                serde_json::json!(appconfig.snapshot_summary()),
            );
        }
        if let Some(xray) = &self.xray {
            out.insert("xray".to_owned(), xray.stats_summary());
        }
        if let Some(route53) = &self.route53 {
            out.insert("route53".to_owned(), route53.stats_summary());
        }
        if let Some(cog_id) = &self.cognito_identity {
            out.insert("cognitoIdentity".to_owned(), cog_id.stats_summary());
        }
        if let Some(bedrock_agent) = &self.bedrock_agent {
            out.insert("bedrockAgent".to_owned(), bedrock_agent.stats_summary());
        }
        serde_json::Value::Object(out)
    }

    /// Reset in-memory state across every registered [`ResettableService`] for
    /// `POST /_rustack/admin/reset`.
    pub(crate) fn admin_reset(&self) -> serde_json::Value {
        let mut reset_services = Vec::<&'static str>::with_capacity(self.resettables.len());
        for svc in &self.resettables {
            svc.reset_state();
            reset_services.push(svc.service_id().as_str());
        }
        serde_json::json!({
            "status": "ok",
            "reset": reset_services,
        })
    }

    /// Quiesce producers before the unique workflow supervisor drains.
    #[cfg(any(feature = "events", feature = "sns", feature = "dynamodb"))]
    pub(crate) async fn quiesce_producers(&self, deadline: tokio::time::Instant) -> Result<()> {
        check_deadline(deadline)?;
        #[cfg(feature = "lambda")]
        if let Some(esm) = &self.esm_supervisor {
            tokio::time::timeout_at(deadline, esm.stop())
                .await
                .context("ESM supervisor stop deadline exceeded")?;
        }
        #[cfg(feature = "dynamodb")]
        if let Some(reaper) = &self.dynamodb_ttl_reaper {
            tokio::time::timeout_at(deadline, BackgroundWorker::stop(reaper))
                .await
                .context("DynamoDB TTL reaper stop deadline exceeded")?;
        }
        #[cfg(feature = "events")]
        if let Some(sched) = &self.events_scheduler {
            tokio::time::timeout_at(deadline, BackgroundWorker::stop(sched))
                .await
                .context("EventBridge scheduler stop deadline exceeded")?;
        }
        #[cfg(feature = "events")]
        if let Some(events) = &self.events {
            tokio::time::timeout_at(deadline, events.quiesce())
                .await
                .context("EventBridge quiesce deadline exceeded")??;
        }
        #[cfg(feature = "sns")]
        if let Some(sns) = &self.sns {
            tokio::time::timeout_at(deadline, sns.quiesce())
                .await
                .context("SNS quiesce deadline exceeded")?;
        }
        #[cfg(feature = "dynamodb")]
        if let Some(dynamodb) = &self.dynamodb {
            tokio::time::timeout_at(deadline, dynamodb.quiesce())
                .await
                .context("DynamoDB quiesce deadline exceeded")??;
        }
        Ok(())
    }

    /// Downstream consumers stay available until workflow cleanup joins.
    #[cfg(any(feature = "lambda", feature = "sqs"))]
    pub(crate) async fn quiesce_consumers(&self, deadline: tokio::time::Instant) -> Result<()> {
        check_deadline(deadline)?;
        #[cfg(feature = "lambda")]
        if let Some(lambda) = &self.lambda {
            lambda
                .quiesce(deadline.saturating_duration_since(tokio::time::Instant::now()))
                .await?;
        }
        #[cfg(feature = "sqs")]
        if let Some(sqs) = &self.sqs {
            tokio::time::timeout_at(deadline, sqs.quiesce())
                .await
                .context("SQS quiesce deadline exceeded")??;
        }
        Ok(())
    }

    #[cfg(not(any(feature = "events", feature = "sns", feature = "dynamodb")))]
    pub(crate) fn quiesce_producers(&self, deadline: tokio::time::Instant) -> Ready<Result<()>> {
        tracing::debug!(workers = ?self.diagnostics(), "No producer services require quiescence");
        ready(check_deadline(deadline))
    }

    #[cfg(not(any(feature = "lambda", feature = "sqs")))]
    pub(crate) fn quiesce_consumers(&self, deadline: tokio::time::Instant) -> Ready<Result<()>> {
        tracing::debug!(workers = ?self.diagnostics(), "No consumer services require quiescence");
        ready(check_deadline(deadline))
    }

    /// Final resource destruction. Call only after the snapshot decision.
    pub(crate) async fn shutdown(&self, deadline: tokio::time::Instant) -> Result<()> {
        // After the snapshot decision, stop independent resource owners together:
        // a failed queue worker must not delay killing Lambda child processes.
        let ((), events_result, (), lambda_result, ()) = tokio::join!(
            async {
                #[cfg(feature = "lambda")]
                if let Some(esm) = &self.esm_supervisor {
                    esm.stop().await;
                }
                #[cfg(feature = "dynamodb")]
                if let Some(reaper) = &self.dynamodb_ttl_reaper {
                    BackgroundWorker::stop(reaper).await;
                }
                #[cfg(feature = "events")]
                if let Some(sched) = &self.events_scheduler {
                    BackgroundWorker::stop(sched).await;
                }
            },
            async {
                #[cfg(feature = "events")]
                if let Some(events) = &self.events {
                    events.shutdown().await?;
                }
                Result::<()>::Ok(())
            },
            async {
                #[cfg(feature = "sns")]
                if let Some(sns) = &self.sns {
                    sns.shutdown().await;
                }
            },
            async {
                #[cfg(feature = "lambda")]
                if let Some(lambda) = &self.lambda {
                    lambda.shutdown_before(deadline).await?;
                }
                Result::<()>::Ok(())
            },
            async {
                #[cfg(feature = "sqs")]
                if let Some(sqs) = &self.sqs {
                    sqs.shutdown_all().await;
                }
            },
        );
        events_result?;
        lambda_result?;
        check_deadline(deadline)
    }
}

fn check_deadline(deadline: tokio::time::Instant) -> Result<()> {
    anyhow::ensure!(
        tokio::time::Instant::now() < deadline,
        "runtime quiescence deadline exceeded"
    );
    Ok(())
}

#[cfg(test)]
mod diagnostic_tests {
    #[cfg(feature = "lambda")]
    use rustack_lambda_core::{config::LambdaConfig, provider::RustackLambda};

    use super::*;

    #[test]
    fn test_should_omit_admission_counts_without_an_installed_lambda_provider() {
        let value = serde_json::to_value(RuntimeWorkers::default().diagnostics()).unwrap();
        assert!(value.get("lambdaAdmission").is_none());
    }

    #[cfg(feature = "lambda")]
    #[tokio::test]
    async fn test_should_project_the_actual_installed_lambda_admission_without_starting_work() {
        let provider = Arc::new(RustackLambda::new(LambdaConfig::default()));
        let workers = RuntimeWorkers {
            lambda: Some(provider.clone()),
            ..RuntimeWorkers::default()
        };
        let value = serde_json::to_value(workers.diagnostics()).unwrap();
        assert_eq!(
            value.get("lambdaAdmission"),
            Some(&serde_json::json!({"acceptedInvocations":0,
            "activeExecutions":0,"accepting":true,"limits":{"acceptedInvocations":128,
            "activeExecutions":32,"defaultFunctionExecutions":8}}))
        );
        assert_eq!(provider.work_status().active_executions, 0);
    }
}
