//! Lambda business logic provider.
//!
//! Implements all Lambda CRUD operations, building responses from internal
//! storage types. Phase 0 operations (function CRUD + invoke) are fully
//! implemented; later phases (versions, aliases, permissions, tags, URLs)
//! return appropriate errors until implemented.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tracing::info;

/// Maximum deployment package size (50 MB zipped, per Appendix C).
const MAX_ZIP_SIZE: usize = crate::artifact::MAX_ZIP_BYTES;

/// Maximum synchronous invoke payload size (6 MB, per Appendix C).
const MAX_SYNC_PAYLOAD: usize = 6 * 1024 * 1024;

/// Hard upper bound for one code-source fetch before any artifact is staged.
const CODE_FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum S3 bucket name length (per S3 naming rules).
const MAX_S3_BUCKET_LEN: usize = 63;

/// Maximum S3 object key length (per S3 limits).
const MAX_S3_KEY_LEN: usize = 1024;

/// Maximum S3 object version id length.
const MAX_S3_VERSION_LEN: usize = 256;

use rustack_lambda_model::{
    input::{
        AddLayerVersionPermissionInput, AddPermissionInput, CreateAliasInput,
        CreateEventSourceMappingInput, CreateFunctionInput, CreateFunctionUrlConfigInput,
        EventInvokeConfigInput, PublishLayerVersionInput, PublishVersionInput, TagResourceInput,
        UpdateAliasInput, UpdateEventSourceMappingInput, UpdateFunctionCodeInput,
        UpdateFunctionConfigurationInput, UpdateFunctionUrlConfigInput,
    },
    output::{
        AccountLimit, AccountUsage, AddLayerVersionPermissionOutput, AddPermissionOutput,
        GetAccountSettingsOutput, GetFunctionCodeSigningConfigOutput, GetFunctionOutput,
        GetLayerVersionPolicyOutput, GetPolicyOutput, ListAliasesOutput,
        ListEventSourceMappingsOutput, ListFunctionUrlConfigsOutput, ListFunctionsOutput,
        ListLayerVersionsOutput, ListLayersOutput, ListTagsOutput, ListVersionsOutput,
        PublishLayerVersionOutput,
    },
    types::{
        AliasConfiguration, AliasRoutingConfiguration, Concurrency, EnvironmentResponse,
        EphemeralStorage, EventSourceMappingConfiguration, FunctionCodeLocation,
        FunctionConfiguration, FunctionEventInvokeConfig, FunctionUrlConfig, ImageConfigResponse,
        Layer, LayerVersionContentOutput, LayerVersionsListItem, LayersListItem, SnapStartResponse,
        TracingConfigResponse, VpcConfigResponse,
    },
};
use tokio::{
    sync::{SemaphorePermit, watch},
    time::{Instant, timeout_at},
};

use crate::{
    artifact::{Architecture, DeploymentArtifact, ImageArtifact, ImageReference},
    code::{S3CodeFetchError, S3CodeFetcher, UnavailableS3CodeFetcher},
    config::LambdaConfig,
    deployment::{DeploymentState, check_revision},
    diagnostics::InvocationWorkStatus,
    error::LambdaServiceError,
    executor::{
        AutoExecutor, ExecutionRevision, Executor, ExecutorBackend, ExecutorError, InvokeRequest,
        NativeExecutor, NoopExecutor, SquibExecutor,
    },
    function_config::{
        validate_create_settings, validate_execution_settings, validate_provided_settings,
    },
    identity::FunctionResourceId,
    invocation::{InvocationHandle, InvocationSubmission},
    resolver::{
        alias_arn, function_arn, function_version_arn, layer_arn, layer_version_arn,
        parse_layer_version_arn, resolve_function_ref, resolve_version, resolve_version_weighted,
    },
    storage::{
        AliasRecord, EventInvokeConfigRecord, EventSourceMappingRecord, EventSourceMappingStore,
        EventSourceMappingStoreSnapshot, FunctionRecord, FunctionStore, FunctionStoreSnapshot,
        FunctionUrlConfigRecord, LayerStore, LayerStoreSnapshot, LayerVersionRecord,
        PolicyDocument, PolicyStatement, StagedArtifact, VersionRecord, compute_sha256,
    },
};
#[cfg(unix)]
use crate::{
    deployment::{ImageDeploymentConfig, ImageDeploymentManager},
    docker::{DockerCodeArchive, DockerError, ImageLeasePort},
};

/// Selects the AWS `Invoke` invocation type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvokeKind {
    /// Synchronous — wait for the function and return its response.
    RequestResponse,
    /// Fire-and-forget — return 202 immediately, run in the background.
    Event,
    /// Validate only — no execution, return 204.
    DryRun,
}

/// Build the executor backend for the given configuration.
///
/// `Disabled` and unqualified Docker constructors fail execution explicitly.
/// `Auto` is an explicit operator opt-in and chooses the concrete backend per invocation.
fn build_executor(config: &LambdaConfig) -> Arc<dyn Executor> {
    match config.executor {
        ExecutorBackend::Disabled => Arc::new(NoopExecutor::new()),
        ExecutorBackend::Docker => Arc::new(NoopExecutor::without_docker_runtime()),
        ExecutorBackend::Auto => Arc::new(AutoExecutor::new(
            config.max_warm_instances,
            config.idle_timeout,
            config.init_timeout,
            config.squib.clone(),
        )),
        ExecutorBackend::Native => Arc::new(NativeExecutor::new(
            config.max_warm_instances,
            config.idle_timeout,
            config.init_timeout,
        )),
        ExecutorBackend::Squib => Arc::new(SquibExecutor::new(config.squib.clone())),
    }
}

mod snapshot;
pub use snapshot::DockerArchiveProfile;

/// Outcome of an [`RustackLambda::invoke`] call, mapping cleanly to AWS
/// `Invoke` response codes.
#[derive(Debug, Clone)]
pub enum InvokeOutcome {
    /// `DryRun` succeeded — return 204.
    DryRun,
    /// `Event` queued for asynchronous execution — return 202.
    Async {
        /// Synthetic request id for log correlation.
        request_id: String,
    },
    /// `RequestResponse` completed.
    Sync(crate::executor::InvokeResponse),
}

/// Application-owned sink that persists Lambda execution logs (e.g., to
/// CloudWatch Logs `/aws/lambda/{function_name}`).
pub trait LambdaLogSink: Send + Sync + std::fmt::Debug + 'static {
    /// Record execution log output for a completed invocation.
    fn emit_log(&self, function_name: &str, request_id: &str, log_output: &str);
}

/// Application-owned sink that delivers asynchronous Lambda `EventInvokeConfig`
/// `OnSuccess` / `OnFailure` destination payloads (SQS, SNS, Lambda, EventBridge).
#[async_trait]
pub trait AsyncDestinationSink: Send + Sync + std::fmt::Debug + 'static {
    /// Deliver an AWS Lambda async destination JSON payload to `destination_arn`.
    async fn deliver(&self, destination_arn: &str, payload_json: &str) -> Result<(), String>;
}

/// Lambda business logic provider.
///
/// Holds the function store, layer store, and service configuration.
/// All operations are implemented as methods that return domain types or errors.
#[derive(Debug)]
pub struct RustackLambda {
    store: Arc<FunctionStore>,
    layer_store: Arc<LayerStore>,
    esm_store: Arc<EventSourceMappingStore>,
    config: LambdaConfig,
    executor: Arc<dyn Executor>,
    code_fetcher: Arc<dyn S3CodeFetcher>,
    log_sink: Option<Arc<dyn LambdaLogSink>>,
    async_dest_sink: Option<Arc<dyn AsyncDestinationSink>>,
    work: crate::work::WorkManager,
    #[cfg(unix)]
    deployments: Option<ImageDeploymentManager>,
}

/// Serializable Lambda provider snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LambdaSnapshot {
    /// Function metadata and deployment packages.
    pub functions: FunctionStoreSnapshot,
    /// Layer metadata.
    pub layers: LayerStoreSnapshot,
    /// Event source mappings.
    pub event_source_mappings: EventSourceMappingStoreSnapshot,
}

/// Deployment package source for `CreateFunction` / `UpdateFunctionCode`.
///
/// Bundles the mutually-exclusive code inputs so `process_code` stays within
/// the argument-count limit and both call sites share one field mapping.
#[derive(Debug, Clone, Copy, Default)]
struct CodeSource<'a> {
    /// Base64-encoded inline zip.
    zip_file_b64: Option<&'a str>,
    /// S3 bucket for the deployment package.
    s3_bucket: Option<&'a str>,
    /// S3 key for the deployment package.
    s3_key: Option<&'a str>,
    /// S3 object version for the deployment package.
    s3_object_version: Option<&'a str>,
    /// Container image URI.
    image_uri: Option<&'a str>,
}

#[derive(Debug)]
enum ProcessedCode<'a> {
    Zip(StagedArtifact<'a>),
    Image(ImageReference),
}

impl ProcessedCode<'_> {
    fn parts(&self) -> (String, u64, Option<Bytes>, Option<PathBuf>, Option<String>) {
        match self {
            Self::Zip(staged) => {
                let artifact = staged.artifact();
                (
                    artifact.sha256().to_owned(),
                    artifact.zip_bytes().len() as u64,
                    Some(artifact.zip_bytes().clone()),
                    Some(artifact.code_root().to_path_buf()),
                    None,
                )
            }
            Self::Image(reference) => (
                String::new(),
                0,
                None,
                None,
                Some(reference.as_str().into()),
            ),
        }
    }

    fn commit(self) {
        if let Self::Zip(staged) = self {
            staged.commit();
        }
    }
}

#[derive(Debug)]
struct InvocationOptions {
    asynchronous: bool,
    deadline: Option<Instant>,
    capture_logs: bool,
    cancellation: Option<watch::Receiver<bool>>,
}
fn check_external_cancellation(
    signal: Option<&watch::Receiver<bool>>,
) -> Result<(), LambdaServiceError> {
    if signal.is_some_and(|signal| *signal.borrow() || signal.has_changed().is_err()) {
        Err(ExecutorError::Cancelled.into())
    } else {
        Ok(())
    }
}

impl RustackLambda {
    /// Sample real invocation ownership without admission or supervisor startup.
    ///
    /// The counters are independently sampled and include retained cleanup and
    /// backend pool waiting. They do not count physical running containers.
    ///
    /// ```
    /// use rustack_lambda_core::{config::LambdaConfig, provider::RustackLambda};
    /// let provider = RustackLambda::new(LambdaConfig::default());
    /// let status = provider.work_status();
    /// assert_eq!(status.active_executions, 0);
    /// assert_eq!(status.limits.active_executions, 32);
    /// ```
    #[must_use]
    pub fn work_status(&self) -> InvocationWorkStatus {
        self.work.status()
    }

    /// Create a new Lambda provider with the given store and config.
    ///
    /// The executor is selected from `config.executor`.
    #[must_use]
    pub fn with_store(store: FunctionStore, config: LambdaConfig) -> Self {
        let executor = build_executor(&config);
        Self {
            store: Arc::new(store),
            layer_store: Arc::new(LayerStore::new()),
            esm_store: Arc::new(EventSourceMappingStore::new()),
            config,
            executor,
            code_fetcher: Arc::new(UnavailableS3CodeFetcher),
            log_sink: None,
            async_dest_sink: None,
            work: crate::work::WorkManager::new(),
            #[cfg(unix)]
            deployments: None,
        }
    }

    /// Create a new Lambda provider from config, using a temp directory for code.
    #[must_use]
    pub fn new(config: LambdaConfig) -> Self {
        let code_dir = std::env::temp_dir().join("rustack-lambda-code");
        let store = FunctionStore::new(code_dir);
        let executor = build_executor(&config);
        Self {
            store: Arc::new(store),
            layer_store: Arc::new(LayerStore::new()),
            esm_store: Arc::new(EventSourceMappingStore::new()),
            config,
            executor,
            code_fetcher: Arc::new(UnavailableS3CodeFetcher),
            log_sink: None,
            async_dest_sink: None,
            work: crate::work::WorkManager::new(),
            #[cfg(unix)]
            deployments: None,
        }
    }

    /// Construct the provider with an explicit executor (tests + integration
    /// harnesses).
    #[must_use]
    pub fn with_executor(
        store: FunctionStore,
        config: LambdaConfig,
        executor: Arc<dyn Executor>,
    ) -> Self {
        Self {
            store: Arc::new(store),
            layer_store: Arc::new(LayerStore::new()),
            esm_store: Arc::new(EventSourceMappingStore::new()),
            config,
            executor,
            code_fetcher: Arc::new(UnavailableS3CodeFetcher),
            log_sink: None,
            async_dest_sink: None,
            work: crate::work::WorkManager::new(),
            #[cfg(unix)]
            deployments: None,
        }
    }

    /// Attach an S3 code fetcher for `S3Bucket`/`S3Key` deployment packages.
    ///
    /// Without a fetcher (or with the default), S3 code packages are rejected
    /// at creation time with a clear error instead of failing at invoke.
    #[must_use]
    pub fn with_code_fetcher(mut self, fetcher: Arc<dyn S3CodeFetcher>) -> Self {
        self.code_fetcher = fetcher;
        self
    }

    /// Attach a CloudWatch Logs sink so invocation logs are persisted to `/aws/lambda/{fn}`.
    #[must_use]
    pub fn with_log_sink(mut self, sink: Arc<dyn LambdaLogSink>) -> Self {
        self.log_sink = Some(sink);
        self
    }

    /// Attach an async destination sink for `EventInvokeConfig` (`OnSuccess`/`OnFailure`) and DLQ.
    #[must_use]
    pub fn with_async_dest_sink(mut self, sink: Arc<dyn AsyncDestinationSink>) -> Self {
        self.async_dest_sink = Some(sink);
        self
    }

    /// Attach qualified image preparation after executor readiness probes succeed.
    ///
    /// # Errors
    /// Rejects non-Docker/unavailable executors, duplicate attachment or invalid owner
    /// configuration. The runtime must retain the image owner until all deployment/execution
    /// consumers settle.
    ///
    /// ```no_run
    /// # fn attach(provider:rustack_lambda_core::provider::RustackLambda, port:rustack_lambda_core::docker::ImageLeasePort) -> Result<(),rustack_lambda_core::error::LambdaServiceError> {
    /// let provider = provider.with_image_preparation(port, rustack_lambda_core::deployment::ImageDeploymentConfig::default())?;
    /// # Ok(()) }
    /// ```
    #[cfg(unix)]
    pub fn with_image_preparation(
        mut self,
        port: ImageLeasePort,
        config: ImageDeploymentConfig,
    ) -> Result<Self, LambdaServiceError> {
        if self.config.executor != ExecutorBackend::Docker
            || self.executor.image_available().is_err()
            || self.deployments.is_some()
        {
            return Err(LambdaServiceError::DockerNotAvailable);
        }
        self.deployments = Some(ImageDeploymentManager::start(
            self.store.clone(),
            port,
            config,
        )?);
        Ok(self)
    }

    #[cfg(unix)]
    fn image_deployments(&self) -> Result<&ImageDeploymentManager, LambdaServiceError> {
        if self.config.executor != ExecutorBackend::Docker
            || self.executor.image_available().is_err()
        {
            return Err(LambdaServiceError::DockerNotAvailable);
        }
        self.deployments
            .as_ref()
            .ok_or(LambdaServiceError::DockerNotAvailable)
    }

    fn create_image_deployment(
        &self,
        record: FunctionRecord,
    ) -> Result<FunctionRecord, LambdaServiceError> {
        #[cfg(unix)]
        {
            self.image_deployments()?.create(record)
        }
        #[cfg(not(unix))]
        {
            drop(record);
            Err(LambdaServiceError::DockerNotAvailable)
        }
    }

    fn update_image_deployment(
        &self,
        before: &FunctionRecord,
        reference: ImageReference,
        architecture: Architecture,
        requested: Option<&str>,
    ) -> Result<FunctionConfiguration, LambdaServiceError> {
        #[cfg(unix)]
        {
            let accepted = self.image_deployments()?.update_with_revision(
                before,
                reference,
                architecture,
                requested,
            )?;
            Ok(self.build_function_configuration(&accepted, &accepted.latest))
        }
        #[cfg(not(unix))]
        {
            let _ = (before, reference, architecture, requested);
            Err(LambdaServiceError::DockerNotAvailable)
        }
    }

    /// Borrow the executor (e.g. for tests asserting backend behavior).
    #[must_use]
    pub fn executor(&self) -> &Arc<dyn Executor> {
        &self.executor
    }

    /// Stop all warm executor instances. Wired into the rustack server's
    /// graceful shutdown path.
    pub async fn shutdown(&self) {
        if let Err(error) = self
            .shutdown_before(Instant::now() + Duration::from_secs(10))
            .await
        {
            tracing::error!(%error, "Lambda shutdown did not confirm cleanup");
        }
    }

    /// Stop deployment, invocation and executor owners under one absolute deadline.
    /// # Errors
    /// Returns retained deployment/work/executor failures or deadline expiry.
    /// Repeating a timed-out observation resumes the same lower owners.
    /// ```no_run
    /// # async fn stop(provider:&rustack_lambda_core::provider::RustackLambda){
    /// let result=provider.shutdown_before(tokio::time::Instant::now()+std::time::Duration::from_secs(30)).await;
    /// # }
    /// ```
    pub async fn shutdown_before(&self, deadline: Instant) -> Result<(), LambdaServiceError> {
        #[cfg(unix)]
        let deployment = match &self.deployments {
            Some(owner) => owner.shutdown(deadline).await,
            None => Ok(()),
        };
        self.work.cancel_all();
        let work = self
            .work
            .quiesce(deadline.saturating_duration_since(Instant::now()))
            .await;
        let executor = timeout_at(deadline, self.executor.shutdown())
            .await
            .map_err(|_| {
                ExecutorError::CleanupFailed("Lambda executor cleanup observation expired".into())
            })
            .and_then(|result| result);
        #[cfg(unix)]
        deployment?;
        work?;
        executor?;
        if Instant::now() >= deadline {
            return Err(ExecutorError::DeadlineExceeded.into());
        }
        Ok(())
    }

    /// Check selected backend/deployment health without invoking a function.
    /// Ordinary handler failures do not poison this observation.
    /// ```no_run
    /// # fn ready(provider:&rustack_lambda_core::provider::RustackLambda){let ready=provider.is_ready();}
    /// ```
    /// Clear all stored Lambda functions, layers, and event source mappings.
    pub fn reset(&self) {
        self.store.clear();
        self.layer_store.clear();
        self.esm_store.clear();
    }

    /// Return whether the Lambda provider is ready to accept invocations.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        if self.config.executor != ExecutorBackend::Docker {
            return true;
        }
        if self.executor.image_available().is_err() {
            return false;
        }
        #[cfg(unix)]
        {
            self.deployments.as_ref().is_some_and(|owner| {
                let status = owner.status();
                status.accepting && !status.failed
            })
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Reject metadata-only image archives before opening ordinary Docker ingress.
    /// # Errors
    /// Returns an error if usable saved images lack live immutable leases or the
    /// qualified backend is unavailable. Failed creations remain inspectable.
    /// ```no_run
    /// # fn restore(provider:&rustack_lambda_core::provider::RustackLambda){let result=provider.validate_runtime_restore();}
    /// ```
    pub fn validate_runtime_restore(&self) -> Result<(), LambdaServiceError> {
        if self.config.executor == ExecutorBackend::Docker && self.store.has_unleased_images() {
            return Err(invalid_parameter(
                "Docker archive contains an unleased usable image",
            ));
        }
        if self.config.executor == ExecutorBackend::Docker {
            self.executor.image_available()?;
            if let Some(architecture) = self.executor.docker_zip_architecture() {
                self.executor.zip_available(architecture)?;
            }
        }
        Ok(())
    }

    /// Configured Docker archive bound, separate from Native archive payloads.
    ///
    /// ```no_run
    /// # fn limit(provider: &rustack_lambda_core::provider::RustackLambda) {
    /// let limit = provider.archive_payload_limit();
    /// # }
    /// ```
    #[must_use]
    pub fn archive_payload_limit(&self) -> Option<usize> {
        self.docker_archive_profile()
            .map(DockerArchiveProfile::payload_limit)
    }

    /// Configured Docker archive profile, independently of current readiness.
    ///
    /// ```
    /// # use rustack_lambda_core::{config::LambdaConfig, provider::RustackLambda};
    /// let provider = RustackLambda::new(LambdaConfig::default());
    /// assert_eq!(provider.docker_archive_profile(), None);
    /// ```
    #[must_use]
    pub fn docker_archive_profile(&self) -> Option<DockerArchiveProfile> {
        (self.config.executor == ExecutorBackend::Docker).then(|| {
            self.executor.docker_zip_architecture().map_or(
                DockerArchiveProfile::ImageOnly,
                DockerArchiveProfile::ProvidedZip,
            )
        })
    }

    /// Stop accepting invocation work and drain it before snapshot export.
    ///
    /// # Errors
    /// Returns an error after cancelling remaining tasks when the deadline expires.
    pub async fn quiesce(&self, timeout: Duration) -> Result<(), LambdaServiceError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| invalid_parameter("Invalid Lambda quiesce budget"))?;
        #[cfg(unix)]
        if let Some(owner) = &self.deployments {
            if let Err(error) = owner.quiesce(deadline).await {
                owner.cancel();
                self.work.cancel_all();
                return Err(error.into());
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let cleanup_budget = (remaining / 10).min(Duration::from_secs(1));
        let result = self
            .work
            .quiesce(remaining.saturating_sub(cleanup_budget))
            .await;
        if result.is_err()
            && !matches!(
                timeout_at(deadline, self.executor.shutdown()).await,
                Ok(Ok(()))
            )
        {
            tracing::error!("Lambda executor cancellation deadline exceeded");
        }
        result?;
        if self.config.executor == ExecutorBackend::Docker {
            self.executor.image_available()?;
        }
        Ok(())
    }

    /// Export a point-in-time snapshot of Lambda resources.
    #[must_use]
    pub fn export_snapshot(&self) -> LambdaSnapshot {
        LambdaSnapshot {
            functions: self.store.export_snapshot(),
            layers: self.layer_store.export_snapshot(),
            event_source_mappings: self.esm_store.export_snapshot(),
        }
    }

    /// Export archive metadata only when the installed profile can restore it.
    ///
    /// # Errors
    /// Returns unavailable/unleased Image backend, excessive metadata, worker or
    /// deadline failure. Native ZIP export keeps its existing representation.
    ///
    /// ```no_run
    /// # async fn save(provider: &rustack_lambda_core::provider::RustackLambda) -> Result<(), rustack_lambda_core::error::LambdaServiceError> {
    /// let saved = provider.export_snapshot_before(tokio::time::Instant::now() + std::time::Duration::from_secs(30)).await?;
    /// # Ok(()) }
    /// ```
    pub async fn export_snapshot_before(
        &self,
        deadline: Instant,
    ) -> Result<LambdaSnapshot, LambdaServiceError> {
        if self.config.executor == ExecutorBackend::Docker {
            self.validate_runtime_restore()?;
            self.store.check_snapshot_counts(
                snapshot::MAX_IMAGE_FUNCTIONS,
                snapshot::MAX_IMAGE_REVISIONS,
            )?;
            #[cfg(unix)]
            {
                let saved = snapshot::export_docker(
                    self,
                    deadline,
                    self.docker_archive_profile()
                        .ok_or(LambdaServiceError::DockerNotAvailable)?,
                )
                .await?;
                self.validate_runtime_restore()?;
                self.image_deployments()?;
                return Ok(saved);
            }
            #[cfg(not(unix))]
            return Err(LambdaServiceError::DockerNotAvailable);
        }
        Ok(self.export_snapshot())
    }

    /// Replace Lambda resources from a snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if deployment package restoration fails.
    pub async fn import_snapshot(
        &self,
        snapshot: LambdaSnapshot,
    ) -> Result<(), LambdaServiceError> {
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(300))
            .ok_or_else(|| invalid_parameter("Invalid Lambda restore deadline"))?;
        self.import_snapshot_before(snapshot, deadline).await
    }

    /// Restore quiescent/startup resources before one captured commit deadline.
    ///
    /// Docker validates the complete candidate and reacquires exact saved content
    /// before replacing any resource. There is no live import HTTP action.
    ///
    /// # Errors
    /// Returns bounded validation, unavailable backend, immutable content, quota,
    /// deadline or retained cleanup failure without publishing a failed candidate.
    ///
    /// ```no_run
    /// # async fn restore(provider: &rustack_lambda_core::provider::RustackLambda, saved: rustack_lambda_core::provider::LambdaSnapshot) -> Result<(), rustack_lambda_core::error::LambdaServiceError> {
    /// provider.import_snapshot_before(saved, tokio::time::Instant::now() + std::time::Duration::from_secs(30)).await?;
    /// # Ok(()) }
    /// ```
    pub async fn import_snapshot_before(
        &self,
        snapshot: LambdaSnapshot,
        deadline: Instant,
    ) -> Result<(), LambdaServiceError> {
        if self.config.executor == ExecutorBackend::Docker {
            #[cfg(unix)]
            {
                self.image_deployments()?;
                let profile = self
                    .docker_archive_profile()
                    .ok_or(LambdaServiceError::DockerNotAvailable)?;
                if let Some(architecture) = profile.zip_architecture() {
                    self.executor.zip_available(architecture)?;
                }
                let snapshot = snapshot::validate_docker(
                    snapshot,
                    deadline,
                    &self.config.default_region,
                    &self.config.account_id,
                    profile,
                )
                .await?;
                let manager = self.image_deployments()?;
                let prepared = manager
                    .prepare_restore(snapshot.functions, deadline, profile)
                    .await?;
                self.image_deployments()?.restore_available()?;
                if let Some(architecture) = profile.zip_architecture() {
                    self.executor.zip_available(architecture)?;
                }
                prepared.commit_before(deadline)?;
                self.layer_store.import_snapshot(snapshot.layers);
                self.esm_store
                    .import_snapshot(snapshot.event_source_mappings);
                return Ok(());
            }
            #[cfg(not(unix))]
            return Err(LambdaServiceError::DockerNotAvailable);
        }
        self.store.import_snapshot(snapshot.functions).await?;
        self.layer_store.import_snapshot(snapshot.layers);
        self.esm_store
            .import_snapshot(snapshot.event_source_mappings);
        Ok(())
    }

    /// Returns a reference to the underlying function store.
    #[must_use]
    pub fn store(&self) -> &FunctionStore {
        &self.store
    }

    /// Returns a reference to the layer store.
    #[must_use]
    pub fn layer_store(&self) -> &LayerStore {
        &self.layer_store
    }

    /// Returns a reference to the event source mapping store.
    #[must_use]
    pub fn esm_store(&self) -> &EventSourceMappingStore {
        &self.esm_store
    }

    /// Returns a reference to the service configuration.
    #[must_use]
    pub fn config(&self) -> &LambdaConfig {
        &self.config
    }

    // ---------------------------------------------------------------
    // Phase 0: Function CRUD
    // ---------------------------------------------------------------

    /// Create a new Lambda function.
    ///
    /// Validates the input, stores the deployment package, and inserts
    /// the function record into the store.
    ///
    /// # Errors
    ///
    /// Rejects invalid deployment settings, duplicate functions, unavailable image execution,
    /// exhausted deployment admission, or ZIP/S3 staging and storage failures.
    #[allow(clippy::too_many_lines)]
    pub async fn create_function(
        &self,
        input: CreateFunctionInput,
    ) -> Result<FunctionConfiguration, LambdaServiceError> {
        let name = &input.function_name;
        crate::resolver::FunctionName::parse(name)?;
        if name.is_empty() || name.len() > 140 {
            return Err(LambdaServiceError::InvalidParameter {
                message: "Function name must be between 1 and 140 characters".to_owned(),
            });
        }

        // Validate handler length (Appendix C: max 128 chars).
        if let Some(ref handler) = input.handler {
            if handler.len() > 128 {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Handler must be at most 128 characters".to_owned(),
                });
            }
        }

        // Validate description length (Appendix C: max 256 chars).
        if let Some(ref desc) = input.description {
            if desc.len() > 256 {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Description must be at most 256 characters".to_owned(),
                });
            }
        }

        // Validate timeout (Appendix C: 1-900 seconds).
        if let Some(timeout) = input.timeout {
            if !(1..=900).contains(&timeout) {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Timeout must be between 1 and 900 seconds".to_owned(),
                });
            }
        }

        // Validate memory size (Appendix C: 128-10240 MB).
        if let Some(memory) = input.memory_size {
            if !(128..=10_240).contains(&memory) {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Memory size must be between 128 and 10240 MB".to_owned(),
                });
            }
        }

        // Validate ephemeral storage (Appendix C: 512-10240 MB).
        if let Some(ref ephemeral) = input.ephemeral_storage {
            if !(512..=10_240).contains(&ephemeral.size) {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Ephemeral storage must be between 512 and 10240 MB".to_owned(),
                });
            }
        }

        // Validate environment variables total size (Appendix C: 4 KB).
        if let Some(ref env) = input.environment {
            if let Some(ref vars) = env.variables {
                let total_size: usize = vars.iter().map(|(k, v)| k.len() + v.len()).sum();
                if total_size > 4096 {
                    return Err(LambdaServiceError::InvalidParameter {
                        message: "Environment variables total size exceeds 4 KB limit".to_owned(),
                    });
                }
            }
        }

        // Validate tags count (Appendix C: max 50).
        if let Some(ref tags) = input.tags {
            if tags.len() > 50 {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Tags count exceeds the limit of 50".to_owned(),
                });
            }
        }

        if self.store.contains(name)? {
            return Err(LambdaServiceError::ResourceConflict {
                message: format!("Function already exist: {name}"),
            });
        }

        let now = now_iso8601();
        let revision_id = uuid::Uuid::new_v4().to_string();
        let arn = function_arn(&self.config.default_region, &self.config.account_id, name);

        // Validate the code source (mutual exclusion, completeness, bounds)
        // before any business logic touches it.
        let code_source = CodeSource {
            zip_file_b64: input.code.zip_file.as_deref(),
            s3_bucket: input.code.s3_bucket.as_deref(),
            s3_key: input.code.s3_key.as_deref(),
            s3_object_version: input.code.s3_object_version.as_deref(),
            image_uri: input.code.image_uri.as_deref(),
        };
        validate_code_source(&code_source)?;

        // Validate code is provided for the package type.
        let package_type = input
            .package_type
            .clone()
            .unwrap_or_else(|| "Zip".to_owned());

        if package_type == "Zip"
            && code_source.zip_file_b64.is_none()
            && code_source.s3_bucket.is_none()
        {
            return Err(LambdaServiceError::InvalidParameter {
                message: "Code is required for Zip package type. Provide ZipFile or S3Bucket."
                    .to_owned(),
            });
        }
        if package_type == "Image" && code_source.image_uri.is_none() {
            return Err(LambdaServiceError::InvalidParameter {
                message: "ImageUri is required for Image package type.".to_owned(),
            });
        }

        // Validate runtime/handler for Zip packages.
        if package_type == "Zip" {
            if input.runtime.is_none() {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Runtime is required for Zip package type.".to_owned(),
                });
            }
            if input.handler.is_none() {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Handler is required for Zip package type.".to_owned(),
                });
            }
        }

        validate_image_publication(&package_type, input.publish.unwrap_or(false))?;
        let architecture = validate_create_settings(&input)?;
        if package_type == "Zip" {
            self.validate_docker_zip_settings(
                input.runtime.as_deref(),
                input.handler.as_deref(),
                architecture,
            )?;
        }
        let processed = self.process_code(name, "$LATEST", code_source).await?;
        self.validate_docker_zip_candidate(&processed, architecture)
            .await?;
        let (code_sha256, code_size, zip_bytes, code_path, image_uri) = processed.parts();

        let timeout = input.timeout.unwrap_or(3);
        let memory_size = input.memory_size.unwrap_or(128);
        let architectures = input
            .architectures
            .clone()
            .unwrap_or_else(|| vec!["x86_64".to_owned()]);
        let ephemeral_storage_size = input.ephemeral_storage.as_ref().map_or(512, |e| e.size);
        let env_vars = input
            .environment
            .as_ref()
            .and_then(|e| e.variables.clone())
            .unwrap_or_default();

        let version_record = VersionRecord {
            version: "$LATEST".to_owned(),
            runtime: input.runtime.clone(),
            handler: input.handler.clone(),
            role: input.role.clone(),
            description: input.description.clone().unwrap_or_default(),
            timeout,
            memory_size,
            environment: env_vars,
            package_type: package_type.clone(),
            code_path,
            image_uri,
            image: ImageArtifact::Unresolved,
            zip_bytes,
            deployment: DeploymentState::Ready,
            last_modified: now.clone(),
            architectures,
            ephemeral_storage_size,
            code_sha256,
            code_size,
            revision_id,
            layers: input.layers.clone().unwrap_or_default(),
            vpc_config: input.vpc_config.clone(),
            dead_letter_config: input.dead_letter_config.clone(),
            tracing_config: input.tracing_config.clone(),
            image_config: input.image_config.clone(),
            logging_config: input.logging_config.clone(),
            snap_start: input.snap_start.clone(),
        };

        let record = FunctionRecord {
            resource_id: FunctionResourceId::new(),
            name: name.clone(),
            arn: arn.clone(),
            latest: version_record,
            versions: std::collections::BTreeMap::new(),
            next_version: 1,
            aliases: HashMap::new(),
            policy: PolicyDocument::default(),
            tags: input.tags.clone().unwrap_or_default(),
            code_signing_config_arn: input.code_signing_config_arn.clone(),
            url_config: None,
            alias_url_configs: BTreeMap::new(),
            reserved_concurrent_executions: None,
            event_invoke_configs: HashMap::new(),
            created_at: now,
        };

        if package_type == "Image" {
            let accepted = self.create_image_deployment(record)?;
            return Ok(self.build_function_configuration(&accepted, &accepted.latest));
        }
        let should_publish = input.publish.unwrap_or(false);
        self.validate_docker_zip_settings(
            record.latest.runtime.as_deref(),
            record.latest.handler.as_deref(),
            architecture,
        )?;
        self.store.insert(record)?;
        processed.commit();

        // If publish=true, publish version 1 immediately.
        let config = if should_publish {
            let publish_input = crate::provider::PublishVersionInput::default();
            self.publish_version(name, &publish_input)?
        } else {
            let record = self.get_record(name)?;
            self.build_function_configuration(&record, &record.latest)
        };

        info!(function_name = %name, "created Lambda function");
        Ok(config)
    }

    /// Get function information including configuration, code location, and tags.
    ///
    /// # Errors
    ///
    /// Rejects malformed function references or qualifiers, and missing functions, versions or
    /// aliases.
    pub fn get_function(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
    ) -> Result<GetFunctionOutput, LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let qualifier = qualifier.or(ref_qualifier.as_deref());
        if let Some(q) = qualifier {
            crate::resolver::Qualifier::parse(q)?;
        }

        let record = self.get_record(&name)?;
        let version = resolve_version(&record, qualifier)?;
        let config = self.build_function_configuration(&record, version);

        let is_image = version.package_type == "Image";
        let code_location = FunctionCodeLocation {
            repository_type: Some(if is_image { "ECR" } else { "S3" }.into()),
            location: (!is_image).then(|| format!(
                "https://awslambda-{region}-tasks.s3.{region}.amazonaws.com/snapshots/{account}/{name}",
                region = self.config.default_region,
                account = self.config.account_id,
            )),
            image_uri: version.image_uri.clone(),
            resolved_image_uri: version.image.resolved().map(crate::artifact::ResolvedImage::resolved_uri),
        };

        let tags = if record.tags.is_empty() {
            None
        } else {
            Some(record.tags.clone())
        };

        Ok(GetFunctionOutput {
            configuration: Some(config),
            code: Some(code_location),
            tags,
        })
    }

    /// Get function configuration only.
    ///
    /// # Errors
    ///
    /// Rejects malformed function references or qualifiers, and missing functions, versions or
    /// aliases.
    pub fn get_function_configuration(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
    ) -> Result<FunctionConfiguration, LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let qualifier = qualifier.or(ref_qualifier.as_deref());
        if let Some(q) = qualifier {
            crate::resolver::Qualifier::parse(q)?;
        }

        let record = self.get_record(&name)?;
        let version = resolve_version(&record, qualifier)?;
        Ok(self.build_function_configuration(&record, version))
    }

    /// Get the code signing config association for a function.
    ///
    /// # Errors
    ///
    /// Rejects malformed function references and missing functions.
    pub fn get_function_code_signing_config(
        &self,
        function_ref: &str,
    ) -> Result<GetFunctionCodeSigningConfigOutput, LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;
        let record = self.get_record(&name)?;

        Ok(GetFunctionCodeSigningConfigOutput {
            function_name: function_ref.to_owned(),
            code_signing_config_arn: record.code_signing_config_arn.unwrap_or_default(),
        })
    }

    /// Update function code.
    ///
    /// # Errors
    ///
    /// Rejects invalid or immutable references, incompatible code sources/settings, stale
    /// revisions, in-progress deployments or unavailable/exhausted image preparation. ZIP/S3
    /// staging and validation failures propagate; `DryRun` preserves metadata and performs no
    /// deployment effects.
    pub async fn update_function_code(
        &self,
        function_ref: &str,
        input: UpdateFunctionCodeInput,
    ) -> Result<FunctionConfiguration, LambdaServiceError> {
        self.update_code(function_ref, input, None).await
    }

    pub(crate) async fn update_function_code_parsed(
        &self,
        function_ref: &str,
        input: UpdateFunctionCodeInput,
        permit: SemaphorePermit<'static>,
    ) -> Result<FunctionConfiguration, LambdaServiceError> {
        self.update_code(function_ref, input, Some(permit)).await
    }

    async fn update_code(
        &self,
        function_ref: &str,
        mut input: UpdateFunctionCodeInput,
        mut admitted: Option<SemaphorePermit<'static>>,
    ) -> Result<FunctionConfiguration, LambdaServiceError> {
        let code_source = CodeSource {
            zip_file_b64: input.zip_file.as_deref(),
            s3_bucket: input.s3_bucket.as_deref(),
            s3_key: input.s3_key.as_deref(),
            s3_object_version: input.s3_object_version.as_deref(),
            image_uri: input.image_uri.as_deref(),
        };
        validate_code_source(&code_source)?;

        let name = mutable_function_name(function_ref)?;
        let should_publish = input.publish.unwrap_or(false);
        let before = self.get_record(&name)?;
        let architecture = validate_code_update(&before, &input, code_source)?;

        if input.dry_run.unwrap_or(false) {
            if let Some(reference) = code_source.image_uri {
                reference
                    .parse::<ImageReference>()
                    .map_err(|_| invalid_parameter("Invalid ImageUri"))?;
            }
            let _inline_permit = if let Some(encoded) = input.zip_file.take() {
                Some(crate::deployment_input::validate_inline(encoded, admitted.take()).await?)
            } else {
                None
            };
            let current = self.get_record(&name)?;
            check_revision(input.revision_id.as_deref(), &current.latest.revision_id)?;
            check_staged_revision(&current, &before)?;
            current.latest.deployment.ensure_mutable()?;
            return Ok(self.build_function_configuration(&current, &current.latest));
        }

        if before.latest.package_type == "Image" {
            let reference = code_source
                .image_uri
                .ok_or_else(|| invalid_parameter("ImageUri is required"))?
                .parse()
                .map_err(|_| invalid_parameter("Invalid ImageUri"))?;
            return self.update_image_deployment(
                &before,
                reference,
                architecture,
                input.revision_id.as_deref(),
            );
        }
        if before.latest.package_type == "Zip" {
            self.validate_docker_zip_settings(
                before.latest.runtime.as_deref(),
                before.latest.handler.as_deref(),
                architecture,
            )?;
        }
        let processed = self.process_code(&name, "$LATEST", code_source).await?;
        self.validate_docker_zip_candidate(&processed, architecture)
            .await?;
        let (code_sha256, code_size, zip_bytes, code_path, image_uri) = processed.parts();

        let config = self.store.try_update_if_revision(&name, None, |record| {
            check_revision(input.revision_id.as_deref(), &record.latest.revision_id)?;
            check_staged_revision(record, &before)?;
            record.latest.deployment.ensure_mutable()?;
            self.validate_docker_zip_settings(
                record.latest.runtime.as_deref(),
                record.latest.handler.as_deref(),
                architecture,
            )?;
            let now = now_iso8601();
            record.latest.code_sha256 = code_sha256;
            record.latest.code_size = code_size;
            record.latest.zip_bytes = zip_bytes;
            record.latest.code_path = code_path;
            record.latest.image_uri = image_uri;
            record.latest.image = ImageArtifact::Unresolved;
            record.latest.last_modified = now;
            record.latest.revision_id = uuid::Uuid::new_v4().to_string();

            if let Some(archs) = input.architectures.clone() {
                record.latest.architectures = archs;
            }
            record.latest.deployment = DeploymentState::Ready;
            let configuration = if should_publish {
                let number = record.next_version;
                record.next_version = number.saturating_add(1);
                let mut published = record.latest.clone();
                published.version = number.to_string();
                let configuration = self.build_function_configuration(record, &published);
                record.versions.insert(number, published);
                configuration
            } else {
                self.build_function_configuration(record, &record.latest)
            };
            Ok(configuration)
        })?;

        processed.commit();
        info!(function_name = %name, "updated Lambda function code");
        Ok(config)
    }

    /// Update function configuration (handler, runtime, env vars, etc.).
    ///
    /// # Errors
    ///
    /// Rejects invalid or immutable references/settings, stale revisions, in-progress deployments,
    /// missing functions or changes that violate the stored execution configuration.
    pub fn update_function_configuration(
        &self,
        function_ref: &str,
        input: &UpdateFunctionConfigurationInput,
    ) -> Result<FunctionConfiguration, LambdaServiceError> {
        let name = mutable_function_name(function_ref)?;

        validate_configuration_update(input)?;

        let before = self.get_record(&name)?;
        check_revision(input.revision_id.as_deref(), &before.latest.revision_id)?;
        let config = self.store.try_update_if_revision(&name, None, |record| {
            check_revision(input.revision_id.as_deref(), &record.latest.revision_id)?;
            check_staged_revision(record, &before)?;
            record.latest.deployment.ensure_mutable()?;
            let now = now_iso8601();

            if let Some(runtime) = &input.runtime {
                record.latest.runtime = Some(runtime.clone());
            }
            if let Some(role) = &input.role {
                record.latest.role.clone_from(role);
            }
            if let Some(handler) = &input.handler {
                record.latest.handler = Some(handler.clone());
            }
            if let Some(description) = &input.description {
                record.latest.description.clone_from(description);
            }
            if let Some(timeout) = input.timeout {
                record.latest.timeout = timeout;
            }
            if let Some(memory_size) = input.memory_size {
                record.latest.memory_size = memory_size;
            }
            if let Some(env) = &input.environment {
                record.latest.environment = env.variables.clone().unwrap_or_default();
            }
            if let Some(layers) = &input.layers {
                record.latest.layers.clone_from(layers);
            }
            if let Some(ephemeral) = &input.ephemeral_storage {
                record.latest.ephemeral_storage_size = ephemeral.size;
            }
            if let Some(vpc) = &input.vpc_config {
                record.latest.vpc_config = Some(vpc.clone());
            }
            if let Some(dlc) = &input.dead_letter_config {
                record.latest.dead_letter_config = Some(dlc.clone());
            }
            if let Some(tc) = &input.tracing_config {
                record.latest.tracing_config = Some(tc.clone());
            }
            if let Some(ic) = &input.image_config {
                record.latest.image_config = Some(ic.clone());
            }
            if let Some(lc) = &input.logging_config {
                record.latest.logging_config = Some(lc.clone());
            }
            if let Some(ss) = &input.snap_start {
                record.latest.snap_start = Some(ss.clone());
            }

            record.latest.last_modified = now;
            record.latest.revision_id = uuid::Uuid::new_v4().to_string();

            if matches!(record.latest.deployment, DeploymentState::UpdateFailed(_)) {
                record.latest.deployment = DeploymentState::Ready;
            }
            if let Some(image) = record.latest.image.resolved() {
                image
                    .metadata()
                    .execution
                    .plan(record.latest.image_config.as_ref())
                    .map_err(|_| {
                        invalid_parameter("Invalid effective image entry configuration")
                    })?;
            }
            if record.latest.package_type == "Zip"
                && self.config.executor == ExecutorBackend::Docker
            {
                let architecture = validate_execution_settings(&record.latest)?;
                self.validate_docker_zip_settings(
                    record.latest.runtime.as_deref(),
                    record.latest.handler.as_deref(),
                    architecture,
                )?;
            }
            Ok(self.build_function_configuration(record, &record.latest))
        })?;

        info!(function_name = %name, "updated Lambda function configuration");
        Ok(config)
    }

    /// Delete a function.
    ///
    /// # Errors
    ///
    /// Rejects malformed references, nonnumeric deletion qualifiers, missing functions/versions,
    /// or artifact-root preflight failures. Final cleanup revalidates the root and can fail
    /// after metadata removal if the root changes or filesystem inspection fails.
    pub async fn delete_function(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
    ) -> Result<(), LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let qualifier = qualifier.or(ref_qualifier.as_deref());
        if let Some(q) = qualifier {
            crate::resolver::Qualifier::parse(q)?;
        }

        self.store.validate_root().await?;
        if let Some(q) = qualifier {
            let version_num = q.parse::<u64>().map_err(|_| {
                invalid_parameter("DeleteFunction qualifier must be a published numeric version")
            })?;
            let removed = self
                .store
                .update(&name, |record| record.versions.remove(&version_num))?;
            if removed.is_none() {
                return Err(LambdaServiceError::VersionNotFound {
                    function_name: name,
                    version: q.into(),
                });
            }
            return Ok(());
        }

        // Validate storage before changing metadata.
        self.store.validate_root().await?;
        // Delete the entire function.
        if self.store.remove(&name)?.is_none() {
            return Err(LambdaServiceError::FunctionNotFound { name: name.clone() });
        }

        // Clean up code directory.
        self.store.cleanup_code(&name).await?;

        info!(function_name = %name, "deleted Lambda function");
        Ok(())
    }

    /// List all functions with optional pagination.
    #[must_use]
    pub fn list_functions(
        &self,
        marker: Option<&str>,
        max_items: Option<usize>,
    ) -> ListFunctionsOutput {
        let all = self.store.list();
        let max = max_items.unwrap_or(50).min(10_000);

        // Find start position based on marker (function name).
        let start = marker
            .and_then(|m| all.iter().position(|r| r.name.as_str() > m))
            .unwrap_or(0);

        let page: Vec<FunctionConfiguration> = all
            .iter()
            .skip(start)
            .take(max)
            .map(|r| self.build_function_configuration(r, &r.latest))
            .collect();

        let next_marker = if start + max < all.len() {
            page.last().and_then(|c| c.function_name.clone())
        } else {
            None
        };

        ListFunctionsOutput {
            functions: Some(page),
            next_marker,
        }
    }

    // ---------------------------------------------------------------
    // Phase 0: Invoke
    // ---------------------------------------------------------------

    /// Invoke a function through shared admission and supervised execution.
    ///
    /// # Errors
    /// Rejects invalid payload/reference, missing resources, unavailable execution,
    /// exhausted capacity and mapped backend errors. `DryRun` starts no runtime.
    pub async fn invoke(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
        payload: &[u8],
        invocation_type: InvokeKind,
    ) -> Result<InvokeOutcome, LambdaServiceError> {
        self.invoke_with_logs(function_ref, qualifier, payload, invocation_type, false)
            .await
    }

    /// Invoke through shared admission with an optional synchronous log tail.
    ///
    /// Event and `DryRun` calls never capture response logs. The HTTP adapter passes
    /// only its already-validated `LogType` choice; internal adapters default to None.
    ///
    /// Returns `true` if `function_ref` (or the process environment) has a hot-reload
    /// dev bridge endpoint configured (`RUSTACK_DEV_ENDPOINT` / `RUSTACK_LAMBDA_HOT_RELOAD_URL`).
    #[must_use]
    pub fn has_hot_reload_endpoint(&self, function_ref: &str) -> bool {
        if std::env::var("RUSTACK_LAMBDA_HOT_RELOAD_URL").is_ok_and(|s| !s.is_empty()) {
            return true;
        }
        self.resolve_invocation(function_ref, None)
            .is_ok_and(|(rec, _)| {
                rec.latest
                    .environment
                    .get("RUSTACK_DEV_ENDPOINT")
                    .is_some_and(|s| !s.is_empty())
            })
    }

    /// # Errors
    /// Returns the same validation, admission and backend errors as `invoke`.
    ///
    /// ```no_run
    /// # async fn call(provider: &rustack_lambda_core::provider::RustackLambda) {
    /// use rustack_lambda_core::provider::InvokeKind;
    /// let result = provider.invoke_with_logs("worker", None, b"{}", InvokeKind::RequestResponse, true).await;
    /// # }
    /// ```
    #[allow(clippy::too_many_lines)]
    pub async fn invoke_with_logs(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
        payload: &[u8],
        invocation_type: InvokeKind,
        capture_logs: bool,
    ) -> Result<InvokeOutcome, LambdaServiceError> {
        validate_invoke_payload(
            payload,
            if invocation_type == InvokeKind::Event {
                if rustack_core::settings::is_strict_aws() {
                    256 * 1024
                } else {
                    1024 * 1024
                }
            } else {
                MAX_SYNC_PAYLOAD
            },
        )?;
        let (record, qualifier) = self.resolve_invocation(function_ref, qualifier)?;
        let draw = {
            static ALIAS_ROUTE_SEQ: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let seq = ALIAS_ROUTE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Low-discrepancy golden-ratio sequence evenly fills [0, 1) across small batches.
            let frac = seq.wrapping_mul(618_033_989) % 1_000_000_000;
            #[allow(clippy::cast_precision_loss)]
            {
                (frac as f64) / 1_000_000_000.0
            }
        };
        let resolved_version = resolve_version_weighted(&record, qualifier.as_deref(), draw)?;
        let executed_version = resolved_version.version.clone();
        if invocation_type == InvokeKind::DryRun {
            return Ok(InvokeOutcome::DryRun);
        }
        // Hot-reload dev bridge: if the function declares `RUSTACK_DEV_ENDPOINT`
        // or the process sets `RUSTACK_LAMBDA_HOT_RELOAD_URL`, forward the invoke
        // JSON directly over HTTP/1.1 to the developer's local process (0ms rebuild).
        if let Some(hot_url) = resolved_version
            .environment
            .get("RUSTACK_DEV_ENDPOINT")
            .cloned()
            .or_else(|| {
                record
                    .latest
                    .environment
                    .get("RUSTACK_DEV_ENDPOINT")
                    .cloned()
            })
            .or_else(|| {
                std::env::var("RUSTACK_LAMBDA_HOT_RELOAD_URL")
                    .ok()
                    .filter(|s| !s.is_empty())
            })
        {
            return self
                .invoke_hot_reload(
                    &record,
                    &executed_version,
                    &hot_url,
                    payload,
                    invocation_type,
                )
                .await;
        }
        let wants_logs = capture_logs || self.log_sink.is_some();
        let effective_qualifier = if executed_version == "$LATEST" {
            qualifier.as_deref()
        } else {
            Some(executed_version.as_str())
        };
        let handle = self
            .admit_invocation(
                &record,
                effective_qualifier,
                payload,
                invocation_type == InvokeKind::Event,
                None,
                wants_logs,
            )
            .await?;
        if invocation_type == InvokeKind::Event {
            let request_id = handle.id().to_string();
            let qual_key = qualifier.as_deref().unwrap_or("$LATEST");
            let dest_config = record
                .event_invoke_configs
                .get(qual_key)
                .or_else(|| record.event_invoke_configs.get("$LATEST"))
                .and_then(|c| c.destination_config.clone());
            let on_success_arn = dest_config
                .as_ref()
                .and_then(|d| d.on_success.as_ref())
                .and_then(|d| d.destination.clone());
            let on_failure_arn = dest_config
                .as_ref()
                .and_then(|d| d.on_failure.as_ref())
                .and_then(|d| d.destination.clone())
                .or_else(|| {
                    record
                        .latest
                        .dead_letter_config
                        .as_ref()
                        .and_then(|d| d.target_arn.clone())
                });
            let has_dest = self.async_dest_sink.is_some()
                && (on_success_arn.is_some() || on_failure_arn.is_some());
            if has_dest || self.log_sink.is_some() {
                let log_sink = self.log_sink.clone();
                let dest_sink = self.async_dest_sink.clone();
                let fn_name = record.name.clone();
                let fn_arn = record.arn.clone();
                let req_id_bg = request_id.clone();
                let req_payload_val: serde_json::Value = serde_json::from_slice(payload)
                    .unwrap_or_else(|_| {
                        serde_json::Value::String(String::from_utf8_lossy(payload).into_owned())
                    });
                tokio::spawn(async move {
                    let result = handle.wait().await;
                    match result {
                        Ok(outcome) => {
                            if let (Some(sink), Some(log_out)) =
                                (log_sink.as_ref(), outcome.log_tail.as_deref())
                                && !log_out.is_empty()
                            {
                                sink.emit_log(&fn_name, &req_id_bg, log_out);
                            }
                            if let Some(sink) = dest_sink.as_ref() {
                                let is_err = outcome.function_error.is_some();
                                let target = if is_err {
                                    on_failure_arn.as_deref()
                                } else {
                                    on_success_arn.as_deref()
                                };
                                if let Some(arn) = target {
                                    let resp_val: serde_json::Value = serde_json::from_slice(
                                        &outcome.payload,
                                    )
                                    .unwrap_or_else(|_| {
                                        serde_json::Value::String(
                                            String::from_utf8_lossy(&outcome.payload).into_owned(),
                                        )
                                    });
                                    let envelope = serde_json::json!({
                                        "version": "1.0",
                                        "timestamp": rustack_core::clock::global()
                                            .now_utc()
                                            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                                            .to_string(),
                                        "requestContext": {
                                            "requestId": req_id_bg,
                                            "functionArn": fn_arn,
                                            "condition": if is_err { "RetriesExhausted" } else { "Success" },
                                            "approximateInvokeCount": 1,
                                        },
                                        "requestPayload": req_payload_val,
                                        "responseContext": {
                                            "statusCode": 200,
                                            "executedVersion": outcome.executed_version,
                                            "functionError": outcome.function_error,
                                        },
                                        "responsePayload": resp_val,
                                    })
                                    .to_string();
                                    if let Err(err) = sink.deliver(arn, &envelope).await {
                                        tracing::warn!(
                                            destination = %arn,
                                            error = %err,
                                            "Lambda async destination delivery failed"
                                        );
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            if let (Some(sink), Some(arn)) =
                                (dest_sink.as_ref(), on_failure_arn.as_deref())
                            {
                                let envelope = serde_json::json!({
                                    "version": "1.0",
                                    "timestamp": rustack_core::clock::global()
                                        .now_utc()
                                        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                                        .to_string(),
                                    "requestContext": {
                                        "requestId": req_id_bg,
                                        "functionArn": fn_arn,
                                        "condition": "RetriesExhausted",
                                        "approximateInvokeCount": 1,
                                    },
                                    "requestPayload": req_payload_val,
                                    "responseContext": {
                                        "statusCode": 500,
                                        "executedVersion": "$LATEST",
                                        "functionError": "Unhandled",
                                    },
                                    "responsePayload": {
                                        "errorMessage": err.to_string(),
                                    },
                                })
                                .to_string();
                                if let Err(derr) = sink.deliver(arn, &envelope).await {
                                    tracing::warn!(
                                        destination = %arn,
                                        error = %derr,
                                        "Lambda async failure destination delivery failed"
                                    );
                                }
                            }
                        }
                    }
                });
            } else {
                handle.detach();
            }
            return Ok(InvokeOutcome::Async { request_id });
        }
        let req_id = handle.id().to_string();
        let mut outcome = handle.wait().await.map_err(LambdaServiceError::from)?;
        if let (Some(sink), Some(log_out)) = (self.log_sink.as_ref(), outcome.log_tail.as_deref())
            && !log_out.is_empty()
        {
            sink.emit_log(&record.name, &req_id, log_out);
        }
        if !capture_logs {
            outcome.log_tail = None;
        }
        Ok(InvokeOutcome::Sync(outcome))
    }

    #[allow(clippy::too_many_lines)]
    async fn invoke_hot_reload(
        &self,
        record: &FunctionRecord,
        executed_version: &str,
        base_url: &str,
        payload: &[u8],
        invocation_type: InvokeKind,
    ) -> Result<InvokeOutcome, LambdaServiceError> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let req_id_outer = request_id.clone();
        let request_id_return = request_id.clone();
        let uri: http::Uri =
            base_url
                .parse()
                .map_err(|e| LambdaServiceError::InvalidParameter {
                    message: format!("Invalid hot-reload endpoint URL '{base_url}': {e}"),
                })?;
        let host = uri
            .host()
            .ok_or_else(|| LambdaServiceError::InvalidParameter {
                message: format!("Hot-reload URL missing host: {base_url}"),
            })?
            .to_owned();
        let port = uri.port_u16().unwrap_or(80);
        let req_path = match uri.path_and_query().map(http::uri::PathAndQuery::as_str) {
            Some("/" | "") | None => {
                format!("/2015-03-31/functions/{}/invocations", record.name)
            }
            Some(custom) => custom.to_owned(),
        };
        let fn_name = record.name.clone();
        let exec_ver_hdr = executed_version.to_owned();
        let exec_ver_out = executed_version.to_owned();
        let payload_bytes = Bytes::copy_from_slice(payload);
        let timeout_secs = u64::from(record.latest.timeout.max(1));

        let send_fut = async move {
            let stream = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::TcpStream::connect((host.as_str(), port)),
            )
            .await
            .map_err(|_| LambdaServiceError::Internal {
                message: format!("Hot-reload endpoint {host}:{port} connect timeout"),
            })?
            .map_err(|e| LambdaServiceError::Internal {
                message: format!("Hot-reload endpoint {host}:{port} connect failed: {e}"),
            })?;
            let (mut sender, conn) =
                hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                    .await
                    .map_err(|e| LambdaServiceError::Internal {
                        message: format!("Hot-reload HTTP handshake failed: {e}"),
                    })?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let host_hdr = if port == 80 {
                host
            } else {
                format!("{host}:{port}")
            };
            let req = http::Request::builder()
                .method("POST")
                .uri(&req_path)
                .header("host", host_hdr)
                .header("content-type", "application/json")
                .header("x-rustack-function-name", &fn_name)
                .header("x-rustack-executed-version", &exec_ver_hdr)
                .header("x-rustack-request-id", &request_id)
                .body(http_body_util::Full::new(payload_bytes))
                .map_err(|e| LambdaServiceError::Internal {
                    message: format!("Hot-reload request build failed: {e}"),
                })?;
            let resp =
                tokio::time::timeout(Duration::from_secs(timeout_secs), sender.send_request(req))
                    .await
                    .map_err(|_| LambdaServiceError::Internal {
                        message: "Hot-reload invocation timed out".to_owned(),
                    })?
                    .map_err(|e| LambdaServiceError::Internal {
                        message: format!("Hot-reload request failed: {e}"),
                    })?;
            let status = resp.status().as_u16();
            let function_error = resp
                .headers()
                .get("x-amz-function-error")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
                .or_else(|| (status >= 400).then(|| "Unhandled".to_owned()));
            let body = http_body_util::BodyExt::collect(resp.into_body())
                .await
                .map_err(|e| LambdaServiceError::Internal {
                    message: format!("Hot-reload body read failed: {e}"),
                })?
                .to_bytes();
            Ok::<crate::executor::InvokeResponse, LambdaServiceError>(
                crate::executor::InvokeResponse {
                    status: 200,
                    payload: body,
                    function_error,
                    log_tail: None,
                    executed_version: exec_ver_out,
                },
            )
        };

        let fn_name_for_log = record.name.clone();
        let fn_arn = record.arn.clone();
        let log_sink = self.log_sink.clone();
        let dest_sink = self.async_dest_sink.clone();
        let req_payload_val: serde_json::Value =
            serde_json::from_slice(payload).unwrap_or_else(|_| {
                serde_json::Value::String(String::from_utf8_lossy(payload).into_owned())
            });

        let dest_config = record
            .event_invoke_configs
            .get("$LATEST")
            .and_then(|c| c.destination_config.clone());
        let on_success_arn = dest_config
            .as_ref()
            .and_then(|d| d.on_success.as_ref())
            .and_then(|d| d.destination.clone());
        let on_failure_arn = dest_config
            .as_ref()
            .and_then(|d| d.on_failure.as_ref())
            .and_then(|d| d.destination.clone())
            .or_else(|| {
                record
                    .latest
                    .dead_letter_config
                    .as_ref()
                    .and_then(|d| d.target_arn.clone())
            });

        if invocation_type == InvokeKind::Event {
            tokio::spawn(async move {
                let res = send_fut.await;
                if let Some(sink) = log_sink.as_ref() {
                    let status_line = match &res {
                        Ok(o) if o.function_error.is_none() => "OK",
                        _ => "ERROR",
                    };
                    sink.emit_log(
                        &fn_name_for_log,
                        &req_id_outer,
                        &format!(
                            "START RequestId: {req_id_outer}\nREPORT RequestId: {req_id_outer} \
                             Status: {status_line}"
                        ),
                    );
                }
                if let Some(sink) = dest_sink.as_ref() {
                    match res {
                        Ok(outcome) => {
                            let is_err = outcome.function_error.is_some();
                            let target = if is_err {
                                on_failure_arn.as_deref()
                            } else {
                                on_success_arn.as_deref()
                            };
                            if let Some(arn) = target {
                                let resp_val: serde_json::Value =
                                    serde_json::from_slice(&outcome.payload).unwrap_or_else(|_| {
                                        serde_json::Value::String(
                                            String::from_utf8_lossy(&outcome.payload).into_owned(),
                                        )
                                    });
                                let envelope = serde_json::json!({
                                    "version": "1.0",
                                    "timestamp": rustack_core::clock::global()
                                        .now_utc()
                                        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                                        .to_string(),
                                    "requestContext": {
                                        "requestId": req_id_outer,
                                        "functionArn": fn_arn,
                                        "condition": if is_err { "RetriesExhausted" } else { "Success" },
                                        "approximateInvokeCount": 1,
                                    },
                                    "requestPayload": req_payload_val,
                                    "responseContext": {
                                        "statusCode": 200,
                                        "executedVersion": outcome.executed_version,
                                        "functionError": outcome.function_error,
                                    },
                                    "responsePayload": resp_val,
                                })
                                .to_string();
                                if let Err(err) = sink.deliver(arn, &envelope).await {
                                    tracing::warn!(
                                        destination = %arn,
                                        error = %err,
                                        "Hot-reload Lambda async destination delivery failed"
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            if let Some(arn) = on_failure_arn.as_deref() {
                                let envelope = serde_json::json!({
                                    "version": "1.0",
                                    "timestamp": rustack_core::clock::global()
                                        .now_utc()
                                        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                                        .to_string(),
                                    "requestContext": {
                                        "requestId": req_id_outer,
                                        "functionArn": fn_arn,
                                        "condition": "RetriesExhausted",
                                        "approximateInvokeCount": 1,
                                    },
                                    "requestPayload": req_payload_val,
                                    "responseContext": {
                                        "statusCode": 500,
                                        "executedVersion": "$LATEST",
                                        "functionError": "Unhandled",
                                    },
                                    "responsePayload": {
                                        "errorMessage": err.to_string(),
                                    },
                                })
                                .to_string();
                                if let Err(derr) = sink.deliver(arn, &envelope).await {
                                    tracing::warn!(
                                        destination = %arn,
                                        error = %derr,
                                        "Hot-reload Lambda async failure destination delivery failed"
                                    );
                                }
                            }
                        }
                    }
                }
            });
            return Ok(InvokeOutcome::Async {
                request_id: request_id_return,
            });
        }

        let response = send_fut.await?;
        if let Some(sink) = log_sink.as_ref() {
            let status_line = if response.function_error.is_none() {
                "OK"
            } else {
                "ERROR"
            };
            sink.emit_log(
                &fn_name_for_log,
                &req_id_outer,
                &format!(
                    "START RequestId: {req_id_outer}\nREPORT RequestId: {req_id_outer} Status: \
                     {status_line}"
                ),
            );
        }
        Ok(InvokeOutcome::Sync(response))
    }

    /// Admit a cancellable synchronous invocation for an internal service adapter.
    ///
    /// Shares version resolution, validation and quotas with ordinary HTTP Invoke.
    /// The optional absolute deadline bounds capture, queueing and cold start.
    ///
    /// # Errors
    /// Rejects invalid input, missing resources, capture timeout, unavailable backend
    /// or exhausted admission/execution capacity. Runtime outcomes use the handle.
    ///
    /// ```no_run
    /// # async fn invoke(provider: &rustack_lambda_core::provider::RustackLambda)
    /// # -> Result<(), Box<dyn std::error::Error>> {
    /// let handle = provider.start_invocation("worker", None, b"{}", None).await?;
    /// let result = handle.wait().await?;
    /// # Ok(()) }
    /// ```
    pub async fn start_invocation(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
        payload: &[u8],
        deadline: Option<Instant>,
    ) -> Result<InvocationHandle, LambdaServiceError> {
        validate_invoke_payload(payload, MAX_SYNC_PAYLOAD)?;
        let (record, qualifier) = self.resolve_invocation(function_ref, qualifier)?;
        self.admit_invocation(
            &record,
            qualifier.as_deref(),
            payload,
            false,
            deadline,
            false,
        )
        .await
    }

    /// Capture and queue an invocation, returning ownership before admission waits.
    ///
    /// An error means no call was queued. After success, retain the submission or
    /// its handle through cleanup even if `admitted()` fails or the caller stops.
    /// External cancellation is checked across capture, queueing and execution.
    ///
    /// # Errors
    /// Rejects invalid input/scope/revision, capture failure, cancellation or full queue.
    ///
    /// ```no_run
    /// # async fn begin(provider:&rustack_lambda_core::provider::RustackLambda,signal:tokio::sync::watch::Receiver<bool>) -> Result<(),Box<dyn std::error::Error>> {
    /// let mut submission=provider.start_invocation_owned("worker",None,b"{}",None,signal).await?;
    /// let admitted=submission.admitted().await;
    /// let handle=submission.into_handle();
    /// # Ok(()) }
    /// ```
    pub async fn start_invocation_owned(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
        payload: &[u8],
        deadline: Option<Instant>,
        cancellation: watch::Receiver<bool>,
    ) -> Result<InvocationSubmission, LambdaServiceError> {
        validate_invoke_payload(payload, MAX_SYNC_PAYLOAD)?;
        check_external_cancellation(Some(&cancellation))?;
        let (record, qualifier) = self.resolve_invocation(function_ref, qualifier)?;
        self.prepare_invocation(
            &record,
            qualifier.as_deref(),
            payload,
            InvocationOptions {
                asynchronous: false,
                deadline,
                capture_logs: false,
                cancellation: Some(cancellation),
            },
        )
        .await
    }

    fn resolve_invocation(
        &self,
        reference: &str,
        qualifier: Option<&str>,
    ) -> Result<(FunctionRecord, Option<String>), LambdaServiceError> {
        if reference
            .split_once(':')
            .is_some_and(|(account, resource)| {
                account.len() == 12
                    && account.bytes().all(|b| b.is_ascii_digit())
                    && resource.starts_with("function:")
                    && account != self.config.account_id
            })
        {
            return Err(invalid_parameter(
                "Invocation partial ARN does not match this Lambda scope",
            ));
        }
        let (name, embedded) = resolve_function_ref(reference)?;
        if qualifier
            .zip(embedded.as_deref())
            .is_some_and(|(explicit, embedded)| explicit != embedded)
        {
            return Err(invalid_parameter("Conflicting invocation qualifiers"));
        }
        let qualifier = qualifier.map(str::to_owned).or(embedded.clone());
        if let Some(qualifier) = &qualifier {
            crate::resolver::Qualifier::parse(qualifier)?;
        }
        let record = self.get_record(&name)?;
        if reference.starts_with("arn:") {
            let expected = embedded.as_ref().map_or_else(
                || record.arn.clone(),
                |qualifier| format!("{}:{qualifier}", record.arn),
            );
            if reference != expected {
                return Err(invalid_parameter(
                    "Invocation ARN does not match this Lambda scope",
                ));
            }
        }
        Ok((record, qualifier))
    }

    async fn admit_invocation(
        &self,
        record: &FunctionRecord,
        qualifier: Option<&str>,
        payload: &[u8],
        asynchronous: bool,
        deadline: Option<Instant>,
        capture_logs: bool,
    ) -> Result<InvocationHandle, LambdaServiceError> {
        let mut submission = self
            .prepare_invocation(
                record,
                qualifier,
                payload,
                InvocationOptions {
                    asynchronous,
                    deadline,
                    capture_logs,
                    cancellation: None,
                },
            )
            .await?;
        submission.admitted().await?;
        Ok(submission.into_handle())
    }

    async fn prepare_invocation(
        &self,
        record: &FunctionRecord,
        qualifier: Option<&str>,
        payload: &[u8],
        options: InvocationOptions,
    ) -> Result<InvocationSubmission, LambdaServiceError> {
        let InvocationOptions {
            asynchronous,
            deadline,
            capture_logs,
            cancellation,
        } = options;
        check_external_cancellation(cancellation.as_ref())?;
        let version = resolve_version(record, qualifier)?;
        let capture = self.build_invoke_request(record, version, qualifier, payload);
        let mut request = if let Some(deadline) = deadline {
            timeout_at(deadline, capture).await.map_err(|_| {
                LambdaServiceError::from(crate::executor::ExecutorError::DeadlineExceeded)
            })??
        } else {
            capture.await?
        };
        request.capture_logs = capture_logs;
        check_external_cancellation(cancellation.as_ref())?;
        self.work.submit_owned(
            Arc::clone(&self.executor),
            request,
            record.reserved_concurrent_executions,
            asynchronous,
            deadline,
            cancellation,
        )
    }

    /// Build the executor request from a resolved function/version record.
    async fn build_invoke_request(
        &self,
        record: &FunctionRecord,
        version: &VersionRecord,
        invoked_qualifier: Option<&str>,
        payload: &[u8],
    ) -> Result<InvokeRequest, LambdaServiceError> {
        let architecture = validate_execution_settings(version)?;
        if version.deployment.state() != "Active" {
            return Err(LambdaServiceError::ResourceNotReady {
                message: "Function revision is not Active".into(),
            });
        }
        let artifact = match version.package_type.as_str() {
            "Zip" => {
                let path = version
                    .code_path
                    .as_ref()
                    .ok_or_else(|| invalid_parameter("ZIP code has not been staged"))?;
                let artifact = self.store.capture_artifact(path).await?;
                if artifact.sha256() != version.code_sha256
                    || artifact.zip_bytes().len() as u64 != version.code_size
                {
                    return Err(invalid_parameter(
                        "Captured ZIP metadata does not match the revision",
                    ));
                }
                DeploymentArtifact::Zip(artifact)
            }
            "Image" => {
                let image = version.image.resolved().ok_or_else(|| {
                    LambdaServiceError::ResourceNotReady {
                        message: "Image deployment has not been resolved".into(),
                    }
                })?;
                if image.metadata().architecture != architecture
                    || version.image_uri.as_deref()
                        != Some(image.metadata().requested_reference.as_str())
                    || version.runtime.is_some()
                    || version.handler.is_some()
                {
                    return Err(invalid_parameter(
                        "Image metadata does not match the captured revision",
                    ));
                }
                image
                    .metadata()
                    .execution
                    .plan(version.image_config.as_ref())
                    .map_err(|_| {
                        invalid_parameter("Invalid effective image entry configuration")
                    })?;
                let lease = version
                    .image
                    .pinned()
                    .filter(|image| image.is_live())
                    .ok_or_else(|| LambdaServiceError::ResourceNotReady {
                        message: "Image availability has not been acquired".into(),
                    })?;
                DeploymentArtifact::Image(lease.clone())
            }
            _ => return Err(invalid_parameter("Unsupported deployment package type")),
        };
        let function_arn = invoked_qualifier.map_or_else(
            || record.arn.clone(),
            |qualifier| format!("{}:{qualifier}", record.arn),
        );
        let mut env = version.environment.clone();
        // Always make the rustack region/account visible inside the runtime so
        // SDK calls back to the same rustack instance work without extra setup.
        env.entry("AWS_REGION".to_owned())
            .or_insert_with(|| self.config.default_region.clone());
        env.entry("AWS_DEFAULT_REGION".to_owned())
            .or_insert_with(|| self.config.default_region.clone());
        let revision = ExecutionRevision::builder()
            .resource_id(record.resource_id)
            .revision_id(version.revision_id.clone())
            .image_config(version.image_config.clone())
            .ephemeral_storage_mb(version.ephemeral_storage_size)
            .function_name(record.name.clone())
            .qualifier(version.version.clone())
            .runtime(version.runtime.clone())
            .handler(version.handler.clone())
            .architecture(architecture)
            .artifact(artifact)
            .environment(env)
            .timeout(Duration::from_secs(u64::from(version.timeout)))
            .memory_mb(version.memory_size)
            .backend(self.config.executor)
            .build();
        Ok(InvokeRequest::new(
            Arc::new(revision),
            function_arn,
            Bytes::copy_from_slice(payload),
        ))
    }

    // ---------------------------------------------------------------
    // Phase 1: Versions + Aliases
    // ---------------------------------------------------------------

    /// Publish a version from `$LATEST`.
    ///
    /// # Errors
    ///
    /// Rejects malformed references, missing functions, stale revision/hash preconditions,
    /// unsuccessful deployments, unavailable image leases or invalid stored publication settings.
    pub fn publish_version(
        &self,
        function_ref: &str,
        input: &PublishVersionInput,
    ) -> Result<FunctionConfiguration, LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;

        let config = self.store.try_update_if_revision(&name, None, |record| {
            check_revision(input.revision_id.as_deref(), &record.latest.revision_id)?;
            if record.latest.deployment != DeploymentState::Ready {
                return Err(LambdaServiceError::ResourceConflict {
                    message: "Function deployment must be successful before publication".into(),
                });
            }
            if record.latest.package_type == "Image"
                && record
                    .latest
                    .image
                    .pinned()
                    .is_none_or(|image| !image.is_live())
            {
                return Err(LambdaServiceError::ResourceNotReady {
                    message: "Image availability must be acquired before publication".into(),
                });
            }
            if input
                .code_sha256
                .as_ref()
                .is_some_and(|hash| hash != &record.latest.code_sha256)
            {
                return Err(LambdaServiceError::PreconditionFailed);
            }
            let version_num = record.next_version;
            record.next_version += 1;

            let mut published = record.latest.clone();
            published.version = version_num.to_string();
            if let Some(desc) = &input.description {
                published.description.clone_from(desc);
            }
            published.revision_id = uuid::Uuid::new_v4().to_string();
            published.last_modified = now_iso8601();

            let config = self.build_function_configuration(record, &published);
            record.versions.insert(version_num, published);
            Ok(config)
        })?;

        info!(function_name = %name, "published Lambda function version");
        Ok(config)
    }

    /// List versions of a function.
    ///
    /// # Errors
    ///
    /// Rejects malformed function references and missing functions.
    pub fn list_versions_by_function(
        &self,
        function_ref: &str,
        marker: Option<&str>,
        max_items: Option<usize>,
    ) -> Result<ListVersionsOutput, LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;
        let record = self.get_record(&name)?;
        let max = max_items.unwrap_or(50).min(10_000);

        let mut versions = Vec::with_capacity(record.versions.len() + 1);
        versions.push(self.build_function_configuration(&record, &record.latest));
        for ver in record.versions.values() {
            versions.push(self.build_function_configuration(&record, ver));
        }

        // Simple marker-based pagination.
        let start = marker
            .and_then(|m| {
                versions
                    .iter()
                    .position(|v| v.version.as_deref() == Some(m))
            })
            .map_or(0, |pos| pos + 1);

        let total = versions.len();
        let page: Vec<FunctionConfiguration> = versions.into_iter().skip(start).take(max).collect();

        let next_marker = if start + page.len() < total {
            page.last().and_then(|v| v.version.clone())
        } else {
            None
        };

        Ok(ListVersionsOutput {
            versions: Some(page),
            next_marker,
        })
    }

    /// Create an alias.
    ///
    /// # Errors
    ///
    /// Rejects malformed references, missing functions, duplicate aliases, invalid target versions
    /// or targets that do not exist; invalid resulting store records also reject.
    pub fn create_alias(
        &self,
        function_ref: &str,
        input: CreateAliasInput,
    ) -> Result<AliasConfiguration, LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;

        let config = self.store.update(
            &name,
            |record| -> Result<AliasConfiguration, LambdaServiceError> {
                if record.aliases.contains_key(&input.name) {
                    return Err(LambdaServiceError::ResourceConflict {
                        message: format!("Alias already exists: {}", input.name),
                    });
                }

                // Validate target version exists.
                let target = &input.function_version;
                if target != "$LATEST" {
                    let version_num: u64 =
                        target
                            .parse()
                            .map_err(|_| LambdaServiceError::InvalidParameter {
                                message: format!("Invalid version: {target}"),
                            })?;
                    if !record.versions.contains_key(&version_num) {
                        return Err(LambdaServiceError::VersionNotFound {
                            function_name: name.clone(),
                            version: target.clone(),
                        });
                    }
                }

                let revision_id = uuid::Uuid::new_v4().to_string();
                let alias_record = AliasRecord {
                    name: input.name.clone(),
                    function_version: input.function_version.clone(),
                    description: input.description.clone().unwrap_or_default(),
                    routing_config: input
                        .routing_config
                        .as_ref()
                        .and_then(|r| r.additional_version_weights.clone()),
                    revision_id: revision_id.clone(),
                };

                let arn = alias_arn(
                    &self.config.default_region,
                    &self.config.account_id,
                    &name,
                    &input.name,
                );

                record.aliases.insert(input.name.clone(), alias_record);

                Ok(AliasConfiguration {
                    alias_arn: Some(arn),
                    name: Some(input.name),
                    function_version: Some(input.function_version),
                    description: input.description,
                    routing_config: input.routing_config,
                    revision_id: Some(revision_id),
                })
            },
        )??;

        Ok(config)
    }

    /// Get an alias.
    ///
    /// # Errors
    ///
    /// Rejects malformed references, missing functions and missing aliases.
    pub fn get_alias(
        &self,
        function_ref: &str,
        alias_name: &str,
    ) -> Result<AliasConfiguration, LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;
        let record = self.get_record(&name)?;

        let alias = record
            .aliases
            .get(alias_name)
            .ok_or(LambdaServiceError::AliasNotFound {
                function_name: name.clone(),
                alias: alias_name.to_owned(),
            })?;

        let arn = alias_arn(
            &self.config.default_region,
            &self.config.account_id,
            &name,
            alias_name,
        );

        Ok(AliasConfiguration {
            alias_arn: Some(arn),
            name: Some(alias.name.clone()),
            function_version: Some(alias.function_version.clone()),
            description: if alias.description.is_empty() {
                None
            } else {
                Some(alias.description.clone())
            },
            routing_config: alias
                .routing_config
                .as_ref()
                .map(|w| AliasRoutingConfiguration {
                    additional_version_weights: Some(w.clone()),
                }),
            revision_id: Some(alias.revision_id.clone()),
        })
    }

    /// Update an alias.
    ///
    /// # Errors
    ///
    /// Rejects malformed references, missing functions/aliases, invalid target versions
    /// or targets that do not exist; invalid resulting store records also reject.
    pub fn update_alias(
        &self,
        function_ref: &str,
        alias_name: &str,
        input: &UpdateAliasInput,
    ) -> Result<AliasConfiguration, LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;

        let config = self.store.update(
            &name,
            |record| -> Result<AliasConfiguration, LambdaServiceError> {
                let alias = record.aliases.get_mut(alias_name).ok_or(
                    LambdaServiceError::AliasNotFound {
                        function_name: name.clone(),
                        alias: alias_name.to_owned(),
                    },
                )?;

                if let Some(fv) = &input.function_version {
                    // Validate target version exists.
                    if fv != "$LATEST" {
                        let version_num: u64 =
                            fv.parse()
                                .map_err(|_| LambdaServiceError::InvalidParameter {
                                    message: format!("Invalid version: {fv}"),
                                })?;
                        if !record.versions.contains_key(&version_num) {
                            return Err(LambdaServiceError::VersionNotFound {
                                function_name: name.clone(),
                                version: fv.clone(),
                            });
                        }
                    }
                    alias.function_version.clone_from(fv);
                }
                if let Some(desc) = &input.description {
                    alias.description.clone_from(desc);
                }
                if let Some(rc) = &input.routing_config {
                    alias
                        .routing_config
                        .clone_from(&rc.additional_version_weights);
                }
                alias.revision_id = uuid::Uuid::new_v4().to_string();

                let arn = alias_arn(
                    &self.config.default_region,
                    &self.config.account_id,
                    &name,
                    alias_name,
                );

                Ok(AliasConfiguration {
                    alias_arn: Some(arn),
                    name: Some(alias.name.clone()),
                    function_version: Some(alias.function_version.clone()),
                    description: if alias.description.is_empty() {
                        None
                    } else {
                        Some(alias.description.clone())
                    },
                    routing_config: alias.routing_config.as_ref().map(|w| {
                        AliasRoutingConfiguration {
                            additional_version_weights: Some(w.clone()),
                        }
                    }),
                    revision_id: Some(alias.revision_id.clone()),
                })
            },
        )??;

        Ok(config)
    }

    /// Delete an alias.
    ///
    /// # Errors
    ///
    /// Rejects malformed references, missing functions and missing aliases.
    pub fn delete_alias(
        &self,
        function_ref: &str,
        alias_name: &str,
    ) -> Result<(), LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;

        self.store.update(&name, |record| {
            if record.aliases.remove(alias_name).is_none() {
                return Err(LambdaServiceError::AliasNotFound {
                    function_name: name.clone(),
                    alias: alias_name.to_owned(),
                });
            }
            Ok(())
        })??;

        Ok(())
    }

    /// List aliases for a function.
    ///
    /// # Errors
    ///
    /// Rejects malformed function references and missing functions.
    pub fn list_aliases(
        &self,
        function_ref: &str,
        marker: Option<&str>,
        max_items: Option<usize>,
    ) -> Result<ListAliasesOutput, LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;
        let record = self.get_record(&name)?;
        let max = max_items.unwrap_or(50).min(10_000);

        let mut aliases: Vec<(&String, &AliasRecord)> = record.aliases.iter().collect();
        aliases.sort_by_key(|(k, _)| k.as_str());

        let start = marker
            .and_then(|m| aliases.iter().position(|(k, _)| k.as_str() > m))
            .unwrap_or(0);

        let page: Vec<AliasConfiguration> = aliases
            .iter()
            .skip(start)
            .take(max)
            .map(|(_, alias)| {
                let arn = alias_arn(
                    &self.config.default_region,
                    &self.config.account_id,
                    &name,
                    &alias.name,
                );
                AliasConfiguration {
                    alias_arn: Some(arn),
                    name: Some(alias.name.clone()),
                    function_version: Some(alias.function_version.clone()),
                    description: if alias.description.is_empty() {
                        None
                    } else {
                        Some(alias.description.clone())
                    },
                    routing_config: alias.routing_config.as_ref().map(|w| {
                        AliasRoutingConfiguration {
                            additional_version_weights: Some(w.clone()),
                        }
                    }),
                    revision_id: Some(alias.revision_id.clone()),
                }
            })
            .collect();

        let next_marker = if start + max < aliases.len() {
            page.last().and_then(|a| a.name.clone())
        } else {
            None
        };

        Ok(ListAliasesOutput {
            aliases: Some(page),
            next_marker,
        })
    }

    // ---------------------------------------------------------------
    // Phase 2: Permissions + Tags + Account
    // ---------------------------------------------------------------

    /// Add a permission to a function's resource policy.
    ///
    /// # Errors
    ///
    /// Rejects malformed references/qualifiers, missing functions, missing required permission
    /// fields or duplicate statement IDs; store validation failures also propagate.
    pub fn add_permission(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
        input: &AddPermissionInput,
    ) -> Result<AddPermissionOutput, LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let selected_qualifier = qualifier.or(ref_qualifier.as_deref());
        if let Some(value) = selected_qualifier {
            crate::resolver::Qualifier::parse(value)?;
        }

        // Validate required fields per AWS API.
        let sid = match &input.statement_id {
            Some(s) if !s.is_empty() => s.clone(),
            _ => {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "StatementId is required".to_owned(),
                });
            }
        };
        let action = match &input.action {
            Some(a) if !a.is_empty() => a.clone(),
            _ => {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Action is required".to_owned(),
                });
            }
        };
        let principal = match &input.principal {
            Some(p) if !p.is_empty() => p.clone(),
            _ => {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Principal is required".to_owned(),
                });
            }
        };

        let resource_arn =
            function_arn(&self.config.default_region, &self.config.account_id, &name);

        let statement = PolicyStatement {
            sid: sid.clone(),
            effect: "Allow".to_owned(),
            principal: principal.clone(),
            action: action.clone(),
            resource: resource_arn.clone(),
            condition: None,
        };

        let statement_json = serde_json::json!({
            "Sid": sid,
            "Effect": "Allow",
            "Principal": { "Service": principal },
            "Action": action,
            "Resource": resource_arn,
        });

        self.store
            .update(&name, |record| -> Result<(), LambdaServiceError> {
                // Check for duplicate statement ID.
                if record.policy.statements.iter().any(|s| s.sid == sid) {
                    return Err(LambdaServiceError::ResourceConflict {
                        message: format!("The statement id ({sid}) provided already exists."),
                    });
                }
                record.policy.statements.push(statement);
                Ok(())
            })??;

        Ok(AddPermissionOutput {
            statement: Some(statement_json.to_string()),
        })
    }

    /// Remove a permission from a function's resource policy.
    ///
    /// # Errors
    ///
    /// Rejects malformed references/qualifiers, missing functions and absent statement IDs.
    pub fn remove_permission(
        &self,
        function_ref: &str,
        statement_id: &str,
        qualifier: Option<&str>,
    ) -> Result<(), LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let selected_qualifier = qualifier.or(ref_qualifier.as_deref());
        if let Some(value) = selected_qualifier {
            crate::resolver::Qualifier::parse(value)?;
        }

        self.store.update(&name, |record| {
            let initial_len = record.policy.statements.len();
            record.policy.statements.retain(|s| s.sid != statement_id);
            if record.policy.statements.len() == initial_len {
                return Err(LambdaServiceError::PolicyNotFound {
                    sid: statement_id.to_owned(),
                });
            }
            Ok(())
        })??;

        Ok(())
    }

    /// Get the resource policy for a function.
    ///
    /// # Errors
    ///
    /// Rejects malformed references/qualifiers, missing functions and empty resource policies.
    pub fn get_policy(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
    ) -> Result<GetPolicyOutput, LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let selected_qualifier = qualifier.or(ref_qualifier.as_deref());
        if let Some(value) = selected_qualifier {
            crate::resolver::Qualifier::parse(value)?;
        }

        let record = self.get_record(&name)?;

        if record.policy.statements.is_empty() {
            return Err(LambdaServiceError::PolicyNotFound { sid: name.clone() });
        }

        let statements: Vec<serde_json::Value> = record
            .policy
            .statements
            .iter()
            .map(|s| {
                serde_json::json!({
                    "Sid": s.sid,
                    "Effect": s.effect,
                    "Principal": { "Service": s.principal },
                    "Action": s.action,
                    "Resource": s.resource,
                })
            })
            .collect();

        let policy = serde_json::json!({
            "Version": "2012-10-17",
            "Id": "default",
            "Statement": statements,
        });

        Ok(GetPolicyOutput {
            policy: Some(policy.to_string()),
            revision_id: Some(record.latest.revision_id.clone()),
        })
    }

    /// Tag a resource.
    ///
    /// # Errors
    ///
    /// Rejects malformed resource references, missing functions, a merged tag count above50,
    /// or resulting records that fail store validation.
    pub fn tag_resource(
        &self,
        resource_arn: &str,
        input: &TagResourceInput,
    ) -> Result<(), LambdaServiceError> {
        let name = Self::extract_function_name_from_arn(resource_arn)?;

        // Validate tag count after merge (Appendix C: max 50).
        let record = self.get_record(&name)?;
        let new_count = {
            let mut merged = record.tags.clone();
            merged.extend(input.tags.clone());
            merged.len()
        };
        if new_count > 50 {
            return Err(LambdaServiceError::InvalidParameter {
                message: "Tags count exceeds the limit of 50".to_owned(),
            });
        }

        self.store.update(&name, |record| {
            record.tags.extend(input.tags.clone());
        })?;

        Ok(())
    }

    /// Remove tags from a resource.
    ///
    /// # Errors
    ///
    /// Rejects malformed resource references, missing functions and store validation failures.
    pub fn untag_resource(
        &self,
        resource_arn: &str,
        tag_keys: &[String],
    ) -> Result<(), LambdaServiceError> {
        let name = Self::extract_function_name_from_arn(resource_arn)?;

        self.store.update(&name, |record| {
            for key in tag_keys {
                record.tags.remove(key);
            }
        })?;

        Ok(())
    }

    /// List tags for a resource.
    ///
    /// # Errors
    ///
    /// Rejects malformed resource references and missing functions.
    pub fn list_tags(&self, resource_arn: &str) -> Result<ListTagsOutput, LambdaServiceError> {
        let name = Self::extract_function_name_from_arn(resource_arn)?;
        let record = self.get_record(&name)?;

        let tags = if record.tags.is_empty() {
            None
        } else {
            Some(record.tags.clone())
        };

        Ok(ListTagsOutput { tags })
    }

    /// Get account settings.
    #[must_use]
    pub fn get_account_settings(&self) -> GetAccountSettingsOutput {
        #[allow(clippy::cast_possible_wrap)]
        let function_count = self.store.len() as i64;
        let total_code_size = i64::try_from(self.store.total_code_size()).unwrap_or(i64::MAX);

        GetAccountSettingsOutput {
            account_limit: Some(AccountLimit {
                total_code_size: Some(80_530_636_800),
                code_size_unzipped: Some(262_144_000),
                code_size_zipped: Some(52_428_800),
                concurrent_executions: Some(1000),
                unreserved_concurrent_executions: Some(1000),
            }),
            account_usage: Some(AccountUsage {
                total_code_size: Some(total_code_size),
                function_count: Some(function_count),
            }),
        }
    }

    // ---------------------------------------------------------------
    // Phase 3: Function URLs
    // ---------------------------------------------------------------

    /// Create a function URL configuration.
    ///
    /// # Errors
    ///
    /// Rejects malformed references/qualifiers, missing functions, duplicate URL configurations
    /// or resulting records that fail store validation.
    pub fn create_function_url_config(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
        input: CreateFunctionUrlConfigInput,
    ) -> Result<FunctionUrlConfig, LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let selected_qualifier = qualifier.or(ref_qualifier.as_deref());
        let alias_key = match selected_qualifier {
            None | Some("$LATEST") => None,
            Some(value) => {
                crate::resolver::Qualifier::parse(value)?;
                Some(value.to_owned())
            }
        };

        let now = now_iso8601();
        // Use local URL format for development: http://{host}:{port}/lambda-url/{name}/
        let endpoint = rustack_core::settings::advertised_endpoint().map_or_else(
            || {
                let host = if self.config.host.contains(':') && !self.config.host.starts_with('[') {
                    format!("[{}]", self.config.host)
                } else {
                    self.config.host.clone()
                };
                format!("http://{host}:{}", self.config.port)
            },
            str::to_owned,
        );
        let function_url = match alias_key.as_deref() {
            Some(alias) => format!(
                "{}/lambda-url/{name}/{alias}/",
                endpoint.trim_end_matches('/')
            ),
            None => format!("{}/lambda-url/{name}/", endpoint.trim_end_matches('/')),
        };

        let base_arn = function_arn(&self.config.default_region, &self.config.account_id, &name);
        let function_arn_str = match alias_key.as_deref() {
            Some(alias) => format!("{base_arn}:{alias}"),
            None => base_arn,
        };

        let invoke_mode = input
            .invoke_mode
            .clone()
            .unwrap_or_else(|| "BUFFERED".to_owned());

        let url_record = FunctionUrlConfigRecord {
            function_url: function_url.clone(),
            auth_type: input.auth_type.clone(),
            cors: input.cors.clone(),
            invoke_mode: invoke_mode.clone(),
            creation_time: now.clone(),
            last_modified_time: now.clone(),
        };

        self.store
            .update(&name, |record| -> Result<(), LambdaServiceError> {
                if let Some(alias) = alias_key.as_deref() {
                    if record.alias_url_configs.contains_key(alias) {
                        return Err(LambdaServiceError::ResourceConflict {
                            message: format!(
                                "Function URL config already exists for: {name}:{alias}"
                            ),
                        });
                    }
                    record
                        .alias_url_configs
                        .insert(alias.to_owned(), url_record);
                } else {
                    if record.url_config.is_some() {
                        return Err(LambdaServiceError::ResourceConflict {
                            message: format!("Function URL config already exists for: {name}"),
                        });
                    }
                    record.url_config = Some(url_record);
                }
                Ok(())
            })??;

        Ok(FunctionUrlConfig {
            function_url: Some(function_url),
            function_arn: Some(function_arn_str),
            auth_type: Some(input.auth_type),
            cors: input.cors,
            creation_time: Some(now.clone()),
            last_modified_time: Some(now),
            invoke_mode: Some(invoke_mode),
        })
    }

    /// Get function URL configuration.
    ///
    /// # Errors
    ///
    /// Rejects malformed references/qualifiers, missing functions and absent URL configurations.
    pub fn get_function_url_config(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
    ) -> Result<FunctionUrlConfig, LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let selected_qualifier = qualifier.or(ref_qualifier.as_deref());
        let alias_key = match selected_qualifier {
            None | Some("$LATEST") => None,
            Some(value) => {
                crate::resolver::Qualifier::parse(value)?;
                Some(value.to_owned())
            }
        };

        let record = self.get_record(&name)?;
        let url_config = match alias_key.as_deref() {
            Some(alias) => record.alias_url_configs.get(alias),
            None => record.url_config.as_ref(),
        }
        .ok_or(LambdaServiceError::FunctionNotFound {
            name: format!("{name} (no URL config)"),
        })?;

        let base_arn = function_arn(&self.config.default_region, &self.config.account_id, &name);
        let function_arn_str = match alias_key.as_deref() {
            Some(alias) => format!("{base_arn}:{alias}"),
            None => base_arn,
        };

        Ok(FunctionUrlConfig {
            function_url: Some(url_config.function_url.clone()),
            function_arn: Some(function_arn_str),
            auth_type: Some(url_config.auth_type.clone()),
            cors: url_config.cors.clone(),
            creation_time: Some(url_config.creation_time.clone()),
            last_modified_time: Some(url_config.last_modified_time.clone()),
            invoke_mode: Some(url_config.invoke_mode.clone()),
        })
    }

    /// Update function URL configuration.
    ///
    /// # Errors
    ///
    /// Rejects malformed references/qualifiers, missing functions, absent URL configurations
    /// or resulting records that fail store validation.
    pub fn update_function_url_config(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
        input: &UpdateFunctionUrlConfigInput,
    ) -> Result<FunctionUrlConfig, LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let selected_qualifier = qualifier.or(ref_qualifier.as_deref());
        let alias_key = match selected_qualifier {
            None | Some("$LATEST") => None,
            Some(value) => {
                crate::resolver::Qualifier::parse(value)?;
                Some(value.to_owned())
            }
        };

        let base_arn = function_arn(&self.config.default_region, &self.config.account_id, &name);
        let function_arn_str = match alias_key.as_deref() {
            Some(alias) => format!("{base_arn}:{alias}"),
            None => base_arn,
        };

        let config = self.store.update(
            &name,
            |record| -> Result<FunctionUrlConfig, LambdaServiceError> {
                let url_config = match alias_key.as_deref() {
                    Some(alias) => record.alias_url_configs.get_mut(alias),
                    None => record.url_config.as_mut(),
                }
                .ok_or(LambdaServiceError::FunctionNotFound {
                    name: format!("{name} (no URL config)"),
                })?;

                if let Some(auth_type) = &input.auth_type {
                    url_config.auth_type.clone_from(auth_type);
                }
                if let Some(cors) = &input.cors {
                    url_config.cors = Some(cors.clone());
                }
                if let Some(invoke_mode) = &input.invoke_mode {
                    url_config.invoke_mode.clone_from(invoke_mode);
                }
                url_config.last_modified_time = now_iso8601();

                Ok(FunctionUrlConfig {
                    function_url: Some(url_config.function_url.clone()),
                    function_arn: Some(function_arn_str.clone()),
                    auth_type: Some(url_config.auth_type.clone()),
                    cors: url_config.cors.clone(),
                    creation_time: Some(url_config.creation_time.clone()),
                    last_modified_time: Some(url_config.last_modified_time.clone()),
                    invoke_mode: Some(url_config.invoke_mode.clone()),
                })
            },
        )??;

        Ok(config)
    }

    /// Delete function URL configuration.
    ///
    /// # Errors
    ///
    /// Rejects malformed references/qualifiers, missing functions and absent URL configurations.
    pub fn delete_function_url_config(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
    ) -> Result<(), LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let selected_qualifier = qualifier.or(ref_qualifier.as_deref());
        let alias_key = match selected_qualifier {
            None | Some("$LATEST") => None,
            Some(value) => {
                crate::resolver::Qualifier::parse(value)?;
                Some(value.to_owned())
            }
        };

        self.store
            .update(&name, |record| -> Result<(), LambdaServiceError> {
                let removed = match alias_key.as_deref() {
                    Some(alias) => record.alias_url_configs.remove(alias).is_some(),
                    None => record.url_config.take().is_some(),
                };
                if !removed {
                    return Err(LambdaServiceError::FunctionNotFound {
                        name: format!("{name} (no URL config)"),
                    });
                }
                Ok(())
            })??;

        Ok(())
    }

    /// List function URL configurations.
    ///
    /// # Errors
    ///
    /// Rejects malformed function references and missing functions.
    pub fn list_function_url_configs(
        &self,
        function_ref: &str,
    ) -> Result<ListFunctionUrlConfigsOutput, LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;
        let record = self.get_record(&name)?;

        let base_arn = function_arn(&self.config.default_region, &self.config.account_id, &name);

        let mut configs = Vec::new();
        if let Some(url_config) = &record.url_config {
            configs.push(FunctionUrlConfig {
                function_url: Some(url_config.function_url.clone()),
                function_arn: Some(base_arn.clone()),
                auth_type: Some(url_config.auth_type.clone()),
                cors: url_config.cors.clone(),
                creation_time: Some(url_config.creation_time.clone()),
                last_modified_time: Some(url_config.last_modified_time.clone()),
                invoke_mode: Some(url_config.invoke_mode.clone()),
            });
        }
        for (alias, url_config) in &record.alias_url_configs {
            configs.push(FunctionUrlConfig {
                function_url: Some(url_config.function_url.clone()),
                function_arn: Some(format!("{base_arn}:{alias}")),
                auth_type: Some(url_config.auth_type.clone()),
                cors: url_config.cors.clone(),
                creation_time: Some(url_config.creation_time.clone()),
                last_modified_time: Some(url_config.last_modified_time.clone()),
                invoke_mode: Some(url_config.invoke_mode.clone()),
            });
        }

        Ok(ListFunctionUrlConfigsOutput {
            function_url_configs: Some(configs),
            next_marker: None,
        })
    }

    // ---------------------------------------------------------------
    // Phase 2b: Lambda Layers
    // ---------------------------------------------------------------

    /// Publish a new layer version.
    ///
    /// # Errors
    ///
    /// Rejects empty/oversized layer names, oversized license text, invalid inline base64,
    /// or a layer version that disappears before its assigned metadata is updated.
    pub fn publish_layer_version(
        &self,
        layer_name: &str,
        input: &PublishLayerVersionInput,
    ) -> Result<PublishLayerVersionOutput, LambdaServiceError> {
        if layer_name.is_empty() || layer_name.len() > 140 {
            return Err(LambdaServiceError::InvalidParameter {
                message: "Layer name must be between 1 and 140 characters".to_owned(),
            });
        }

        if let Some(ref license) = input.license_info {
            if license.len() > 512 {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "License info must be at most 512 characters".to_owned(),
                });
            }
        }

        // Process layer code.
        let (code_sha256, code_size) = if let Some(ref content) = input.content {
            if let Some(ref b64) = content.zip_file {
                use base64::Engine;
                let zip_bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| LambdaServiceError::InvalidZipFile {
                        message: format!("Invalid base64 encoding: {e}"),
                    })?;
                let sha256 = compute_sha256(&zip_bytes);
                let size = zip_bytes.len() as u64;
                (sha256, size)
            } else {
                // S3 source accepted but not functional; use empty hash.
                (compute_sha256(b""), 0)
            }
        } else {
            (compute_sha256(b""), 0)
        };

        let now = now_iso8601();
        let la = layer_arn(
            &self.config.default_region,
            &self.config.account_id,
            layer_name,
        );

        // Create a temporary version record; the store will assign the actual version number.
        let version_record = LayerVersionRecord {
            version: 0, // will be overwritten
            description: input.description.clone().unwrap_or_default(),
            compatible_runtimes: input.compatible_runtimes.clone().unwrap_or_default(),
            compatible_architectures: input.compatible_architectures.clone().unwrap_or_default(),
            license_info: input.license_info.clone(),
            code_sha256: code_sha256.clone(),
            code_size,
            created_date: now.clone(),
            layer_arn: la.clone(),
            layer_version_arn: String::new(), // will be overwritten
            policy: PolicyDocument::default(),
        };

        let version_num = self
            .layer_store
            .publish_version(layer_name, &la, version_record);

        // Update the version number and ARN in the stored record.
        let lva = layer_version_arn(
            &self.config.default_region,
            &self.config.account_id,
            layer_name,
            version_num,
        );
        self.layer_store
            .update_version(layer_name, version_num, |ver| {
                ver.version = version_num;
                ver.layer_version_arn.clone_from(&lva);
            })?;

        info!(layer_name = %layer_name, version = %version_num, "published layer version");

        #[allow(clippy::cast_possible_wrap)]
        Ok(PublishLayerVersionOutput {
            content: Some(LayerVersionContentOutput {
                code_sha256: Some(code_sha256),
                code_size: Some(code_size as i64),
                ..Default::default()
            }),
            layer_arn: Some(la),
            layer_version_arn: Some(lva),
            description: input.description.clone(),
            created_date: Some(now),
            version: Some(version_num as i64),
            compatible_runtimes: input.compatible_runtimes.clone(),
            license_info: input.license_info.clone(),
            compatible_architectures: input.compatible_architectures.clone(),
        })
    }

    /// Get a specific layer version.
    ///
    /// # Errors
    ///
    /// Returns `InvalidParameter` when the requested layer version does not exist.
    pub fn get_layer_version(
        &self,
        layer_name: &str,
        version_number: u64,
    ) -> Result<PublishLayerVersionOutput, LambdaServiceError> {
        let ver = self
            .layer_store
            .get_version(layer_name, version_number)
            .ok_or(LambdaServiceError::InvalidParameter {
                message: format!("Layer version not found: {layer_name}:{version_number}"),
            })?;

        Ok(Self::build_layer_version_output(&ver))
    }

    /// Get a layer version by its full ARN.
    ///
    /// # Errors
    ///
    /// Rejects malformed layer-version ARNs and missing layer versions.
    pub fn get_layer_version_by_arn(
        &self,
        arn: &str,
    ) -> Result<PublishLayerVersionOutput, LambdaServiceError> {
        let (name, version) = parse_layer_version_arn(arn)?;
        self.get_layer_version(&name, version)
    }

    /// List versions of a layer.
    ///
    /// # Errors
    ///
    /// This implementation returns no errors; an unknown layer produces an empty page.
    pub fn list_layer_versions(
        &self,
        layer_name: &str,
        marker: Option<&str>,
        max_items: Option<usize>,
    ) -> Result<ListLayerVersionsOutput, LambdaServiceError> {
        let versions = self.layer_store.list_versions(layer_name);
        let max = max_items.unwrap_or(50).min(10_000);

        let start = marker
            .and_then(|m| m.parse::<u64>().ok())
            .and_then(|marker_ver| versions.iter().position(|v| v.version > marker_ver))
            .unwrap_or(0);

        #[allow(clippy::cast_possible_wrap)]
        let page: Vec<LayerVersionsListItem> = versions
            .iter()
            .skip(start)
            .take(max)
            .map(|v| LayerVersionsListItem {
                layer_version_arn: Some(v.layer_version_arn.clone()),
                version: Some(v.version as i64),
                description: if v.description.is_empty() {
                    None
                } else {
                    Some(v.description.clone())
                },
                created_date: Some(v.created_date.clone()),
                compatible_runtimes: if v.compatible_runtimes.is_empty() {
                    None
                } else {
                    Some(v.compatible_runtimes.clone())
                },
                license_info: v.license_info.clone(),
                compatible_architectures: if v.compatible_architectures.is_empty() {
                    None
                } else {
                    Some(v.compatible_architectures.clone())
                },
            })
            .collect();

        let next_marker = if start + max < versions.len() {
            page.last()
                .and_then(|v| v.version.map(|ver| ver.to_string()))
        } else {
            None
        };

        Ok(ListLayerVersionsOutput {
            layer_versions: Some(page),
            next_marker,
        })
    }

    /// List all layers.
    #[must_use]
    pub fn list_layers(&self, marker: Option<&str>, max_items: Option<usize>) -> ListLayersOutput {
        let all = self.layer_store.list_layers();
        let max = max_items.unwrap_or(50).min(10_000);

        let start = marker
            .and_then(|m| all.iter().position(|r| r.name.as_str() > m))
            .unwrap_or(0);

        #[allow(clippy::cast_possible_wrap)]
        let page: Vec<LayersListItem> = all
            .iter()
            .skip(start)
            .take(max)
            .map(|r| {
                let latest = r
                    .versions
                    .values()
                    .next_back()
                    .map(|v| LayerVersionsListItem {
                        layer_version_arn: Some(v.layer_version_arn.clone()),
                        version: Some(v.version as i64),
                        description: if v.description.is_empty() {
                            None
                        } else {
                            Some(v.description.clone())
                        },
                        created_date: Some(v.created_date.clone()),
                        compatible_runtimes: if v.compatible_runtimes.is_empty() {
                            None
                        } else {
                            Some(v.compatible_runtimes.clone())
                        },
                        license_info: v.license_info.clone(),
                        compatible_architectures: if v.compatible_architectures.is_empty() {
                            None
                        } else {
                            Some(v.compatible_architectures.clone())
                        },
                    });
                LayersListItem {
                    layer_name: Some(r.name.clone()),
                    layer_arn: Some(r.layer_arn.clone()),
                    latest_matching_version: latest,
                }
            })
            .collect();

        let next_marker = if start + max < all.len() {
            page.last().and_then(|l| l.layer_name.clone())
        } else {
            None
        };

        ListLayersOutput {
            layers: Some(page),
            next_marker,
        }
    }

    /// Delete a layer version.
    ///
    /// # Errors
    ///
    /// This implementation returns no errors; deleting an absent version succeeds.
    pub fn delete_layer_version(
        &self,
        layer_name: &str,
        version_number: u64,
    ) -> Result<(), LambdaServiceError> {
        // AWS silently succeeds even if the version doesn't exist.
        let _ = self.layer_store.delete_version(layer_name, version_number);
        info!(layer_name = %layer_name, version = %version_number, "deleted layer version");
        Ok(())
    }

    /// Add a permission to a layer version's resource policy.
    ///
    /// # Errors
    ///
    /// Rejects missing required fields, duplicate statement IDs or missing layer versions.
    pub fn add_layer_version_permission(
        &self,
        layer_name: &str,
        version_number: u64,
        input: &AddLayerVersionPermissionInput,
    ) -> Result<AddLayerVersionPermissionOutput, LambdaServiceError> {
        // Validate required fields.
        let sid = match &input.statement_id {
            Some(s) if !s.is_empty() => s.clone(),
            _ => {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "StatementId is required".to_owned(),
                });
            }
        };
        let action = match &input.action {
            Some(a) if !a.is_empty() => a.clone(),
            _ => {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Action is required".to_owned(),
                });
            }
        };
        let principal = match &input.principal {
            Some(p) if !p.is_empty() => p.clone(),
            _ => {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Principal is required".to_owned(),
                });
            }
        };

        let lva = layer_version_arn(
            &self.config.default_region,
            &self.config.account_id,
            layer_name,
            version_number,
        );

        let statement = PolicyStatement {
            sid: sid.clone(),
            effect: "Allow".to_owned(),
            principal: principal.clone(),
            action: action.clone(),
            resource: lva,
            condition: None,
        };

        let statement_json = serde_json::json!({
            "Sid": sid,
            "Effect": "Allow",
            "Principal": { "Service": principal },
            "Action": action,
            "Resource": statement.resource,
        });

        let revision_id = self.layer_store.update_version(
            layer_name,
            version_number,
            |ver| -> Result<String, LambdaServiceError> {
                if ver.policy.statements.iter().any(|s| s.sid == sid) {
                    return Err(LambdaServiceError::ResourceConflict {
                        message: format!("The statement id ({sid}) provided already exists."),
                    });
                }
                ver.policy.statements.push(statement);
                Ok(uuid::Uuid::new_v4().to_string())
            },
        )??;

        Ok(AddLayerVersionPermissionOutput {
            statement: Some(statement_json.to_string()),
            revision_id: Some(revision_id),
        })
    }

    /// Get the resource policy for a layer version.
    ///
    /// # Errors
    ///
    /// Rejects missing layer versions and empty layer resource policies.
    pub fn get_layer_version_policy(
        &self,
        layer_name: &str,
        version_number: u64,
    ) -> Result<GetLayerVersionPolicyOutput, LambdaServiceError> {
        let ver = self
            .layer_store
            .get_version(layer_name, version_number)
            .ok_or(LambdaServiceError::InvalidParameter {
                message: format!("Layer version not found: {layer_name}:{version_number}"),
            })?;

        if ver.policy.statements.is_empty() {
            return Err(LambdaServiceError::PolicyNotFound {
                sid: format!("{layer_name}:{version_number}"),
            });
        }

        let statements: Vec<serde_json::Value> = ver
            .policy
            .statements
            .iter()
            .map(|s| {
                serde_json::json!({
                    "Sid": s.sid,
                    "Effect": s.effect,
                    "Principal": { "Service": s.principal },
                    "Action": s.action,
                    "Resource": s.resource,
                })
            })
            .collect();

        let policy = serde_json::json!({
            "Version": "2012-10-17",
            "Id": "default",
            "Statement": statements,
        });

        Ok(GetLayerVersionPolicyOutput {
            policy: Some(policy.to_string()),
            revision_id: Some(uuid::Uuid::new_v4().to_string()),
        })
    }

    /// Remove a permission from a layer version's resource policy.
    ///
    /// # Errors
    ///
    /// Rejects missing layer versions and absent statement IDs.
    pub fn remove_layer_version_permission(
        &self,
        layer_name: &str,
        version_number: u64,
        statement_id: &str,
    ) -> Result<(), LambdaServiceError> {
        self.layer_store.update_version(
            layer_name,
            version_number,
            |ver| -> Result<(), LambdaServiceError> {
                let initial_len = ver.policy.statements.len();
                ver.policy.statements.retain(|s| s.sid != statement_id);
                if ver.policy.statements.len() == initial_len {
                    return Err(LambdaServiceError::PolicyNotFound {
                        sid: statement_id.to_owned(),
                    });
                }
                Ok(())
            },
        )??;

        Ok(())
    }

    // ---------------------------------------------------------------
    // Phase 3: Event Source Mappings
    // ---------------------------------------------------------------

    /// Create an event source mapping.
    ///
    /// Validates the function exists, generates a UUID, and stores the mapping.
    /// Defaults: `batch_size=10`, `enabled=true`.
    ///
    /// # Errors
    ///
    /// Returns `FunctionNotFound` if the specified function does not exist.
    /// Returns `InvalidParameter` if `event_source_arn` is empty.
    pub fn create_event_source_mapping(
        &self,
        input: &CreateEventSourceMappingInput,
    ) -> Result<EventSourceMappingConfiguration, LambdaServiceError> {
        if input.event_source_arn.is_empty() {
            return Err(LambdaServiceError::InvalidParameter {
                message: "eventSourceArn is required".to_owned(),
            });
        }

        // Resolve function name to ARN; validates the function exists.
        let (name, _) = resolve_function_ref(&input.function_name)?;
        let _record = self.get_record(&name)?;
        let func_arn = function_arn(&self.config.default_region, &self.config.account_id, &name);

        let uuid = uuid::Uuid::new_v4().to_string();
        let enabled = input.enabled.unwrap_or(true);
        let batch_size = input.batch_size.unwrap_or(10);
        let max_batching_window = input.maximum_batching_window_in_seconds.unwrap_or(0);
        let state = if enabled { "Enabled" } else { "Disabled" }.to_owned();
        let now = chrono::Utc::now().timestamp();

        let esm_record = EventSourceMappingRecord {
            uuid: uuid.clone(),
            event_source_arn: input.event_source_arn.clone(),
            function_arn: func_arn,
            enabled,
            batch_size,
            maximum_batching_window_in_seconds: max_batching_window,
            starting_position: input.starting_position.clone(),
            starting_position_timestamp: input.starting_position_timestamp.clone(),
            maximum_record_age_in_seconds: input.maximum_record_age_in_seconds,
            bisect_batch_on_function_error: input.bisect_batch_on_function_error,
            maximum_retry_attempts: input.maximum_retry_attempts,
            parallelization_factor: input.parallelization_factor,
            function_response_types: input.function_response_types.clone().unwrap_or_default(),
            filter_criteria: input.filter_criteria.clone(),
            state,
            state_transition_reason: "User action".to_owned(),
            last_modified: now,
            last_processing_result: "No records processed".to_owned(),
        };

        let config = Self::record_to_configuration(&esm_record);
        self.esm_store.create(esm_record);

        info!(uuid = %uuid, function_name = %name, "Created event source mapping");

        Ok(config)
    }

    /// Get an event source mapping by UUID.
    ///
    /// # Errors
    ///
    /// Returns `EventSourceMappingNotFound` if the UUID does not exist.
    pub fn get_event_source_mapping(
        &self,
        uuid: &str,
    ) -> Result<EventSourceMappingConfiguration, LambdaServiceError> {
        let record = self.esm_store.get(uuid).ok_or_else(|| {
            LambdaServiceError::EventSourceMappingNotFound {
                uuid: uuid.to_owned(),
            }
        })?;
        Ok(Self::record_to_configuration(&record))
    }

    /// Update an event source mapping.
    ///
    /// # Errors
    ///
    /// Returns `EventSourceMappingNotFound` if the UUID does not exist.
    /// Returns `FunctionNotFound` if a new function name is provided that does not exist.
    pub fn update_event_source_mapping(
        &self,
        uuid: &str,
        input: &UpdateEventSourceMappingInput,
    ) -> Result<EventSourceMappingConfiguration, LambdaServiceError> {
        // If a new function name is provided, validate it exists and resolve the ARN.
        let new_function_arn = if let Some(ref fn_name) = input.function_name {
            let (name, _) = resolve_function_ref(fn_name)?;
            let _record = self.get_record(&name)?;
            Some(function_arn(
                &self.config.default_region,
                &self.config.account_id,
                &name,
            ))
        } else {
            None
        };

        let now = chrono::Utc::now().timestamp();

        let updated = self.esm_store.update(uuid, |record| {
            if let Some(ref arn) = new_function_arn {
                record.function_arn.clone_from(arn);
            }
            if let Some(enabled) = input.enabled {
                record.enabled = enabled;
                if enabled { "Enabled" } else { "Disabled" }.clone_into(&mut record.state);
            }
            if let Some(batch_size) = input.batch_size {
                record.batch_size = batch_size;
            }
            if let Some(max_window) = input.maximum_batching_window_in_seconds {
                record.maximum_batching_window_in_seconds = max_window;
            }
            if let Some(max_age) = input.maximum_record_age_in_seconds {
                record.maximum_record_age_in_seconds = Some(max_age);
            }
            if let Some(bisect) = input.bisect_batch_on_function_error {
                record.bisect_batch_on_function_error = Some(bisect);
            }
            if let Some(retries) = input.maximum_retry_attempts {
                record.maximum_retry_attempts = Some(retries);
            }
            if let Some(factor) = input.parallelization_factor {
                record.parallelization_factor = Some(factor);
            }
            if let Some(ref types) = input.function_response_types {
                record.function_response_types.clone_from(types);
            }
            if let Some(ref criteria) = input.filter_criteria {
                record.filter_criteria = Some(criteria.clone());
            }
            record.last_modified = now;
            "User action".clone_into(&mut record.state_transition_reason);
            Self::record_to_configuration(record)
        })?;

        info!(uuid = %uuid, "Updated event source mapping");

        Ok(updated)
    }

    /// Delete an event source mapping.
    ///
    /// Returns the final configuration with state set to `Deleting`.
    ///
    /// # Errors
    ///
    /// Returns `EventSourceMappingNotFound` if the UUID does not exist.
    pub fn delete_event_source_mapping(
        &self,
        uuid: &str,
    ) -> Result<EventSourceMappingConfiguration, LambdaServiceError> {
        let record = self.esm_store.delete(uuid).ok_or_else(|| {
            LambdaServiceError::EventSourceMappingNotFound {
                uuid: uuid.to_owned(),
            }
        })?;

        info!(uuid = %uuid, "Deleted event source mapping");

        let mut config = Self::record_to_configuration(&record);
        config.state = Some("Deleting".to_owned());
        Ok(config)
    }

    /// List event source mappings with optional filters and pagination.
    ///
    /// Supports filtering by `function_name` and `event_source_arn`.
    #[must_use]
    pub fn list_event_source_mappings(
        &self,
        function_name: Option<&str>,
        event_source_arn: Option<&str>,
        marker: Option<&str>,
        max_items: Option<usize>,
    ) -> ListEventSourceMappingsOutput {
        let all = self.esm_store.list(function_name, event_source_arn);
        let max = max_items.unwrap_or(100);

        // Find start index from marker.
        let start = marker
            .and_then(|m| all.iter().position(|r| r.uuid == m))
            .map_or(0, |pos| pos + 1);

        let page: Vec<EventSourceMappingConfiguration> = all
            .iter()
            .skip(start)
            .take(max)
            .map(Self::record_to_configuration)
            .collect();

        let next_marker = if start + max < all.len() {
            all.get(start + max - 1).map(|r| r.uuid.clone())
        } else {
            None
        };

        ListEventSourceMappingsOutput {
            event_source_mappings: Some(page),
            next_marker,
        }
    }

    /// Convert an `EventSourceMappingRecord` to an `EventSourceMappingConfiguration`.
    fn record_to_configuration(
        record: &EventSourceMappingRecord,
    ) -> EventSourceMappingConfiguration {
        #[allow(clippy::cast_precision_loss)]
        let last_modified_f64 = record.last_modified as f64;

        EventSourceMappingConfiguration {
            uuid: Some(record.uuid.clone()),
            event_source_arn: Some(record.event_source_arn.clone()),
            function_arn: Some(record.function_arn.clone()),
            state: Some(record.state.clone()),
            state_transition_reason: Some(record.state_transition_reason.clone()),
            last_modified: Some(last_modified_f64),
            last_processing_result: Some(record.last_processing_result.clone()),
            batch_size: Some(record.batch_size),
            maximum_batching_window_in_seconds: Some(record.maximum_batching_window_in_seconds),
            starting_position: record.starting_position.clone(),
            starting_position_timestamp: record.starting_position_timestamp.clone(),
            maximum_record_age_in_seconds: record.maximum_record_age_in_seconds,
            bisect_batch_on_function_error: record.bisect_batch_on_function_error,
            maximum_retry_attempts: record.maximum_retry_attempts,
            parallelization_factor: record.parallelization_factor,
            function_response_types: if record.function_response_types.is_empty() {
                None
            } else {
                Some(record.function_response_types.clone())
            },
            filter_criteria: record.filter_criteria.clone(),
        }
    }

    // ---------------------------------------------------------------
    // Internal helpers
    // ---------------------------------------------------------------

    /// Build a `PublishLayerVersionOutput` from a `LayerVersionRecord`.
    #[allow(clippy::cast_possible_wrap)]
    fn build_layer_version_output(ver: &LayerVersionRecord) -> PublishLayerVersionOutput {
        PublishLayerVersionOutput {
            content: Some(LayerVersionContentOutput {
                code_sha256: Some(ver.code_sha256.clone()),
                code_size: Some(ver.code_size as i64),
                ..Default::default()
            }),
            layer_arn: Some(ver.layer_arn.clone()),
            layer_version_arn: Some(ver.layer_version_arn.clone()),
            description: if ver.description.is_empty() {
                None
            } else {
                Some(ver.description.clone())
            },
            created_date: Some(ver.created_date.clone()),
            version: Some(ver.version as i64),
            compatible_runtimes: if ver.compatible_runtimes.is_empty() {
                None
            } else {
                Some(ver.compatible_runtimes.clone())
            },
            license_info: ver.license_info.clone(),
            compatible_architectures: if ver.compatible_architectures.is_empty() {
                None
            } else {
                Some(ver.compatible_architectures.clone())
            },
        }
    }

    // -----------------------------------------------------------------
    // Phase 6: Concurrency
    // -----------------------------------------------------------------

    /// Put (set) reserved concurrency for a function.
    ///
    /// # Errors
    ///
    /// Rejects malformed function references, missing functions and store validation failures.
    pub fn put_function_concurrency(
        &self,
        function_ref: &str,
        reserved: i32,
    ) -> Result<Concurrency, LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;
        let _ = self.get_record(&name)?;

        self.store.update(&name, |rec| {
            rec.reserved_concurrent_executions = Some(reserved);
        })?;

        Ok(Concurrency {
            reserved_concurrent_executions: Some(reserved),
        })
    }

    /// Get reserved concurrency for a function.
    ///
    /// # Errors
    ///
    /// Rejects malformed function references and missing functions.
    pub fn get_function_concurrency(
        &self,
        function_ref: &str,
    ) -> Result<Concurrency, LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;
        let record = self.get_record(&name)?;
        Ok(Concurrency {
            reserved_concurrent_executions: record.reserved_concurrent_executions,
        })
    }

    /// Delete reserved concurrency for a function.
    ///
    /// # Errors
    ///
    /// Rejects malformed function references, missing functions and store validation failures.
    pub fn delete_function_concurrency(
        &self,
        function_ref: &str,
    ) -> Result<(), LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;
        let _ = self.get_record(&name)?;
        self.store.update(&name, |rec| {
            rec.reserved_concurrent_executions = None;
        })?;
        Ok(())
    }

    // -----------------------------------------------------------------
    // Phase 6: Event Invoke Config
    // -----------------------------------------------------------------

    /// Put (create/replace) an event invoke config for a function qualifier.
    ///
    /// # Errors
    ///
    /// Rejects malformed references/qualifiers, missing functions and store validation failures.
    pub fn put_function_event_invoke_config(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
        input: &EventInvokeConfigInput,
    ) -> Result<FunctionEventInvokeConfig, LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let qualifier = qualifier.or(ref_qualifier.as_deref()).unwrap_or("$LATEST");
        crate::resolver::Qualifier::parse(qualifier)?;
        let record = self.get_record(&name)?;
        let fn_arn = self.build_qualified_arn(&name, qualifier);
        let now = chrono::Utc::now();
        let now_iso = now.format("%Y-%m-%dT%H:%M:%S%.3f%z").to_string();
        let epoch_millis = millis_to_f64(now.timestamp_millis());

        let config_record = EventInvokeConfigRecord {
            function_arn: fn_arn.clone(),
            qualifier: qualifier.to_owned(),
            maximum_retry_attempts: input.maximum_retry_attempts,
            maximum_event_age_in_seconds: input.maximum_event_age_in_seconds,
            last_modified: now_iso,
            destination_config: input.destination_config.clone(),
        };

        drop(record);
        self.store.update(&name, |rec| {
            rec.event_invoke_configs
                .insert(qualifier.to_owned(), config_record.clone());
        })?;

        Ok(build_event_invoke_config(&config_record, epoch_millis))
    }

    /// Get an event invoke config for a function qualifier.
    ///
    /// # Errors
    ///
    /// Rejects malformed references/qualifiers, missing functions and absent event invoke
    /// configurations.
    pub fn get_function_event_invoke_config(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
    ) -> Result<FunctionEventInvokeConfig, LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let qualifier = qualifier.or(ref_qualifier.as_deref()).unwrap_or("$LATEST");
        crate::resolver::Qualifier::parse(qualifier)?;
        let record = self.get_record(&name)?;

        let config_record = record.event_invoke_configs.get(qualifier).ok_or_else(|| {
            LambdaServiceError::EventInvokeConfigNotFound {
                function_name: name.clone(),
                qualifier: qualifier.to_owned(),
            }
        })?;

        let epoch_millis = parse_epoch_millis(&config_record.last_modified);

        Ok(build_event_invoke_config(config_record, epoch_millis))
    }

    /// Update (merge) an event invoke config for a function qualifier.
    ///
    /// # Errors
    ///
    /// Rejects malformed references/qualifiers, missing functions or resulting records
    /// that fail store validation. An absent configuration is created before merging.
    pub fn update_function_event_invoke_config(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
        input: &EventInvokeConfigInput,
    ) -> Result<FunctionEventInvokeConfig, LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let qualifier = qualifier.or(ref_qualifier.as_deref()).unwrap_or("$LATEST");
        crate::resolver::Qualifier::parse(qualifier)?;
        let _ = self.get_record(&name)?;
        let fn_arn = self.build_qualified_arn(&name, qualifier);
        let now = chrono::Utc::now();
        let now_iso = now.format("%Y-%m-%dT%H:%M:%S%.3f%z").to_string();
        let epoch_millis = millis_to_f64(now.timestamp_millis());

        let result = self.store.update(&name, |rec| {
            let entry = rec
                .event_invoke_configs
                .entry(qualifier.to_owned())
                .or_insert_with(|| EventInvokeConfigRecord {
                    function_arn: fn_arn.clone(),
                    qualifier: qualifier.to_owned(),
                    maximum_retry_attempts: None,
                    maximum_event_age_in_seconds: None,
                    last_modified: now_iso.clone(),
                    destination_config: None,
                });

            if let Some(v) = input.maximum_retry_attempts {
                entry.maximum_retry_attempts = Some(v);
            }
            if let Some(v) = input.maximum_event_age_in_seconds {
                entry.maximum_event_age_in_seconds = Some(v);
            }
            if let Some(ref dc) = input.destination_config {
                entry.destination_config = Some(dc.clone());
            }
            entry.last_modified.clone_from(&now_iso);
            entry.clone()
        })?;

        Ok(build_event_invoke_config(&result, epoch_millis))
    }

    /// Delete an event invoke config for a function qualifier.
    ///
    /// # Errors
    ///
    /// Rejects malformed references/qualifiers, missing functions and store validation failures.
    /// Deleting an absent event invoke configuration succeeds.
    pub fn delete_function_event_invoke_config(
        &self,
        function_ref: &str,
        qualifier: Option<&str>,
    ) -> Result<(), LambdaServiceError> {
        let (name, ref_qualifier) = resolve_function_ref(function_ref)?;
        let qualifier = qualifier.or(ref_qualifier.as_deref()).unwrap_or("$LATEST");
        crate::resolver::Qualifier::parse(qualifier)?;
        let _ = self.get_record(&name)?;

        self.store.update(&name, |rec| {
            rec.event_invoke_configs.remove(qualifier);
        })?;
        Ok(())
    }

    /// List all event invoke configs for a function.
    ///
    /// # Errors
    ///
    /// Rejects malformed function references and missing functions.
    pub fn list_function_event_invoke_configs(
        &self,
        function_ref: &str,
    ) -> Result<Vec<FunctionEventInvokeConfig>, LambdaServiceError> {
        let (name, _) = resolve_function_ref(function_ref)?;
        let record = self.get_record(&name)?;

        let configs: Vec<FunctionEventInvokeConfig> = record
            .event_invoke_configs
            .values()
            .map(|cr| {
                let epoch_millis = parse_epoch_millis(&cr.last_modified);
                build_event_invoke_config(cr, epoch_millis)
            })
            .collect();

        Ok(configs)
    }

    /// Build a qualified ARN for a function + qualifier.
    fn build_qualified_arn(&self, function_name: &str, qualifier: &str) -> String {
        function_version_arn(
            &self.config.default_region,
            &self.config.account_id,
            function_name,
            qualifier,
        )
    }

    /// Get a function record by name, returning `FunctionNotFound` if absent.
    fn get_record(&self, name: &str) -> Result<FunctionRecord, LambdaServiceError> {
        self.store
            .get(name)?
            .ok_or(LambdaServiceError::FunctionNotFound {
                name: name.to_owned(),
            })
    }

    /// Process code input (inline zip, S3 package, or image URI), returning
    /// code metadata.
    ///
    /// S3 packages are downloaded through the configured [`S3CodeFetcher`] and
    /// stored via the same path as inline `ZipFile`, so downstream validation,
    /// checksum computation, and executor behavior are identical.
    fn validate_docker_zip_settings(
        &self,
        runtime: Option<&str>,
        handler: Option<&str>,
        architecture: Architecture,
    ) -> Result<(), LambdaServiceError> {
        if self.config.executor != ExecutorBackend::Docker {
            return Ok(());
        }
        validate_provided_settings(runtime, handler)?;
        self.executor
            .zip_available(architecture)
            .map_err(|error| match error {
                ExecutorError::Unsupported(_) => {
                    invalid_parameter("Docker ZIP source or architecture is unavailable")
                }
                other => other.into(),
            })
    }

    async fn validate_docker_zip_candidate(
        &self,
        code: &ProcessedCode<'_>,
        architecture: Architecture,
    ) -> Result<(), LambdaServiceError> {
        if self.config.executor != ExecutorBackend::Docker {
            return Ok(());
        }
        let ProcessedCode::Zip(staged) = code else {
            return Ok(());
        };
        #[cfg(unix)]
        {
            DockerCodeArchive::prepare(
                staged.artifact().clone(),
                architecture,
                Instant::now() + CODE_FETCH_TIMEOUT,
            )
            .await
            .map(drop)
            .map_err(|error| match error {
                DockerError::InvalidCode | DockerError::TooLarge | DockerError::Image(_) => {
                    LambdaServiceError::InvalidZipFile {
                        message: "Unsupported provided.al2023 ZIP artifact".into(),
                    }
                }
                DockerError::Busy => LambdaServiceError::TooManyRequests,
                DockerError::Deadline => LambdaServiceError::ResourceNotReady {
                    message: "Docker ZIP validation deadline exceeded".into(),
                },
                _ => LambdaServiceError::DockerNotAvailable,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (staged, architecture);
            Err(LambdaServiceError::DockerNotAvailable)
        }
    }

    async fn process_code<'a>(
        &'a self,
        function_name: &str,
        version: &str,
        source: CodeSource<'_>,
    ) -> Result<ProcessedCode<'a>, LambdaServiceError> {
        let zip_bytes = if let Some(b64) = source.zip_file_b64 {
            use base64::Engine;
            Bytes::from(
                base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|error| LambdaServiceError::InvalidZipFile {
                        message: format!("Invalid base64 encoding: {error}"),
                    })?,
            )
        } else if let Some(bucket) = source.s3_bucket {
            let key = source.s3_key.ok_or_else(|| {
                invalid_parameter("Code.S3Key is required when Code.S3Bucket is provided")
            })?;
            tokio::time::timeout(
                CODE_FETCH_TIMEOUT,
                self.code_fetcher
                    .fetch_code(bucket, key, source.s3_object_version),
            )
            .await
            .map_err(|_| LambdaServiceError::ResourceNotReady {
                message: "Code source fetch deadline exceeded".into(),
            })?
            .map_err(map_s3_code_fetch_error)?
        } else if let Some(reference) = source.image_uri {
            return reference
                .parse()
                .map(ProcessedCode::Image)
                .map_err(|_| invalid_parameter("Invalid ImageUri"));
        } else {
            return Err(invalid_parameter("Deployment code is required"));
        };
        check_code_size(zip_bytes.len())?;
        self.store
            .stage_zip_code(function_name, version, &zip_bytes)
            .await
            .map(ProcessedCode::Zip)
    }

    /// Build a `FunctionConfiguration` from internal records.
    fn build_function_configuration(
        &self,
        record: &FunctionRecord,
        version: &VersionRecord,
    ) -> FunctionConfiguration {
        let arn = if version.version == "$LATEST" {
            record.arn.clone()
        } else {
            function_version_arn(
                &self.config.default_region,
                &self.config.account_id,
                &record.name,
                &version.version,
            )
        };

        let env_response = if version.environment.is_empty() {
            None
        } else {
            Some(EnvironmentResponse {
                variables: Some(version.environment.clone()),
                error: None,
            })
        };

        let vpc_response = version.vpc_config.as_ref().map(|vpc| VpcConfigResponse {
            subnet_ids: vpc.subnet_ids.clone(),
            security_group_ids: vpc.security_group_ids.clone(),
            vpc_id: None,
        });

        let tracing_response = version
            .tracing_config
            .as_ref()
            .map(|tc| TracingConfigResponse {
                mode: tc.mode.clone(),
            });

        let layers = if version.layers.is_empty() {
            None
        } else {
            Some(
                version
                    .layers
                    .iter()
                    .map(|l| Layer {
                        arn: Some(l.clone()),
                        code_size: None,
                        signing_profile_version_arn: None,
                        signing_job_arn: None,
                    })
                    .collect(),
            )
        };

        let image_config_response = version.image_config.as_ref().map(|ic| ImageConfigResponse {
            image_config: Some(ic.clone()),
            error: None,
        });

        let snap_start_response = version.snap_start.as_ref().map(|ss| SnapStartResponse {
            apply_on: ss.apply_on.clone(),
            optimization_status: Some("Off".to_owned()),
        });

        let state_failure = version.deployment.creation_failure();
        FunctionConfiguration {
            function_name: Some(record.name.clone()),
            function_arn: Some(arn),
            runtime: version.runtime.clone(),
            role: Some(version.role.clone()),
            handler: version.handler.clone(),
            #[allow(clippy::cast_possible_wrap)]
            code_size: Some(version.code_size as i64),
            description: if version.description.is_empty() {
                None
            } else {
                Some(version.description.clone())
            },
            timeout: Some(version.timeout),
            memory_size: Some(version.memory_size),
            last_modified: Some(version.last_modified.clone()),
            code_sha256: (!version.code_sha256.is_empty()).then(|| version.code_sha256.clone()),
            version: Some(version.version.clone()),
            environment: env_response,
            vpc_config: vpc_response,
            dead_letter_config: version.dead_letter_config.clone(),
            tracing_config: tracing_response,
            revision_id: Some(version.revision_id.clone()),
            layers,
            state: Some(version.deployment.state().into()),
            state_reason: state_failure.map(|failure| failure.reason().into()),
            state_reason_code: state_failure.map(|failure| failure.code().into()),
            package_type: Some(version.package_type.clone()),
            architectures: Some(version.architectures.clone()),
            ephemeral_storage: Some(EphemeralStorage {
                size: version.ephemeral_storage_size,
            }),
            logging_config: version.logging_config.clone(),
            snap_start: snap_start_response,
            image_config_response,
            last_update_status: Some(version.deployment.update_status().into()),
            last_update_status_reason: version
                .deployment
                .failure()
                .map(|failure| failure.reason().into()),
            last_update_status_reason_code: version
                .deployment
                .failure()
                .map(|failure| failure.code().into()),
        }
    }

    /// Extract function name from a Lambda function ARN.
    fn extract_function_name_from_arn(arn: &str) -> Result<String, LambdaServiceError> {
        // Try ARN parsing first.
        if arn.starts_with("arn:") {
            let (name, _) = resolve_function_ref(arn)?;
            return Ok(name);
        }
        // If it's not an ARN, treat it as a function name.
        Ok(arn.to_owned())
    }
}

/// Reject publication before asynchronous image preparation can begin.
fn validate_code_update(
    before: &FunctionRecord,
    input: &UpdateFunctionCodeInput,
    code_source: CodeSource<'_>,
) -> Result<Architecture, LambdaServiceError> {
    // Validate that some code source is provided.
    if code_source.zip_file_b64.is_none()
        && code_source.image_uri.is_none()
        && code_source.s3_bucket.is_none()
    {
        return Err(LambdaServiceError::InvalidParameter {
            message: "Provide at least one of ZipFile, S3Bucket, or ImageUri.".to_owned(),
        });
    }

    check_revision(input.revision_id.as_deref(), &before.latest.revision_id)?;
    before.latest.deployment.ensure_mutable()?;
    validate_image_publication(&before.latest.package_type, input.publish.unwrap_or(false))?;
    if (before.latest.package_type == "Zip" && code_source.image_uri.is_some())
        || (before.latest.package_type == "Image" && code_source.image_uri.is_none())
    {
        return Err(invalid_parameter("Deployment package type cannot change"));
    }
    if input.architectures.as_ref().is_some_and(|architectures| {
        architectures.len() != 1
            || architectures
                .iter()
                .any(|architecture| architecture != "arm64" && architecture != "x86_64")
    }) {
        return Err(invalid_parameter(
            "Exactly one supported architecture is required",
        ));
    }
    match input
        .architectures
        .as_ref()
        .and_then(|values| values.first())
    {
        Some(value) => value
            .parse()
            .map_err(|_| invalid_parameter("Invalid architecture")),
        None => validate_execution_settings(&before.latest),
    }
}

fn mutable_function_name(reference: &str) -> Result<String, LambdaServiceError> {
    let (name, qualifier) = resolve_function_ref(reference)?;
    if qualifier.as_deref().is_some_and(|value| value != "$LATEST") {
        return Err(invalid_parameter(
            "Only the unpublished function configuration can be updated",
        ));
    }
    Ok(name)
}

fn check_staged_revision(
    record: &FunctionRecord,
    before: &FunctionRecord,
) -> Result<(), LambdaServiceError> {
    if record.resource_id != before.resource_id
        || record.latest.revision_id != before.latest.revision_id
    {
        return Err(LambdaServiceError::ResourceConflict {
            message: "Function changed while deployment was staged".into(),
        });
    }
    Ok(())
}

fn validate_image_publication(package_type: &str, publish: bool) -> Result<(), LambdaServiceError> {
    if package_type == "Image" && publish {
        return Err(invalid_parameter(
            "Image deployment requires a separate PublishVersion after successful preparation",
        ));
    }
    Ok(())
}

fn validate_configuration_update(
    input: &UpdateFunctionConfigurationInput,
) -> Result<(), LambdaServiceError> {
    // Validate handler length (Appendix C: max 128 chars).
    if let Some(ref handler) = input.handler {
        if handler.len() > 128 {
            return Err(LambdaServiceError::InvalidParameter {
                message: "Handler must be at most 128 characters".to_owned(),
            });
        }
    }
    // Validate description length (Appendix C: max 256 chars).
    if let Some(ref desc) = input.description {
        if desc.len() > 256 {
            return Err(LambdaServiceError::InvalidParameter {
                message: "Description must be at most 256 characters".to_owned(),
            });
        }
    }
    // Validate timeout (Appendix C: 1-900 seconds).
    if let Some(timeout) = input.timeout {
        if !(1..=900).contains(&timeout) {
            return Err(LambdaServiceError::InvalidParameter {
                message: "Timeout must be between 1 and 900 seconds".to_owned(),
            });
        }
    }
    // Validate memory size (Appendix C: 128-10240 MB).
    if let Some(memory) = input.memory_size {
        if !(128..=10_240).contains(&memory) {
            return Err(LambdaServiceError::InvalidParameter {
                message: "Memory size must be between 128 and 10240 MB".to_owned(),
            });
        }
    }
    // Validate ephemeral storage (Appendix C: 512-10240 MB).
    if let Some(ref ephemeral) = input.ephemeral_storage {
        if !(512..=10_240).contains(&ephemeral.size) {
            return Err(LambdaServiceError::InvalidParameter {
                message: "Ephemeral storage must be between 512 and 10240 MB".to_owned(),
            });
        }
    }
    // Validate environment variables total size (Appendix C: 4 KB).
    if let Some(ref env) = input.environment {
        if let Some(ref vars) = env.variables {
            let total_size: usize = vars.iter().map(|(k, v)| k.len() + v.len()).sum();
            if total_size > 4096 {
                return Err(LambdaServiceError::InvalidParameter {
                    message: "Environment variables total size exceeds 4 KB limit".to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// Get current time as an ISO 8601 string in AWS Lambda format.
pub(crate) fn now_iso8601() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3f+0000")
        .to_string()
}

/// Convert an `i64` millis timestamp to `f64` for the API response.
///
/// The AWS Lambda API returns `LastModified` as epoch milliseconds in a float.
/// Precision loss is acceptable since timestamps fit well within f64 mantissa range
/// for any reasonable date (up to year ~285,000).
#[allow(clippy::cast_precision_loss)]
fn millis_to_f64(millis: i64) -> f64 {
    millis as f64
}

/// Parse an ISO 8601 timestamp string into epoch millis as `f64`.
fn parse_epoch_millis(iso: &str) -> f64 {
    chrono::DateTime::parse_from_str(iso, "%Y-%m-%dT%H:%M:%S%.3f%z")
        .map_or(0.0, |dt| millis_to_f64(dt.timestamp_millis()))
}

/// Convert an `EventInvokeConfigRecord` to the output type.
fn build_event_invoke_config(
    record: &EventInvokeConfigRecord,
    epoch_millis: f64,
) -> FunctionEventInvokeConfig {
    FunctionEventInvokeConfig {
        function_arn: Some(record.function_arn.clone()),
        maximum_retry_attempts: record.maximum_retry_attempts,
        maximum_event_age_in_seconds: record.maximum_event_age_in_seconds,
        last_modified: Some(epoch_millis),
        destination_config: record.destination_config.clone(),
    }
}

/// Validate the mutually-exclusive code inputs for a deployment package.
///
/// Enforces that at most one code source is provided, that S3 locations are
/// complete, and that S3 fields are non-empty and within byte bounds, so
/// invalid combinations fail fast at create/update time instead of
/// surfacing later at invoke.
///
/// # Errors
///
/// Returns [`LambdaServiceError::InvalidParameter`] for empty or oversize S3
/// fields, conflicting code sources, or an S3 key/bucket provided without
/// its counterpart.
fn validate_code_source(source: &CodeSource<'_>) -> Result<(), LambdaServiceError> {
    let has_s3 = source.s3_bucket.is_some() || source.s3_key.is_some();

    if source.zip_file_b64.is_some() && source.s3_bucket.is_some() {
        return Err(invalid_parameter(
            "ZipFile and S3Bucket are mutually exclusive; provide one code source.",
        ));
    }
    if source.image_uri.is_some() && (source.zip_file_b64.is_some() || has_s3) {
        return Err(invalid_parameter(
            "ImageUri cannot be combined with ZipFile or S3Bucket; provide one code source.",
        ));
    }
    if let Some(bucket) = source.s3_bucket {
        if source.s3_key.is_none() {
            return Err(invalid_parameter(
                "Code.S3Key is required when Code.S3Bucket is provided",
            ));
        }
        validate_s3_field("Code.S3Bucket", bucket, MAX_S3_BUCKET_LEN)?;
    }
    if let Some(key) = source.s3_key {
        if source.s3_bucket.is_none() {
            return Err(invalid_parameter(
                "Code.S3Bucket is required when Code.S3Key is provided",
            ));
        }
        validate_s3_field("Code.S3Key", key, MAX_S3_KEY_LEN)?;
    }
    if let Some(version) = source.s3_object_version {
        validate_s3_field("Code.S3ObjectVersion", version, MAX_S3_VERSION_LEN)?;
        // A version only makes sense as part of an S3 location; reject it
        // when it would otherwise be silently ignored.
        if source.s3_bucket.is_none() || source.s3_key.is_none() {
            return Err(invalid_parameter(
                "Code.S3ObjectVersion requires Code.S3Bucket and Code.S3Key",
            ));
        }
    }
    Ok(())
}

/// Reject deployment packages above the zipped size limit before any
/// storage or extraction happens, so oversized packages fail fast instead
/// of materializing onto disk.
fn check_code_size(size_bytes: usize) -> Result<(), LambdaServiceError> {
    if size_bytes > MAX_ZIP_SIZE {
        return Err(LambdaServiceError::InvalidParameter {
            message: format!("Unzipped size must be smaller than {MAX_ZIP_SIZE} bytes"),
        });
    }
    Ok(())
}

/// Reject empty or oversize S3 fields (length caps per AGENTS.md).
fn validate_s3_field(name: &str, value: &str, max_bytes: usize) -> Result<(), LambdaServiceError> {
    if value.is_empty() {
        return Err(invalid_parameter(&format!("{name} must not be empty")));
    }
    if value.len() > max_bytes {
        return Err(invalid_parameter(&format!(
            "{name} must be at most {max_bytes} bytes"
        )));
    }
    Ok(())
}

/// Build an `InvalidParameter` service error.
fn validate_invoke_payload(payload: &[u8], limit: usize) -> Result<(), LambdaServiceError> {
    if payload.len() > limit {
        return Err(LambdaServiceError::RequestTooLarge {
            message: format!("Invocation payload exceeds {limit} bytes"),
        });
    }
    Ok(())
}

fn invalid_parameter(message: &str) -> LambdaServiceError {
    LambdaServiceError::InvalidParameter {
        message: message.to_owned(),
    }
}

/// Map an [`S3CodeFetchError`] to an AWS-compatible Lambda error.
///
/// Mirrors the messages real AWS Lambda returns when it cannot fetch the
/// deployment package from S3.
fn map_s3_code_fetch_error(err: S3CodeFetchError) -> LambdaServiceError {
    let message = match err {
        S3CodeFetchError::BucketNotFound { .. } => "Error occurred while GetObject. S3 Error \
                                                    Code: NoSuchBucket. S3 Error Message: The \
                                                    specified bucket does not exist."
            .to_owned(),
        S3CodeFetchError::ObjectNotFound { .. } => "Error occurred while GetObject. S3 Error \
                                                    Code: NoSuchKey. S3 Error Message: The \
                                                    specified key does not exist."
            .to_owned(),
        S3CodeFetchError::VersionNotFound { .. } => "Error occurred while GetObject. S3 Error \
                                                     Code: NoSuchVersion. S3 Error Message: The \
                                                     specified version does not exist."
            .to_owned(),
        S3CodeFetchError::Internal(source) => {
            format!("Error occurred while GetObject. {source}")
        }
    };
    LambdaServiceError::InvalidParameter { message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct DelayedFetcher {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl S3CodeFetcher for DelayedFetcher {
        async fn fetch_code(
            &self,
            _bucket: &str,
            _key: &str,
            _version: Option<&str>,
        ) -> Result<Bytes, S3CodeFetchError> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(Bytes::from(crate::test_zip::minimal_zip(
                b"conflicting-update",
            )))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_should_bound_a_stalled_code_fetch_without_creating_an_artifact()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let fetcher = Arc::new(DelayedFetcher {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let provider =
            RustackLambda::with_store(FunctionStore::new(root.path()), LambdaConfig::default())
                .with_code_fetcher(fetcher);
        let started = Instant::now();
        assert!(matches!(
            provider
                .create_function(s3_code_input("fetch-timeout"))
                .await,
            Err(LambdaServiceError::ResourceNotReady { .. })
        ));
        assert!(started.elapsed() >= CODE_FETCH_TIMEOUT);
        assert!(provider.store.is_empty());
        assert!(
            tokio::fs::read_dir(root.path())
                .await?
                .next_entry()
                .await?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_should_rollback_staged_code_after_a_real_revision_compare_and_swap_conflict()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let fetcher = Arc::new(DelayedFetcher {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let provider = Arc::new(
            RustackLambda::with_store(FunctionStore::new(root.path()), LambdaConfig::default())
                .with_code_fetcher(fetcher.clone()),
        );
        provider
            .create_function(sample_create_input("conflict"))
            .await?;
        let original = provider.get_record("conflict")?.latest;
        let updating = Arc::clone(&provider);
        let task = tokio::spawn(async move {
            updating
                .update_function_code(
                    "conflict",
                    UpdateFunctionCodeInput {
                        s3_bucket: Some("code-bucket".into()),
                        s3_key: Some("new.zip".into()),
                        ..UpdateFunctionCodeInput::default()
                    },
                )
                .await
        });
        let _cancel = crate::work::CancelOnDrop(task.abort_handle());
        tokio::time::timeout(Duration::from_secs(5), fetcher.started.notified()).await?;
        provider.update_function_configuration(
            "conflict",
            &UpdateFunctionConfigurationInput {
                description: Some("newer configuration".into()),
                ..UpdateFunctionConfigurationInput::default()
            },
        )?;
        fetcher.release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(5), task).await??;
        assert!(matches!(
            result,
            Err(LambdaServiceError::ResourceConflict { .. })
        ));
        let current = provider.get_record("conflict")?.latest;
        assert_eq!(current.code_sha256, original.code_sha256);
        assert_eq!(current.code_path, original.code_path);
        assert_eq!(current.description, "newer configuration");
        let mut entries = tokio::fs::read_dir(root.path()).await?;
        assert!(entries.next_entry().await?.is_some());
        assert!(entries.next_entry().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_should_validate_partial_invocation_account_before_local_resolution() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("scoped"))
            .await
            .unwrap();
        assert!(
            provider
                .resolve_invocation("000000000000:function:scoped", None)
                .is_ok()
        );
        assert!(matches!(
            provider.resolve_invocation("999999999999:function:scoped", None),
            Err(LambdaServiceError::InvalidParameter { .. })
        ));
        assert!(matches!(
            provider.resolve_invocation("999999999999:function:scoped:1", None),
            Err(LambdaServiceError::InvalidParameter { .. })
        ));
    }

    fn test_provider() -> RustackLambda {
        let tmp = tempfile::tempdir().unwrap();
        let store = FunctionStore::new(tmp.path());
        let config = LambdaConfig::default();
        RustackLambda::with_store(store, config)
    }

    fn sample_create_input(name: &str) -> CreateFunctionInput {
        use base64::Engine;
        let zip_data = base64::engine::general_purpose::STANDARD
            .encode(crate::test_zip::minimal_zip(b"fixture"));
        CreateFunctionInput {
            function_name: name.to_owned(),
            runtime: Some("python3.12".to_owned()),
            role: "arn:aws:iam::000000000000:role/test-role".to_owned(),
            handler: Some("index.handler".to_owned()),
            code: rustack_lambda_model::types::FunctionCode {
                zip_file: Some(zip_data),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    async fn artifact_count(path: &std::path::Path) -> usize {
        let mut entries = tokio::fs::read_dir(path).await.unwrap();
        let mut count = 0usize;
        while entries.next_entry().await.unwrap().is_some() {
            count = count.saturating_add(1);
        }
        count
    }

    #[derive(Debug, Default)]
    struct CountingFetcher(std::sync::atomic::AtomicUsize);
    #[async_trait::async_trait]
    impl S3CodeFetcher for CountingFetcher {
        async fn fetch_code(
            &self,
            _: &str,
            _: &str,
            _: Option<&str>,
        ) -> Result<Bytes, S3CodeFetchError> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            Err(S3CodeFetchError::Internal(anyhow::anyhow!(
                "unexpected fetch"
            )))
        }
    }

    #[tokio::test]
    async fn test_should_validate_code_dry_run_without_staging_fetching_or_publishing() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let root = tempfile::tempdir().unwrap();
        let fetcher = Arc::new(CountingFetcher::default());
        let provider =
            RustackLambda::with_store(FunctionStore::new(root.path()), LambdaConfig::default())
                .with_code_fetcher(fetcher.clone());
        provider
            .create_function(sample_create_input("dry-update"))
            .await
            .unwrap();
        let before = serde_json::to_value(provider.export_snapshot()).unwrap();
        let count = artifact_count(root.path()).await;
        for input in [
            UpdateFunctionCodeInput {
                zip_file: Some(STANDARD.encode(b"not an archive")),
                dry_run: Some(true),
                publish: Some(true),
                ..Default::default()
            },
            UpdateFunctionCodeInput {
                s3_bucket: Some("bucket".into()),
                s3_key: Some("missing.zip".into()),
                dry_run: Some(true),
                ..Default::default()
            },
        ] {
            let result = provider
                .update_function_code("dry-update", input)
                .await
                .unwrap();
            assert_eq!(result.version.as_deref(), Some("$LATEST"));
        }
        assert_eq!(
            serde_json::to_value(provider.export_snapshot()).unwrap(),
            before
        );
        assert_eq!(artifact_count(root.path()).await, count);
        assert_eq!(fetcher.0.load(std::sync::atomic::Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn test_should_reject_invalid_or_qualified_code_dry_run_without_mutation() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("dry-invalid"))
            .await
            .unwrap();
        let before = serde_json::to_value(provider.export_snapshot()).unwrap();
        for input in [
            UpdateFunctionCodeInput {
                zip_file: Some("AB==".into()),
                dry_run: Some(true),
                ..Default::default()
            },
            UpdateFunctionCodeInput {
                zip_file: Some("AA==".into()),
                dry_run: Some(true),
                revision_id: Some("stale".into()),
                ..Default::default()
            },
            UpdateFunctionCodeInput {
                zip_file: Some("AA==".into()),
                dry_run: Some(true),
                architectures: Some(Vec::new()),
                ..Default::default()
            },
        ] {
            assert!(
                provider
                    .update_function_code("dry-invalid", input)
                    .await
                    .is_err()
            );
        }
        for reference in ["dry-invalid:1", "dry-invalid:prod"] {
            assert!(
                provider
                    .update_function_code(
                        reference,
                        UpdateFunctionCodeInput {
                            zip_file: Some("AA==".into()),
                            dry_run: Some(true),
                            ..Default::default()
                        }
                    )
                    .await
                    .is_err()
            );
            assert!(
                provider
                    .update_function_configuration(
                        reference,
                        &UpdateFunctionConfigurationInput::default()
                    )
                    .is_err()
            );
        }
        assert_eq!(
            serde_json::to_value(provider.export_snapshot()).unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn test_should_reject_invalid_settings_before_fetching_or_staging_code()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let provider =
            RustackLambda::with_store(FunctionStore::new(root.path()), LambdaConfig::default());
        let mut input = sample_create_input("invalid-env");
        input.environment = Some(rustack_lambda_model::types::Environment {
            variables: Some(HashMap::from([("AWS_REGION".into(), "us-east-1".into())])),
        });
        assert!(matches!(
            provider.create_function(input).await,
            Err(LambdaServiceError::InvalidParameter { .. })
        ));
        let mut input = sample_create_input("invalid-image-config");
        input.image_config = Some(rustack_lambda_model::types::ImageConfig::default());
        assert!(matches!(
            provider.create_function(input).await,
            Err(LambdaServiceError::InvalidParameter { .. })
        ));
        let mut input = s3_code_input("invalid-s3-settings");
        input.timeout = Some(901);
        // The default fetcher is unavailable; InvalidParameter proves it was not called.
        assert!(matches!(
            provider.create_function(input).await,
            Err(LambdaServiceError::InvalidParameter { .. })
        ));
        assert!(provider.store.is_empty());
        assert!(
            tokio::fs::read_dir(root.path())
                .await?
                .next_entry()
                .await?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_should_reject_cross_scope_arns_and_conflicting_invocation_qualifiers()
    -> Result<(), LambdaServiceError> {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("scoped"))
            .await?;
        let arn = provider.get_record("scoped")?.arn;
        for reference in [
            arn.replace("us-east-1", "us-west-2"),
            arn.replace("000000000000", "111111111111"),
            arn.replace("arn:aws:", "arn:aws-cn:"),
        ] {
            assert!(matches!(
                provider
                    .invoke(&reference, None, b"{}", InvokeKind::DryRun)
                    .await,
                Err(LambdaServiceError::InvalidParameter { .. })
            ));
        }
        assert!(matches!(
            provider
                .invoke(
                    &format!("{arn}:$LATEST"),
                    Some("1"),
                    b"{}",
                    InvokeKind::DryRun
                )
                .await,
            Err(LambdaServiceError::InvalidParameter { .. })
        ));
        assert!(matches!(
            provider
                .invoke(
                    &format!("{arn}:$LATEST"),
                    Some("$LATEST"),
                    b"{}",
                    InvokeKind::DryRun
                )
                .await?,
            InvokeOutcome::DryRun
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_should_preserve_invoked_alias_separately_from_resolved_version()
    -> Result<(), LambdaServiceError> {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("qualified"))
            .await?;
        provider.publish_version("qualified", &PublishVersionInput::default())?;
        provider.create_alias(
            "qualified",
            CreateAliasInput {
                name: "prod".into(),
                function_version: "1".into(),
                ..CreateAliasInput::default()
            },
        )?;
        let record = provider.get_record("qualified")?;
        for (qualifier, resolved) in [
            (None, "$LATEST"),
            (Some("$LATEST"), "$LATEST"),
            (Some("prod"), "1"),
            (Some("1"), "1"),
        ] {
            let version = resolve_version(&record, qualifier)?;
            let request = provider
                .build_invoke_request(&record, version, qualifier, b"{}")
                .await?;
            let expected_arn =
                qualifier.map_or_else(|| record.arn.clone(), |q| format!("{}:{q}", record.arn));
            assert_eq!(request.function_arn, expected_arn);
            assert_eq!(request.revision.qualifier, resolved);
            assert_eq!(request.revision.resource_id, record.resource_id);
            assert_eq!(request.revision.revision_id, version.revision_id);
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_should_capture_image_overrides_and_ephemeral_storage_by_value()
    -> Result<(), LambdaServiceError> {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("captured"))
            .await?;
        let record = provider.get_record("captured")?;
        let mut version = record.latest.clone();
        version.ephemeral_storage_size = 2048;
        version.package_type = "Image".into();
        version.runtime = None;
        version.handler = None;
        version.code_path = None;
        version.zip_bytes = None;
        let resolved = crate::artifact::ResolvedImage::fixture(Architecture::X86_64);
        version.image_uri = Some(resolved.metadata().requested_reference.as_str().into());
        version.code_sha256 = resolved
            .code_sha256()
            .map_err(|_| invalid_parameter("Invalid unit image hash"))?;
        version.code_size = resolved.metadata().size_bytes;
        version.image = ImageArtifact::Pinned(crate::artifact::PinnedImage::fixture(resolved));
        version.image_config = Some(rustack_lambda_model::types::ImageConfig {
            entry_point: Some(vec!["/custom/entrypoint".into()]),
            command: Some(vec![]),
            working_directory: Some("/function".into()),
        });
        let request = provider
            .build_invoke_request(&record, &version, None, b"{\"value\":1}")
            .await?;
        version.ephemeral_storage_size = 4096;
        version.image_config = None;
        assert_eq!(request.revision.ephemeral_storage_mb, 2048);
        let image = request
            .revision
            .image_config
            .as_ref()
            .ok_or_else(|| invalid_parameter("Image configuration was lost"))?;
        assert_eq!(
            image.entry_point.as_deref(),
            Some(["/custom/entrypoint".to_owned()].as_slice())
        );
        assert_eq!(image.command.as_deref(), Some([].as_slice()));
        assert_eq!(image.working_directory.as_deref(), Some("/function"));
        assert_eq!(request.payload, Bytes::from_static(b"{\"value\":1}"));
        assert_ne!(
            request.revision.ephemeral_storage_mb,
            version.ephemeral_storage_size
        );
        assert!(version.image_config.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_should_reject_image_create_publication_before_inserting_a_resource() {
        let provider = test_provider();
        let mut input = sample_create_input("image-publish");
        input.package_type = Some("Image".into());
        input.runtime = None;
        input.handler = None;
        input.code = rustack_lambda_model::types::FunctionCode {
            image_uri: Some("worker:v1".into()),
            ..Default::default()
        };
        input.publish = Some(true);
        assert!(matches!(
            provider.create_function(input).await,
            Err(LambdaServiceError::InvalidParameter { .. })
        ));
        assert!(!provider.store.contains("image-publish").unwrap());
    }

    #[tokio::test]
    async fn test_should_capture_and_retain_only_live_image_availability()
    -> Result<(), LambdaServiceError> {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("image-lease"))
            .await?;
        let record = provider.get_record("image-lease")?;
        let mut version = record.latest.clone();
        version.package_type = "Image".into();
        version.runtime = None;
        version.handler = None;
        version.code_path = None;
        version.zip_bytes = None;
        let resolved = crate::artifact::ResolvedImage::fixture(Architecture::X86_64);
        version.image_uri = Some(resolved.metadata().requested_reference.as_str().into());
        version.code_sha256 = resolved
            .code_sha256()
            .map_err(|_| invalid_parameter("Unit image hash"))?;
        version.code_size = resolved.metadata().size_bytes;
        version.image = ImageArtifact::Restored(resolved.clone());
        assert!(matches!(
            provider
                .build_invoke_request(&record, &version, None, b"{}")
                .await,
            Err(LambdaServiceError::ResourceNotReady { .. })
        ));
        let (release, released) = tokio::sync::watch::channel(());
        let (stop, stopping) = tokio::sync::watch::channel(false);
        version.image = ImageArtifact::Pinned(crate::artifact::PinnedImage::new(
            resolved,
            version
                .code_size
                .try_into()
                .map_err(|_| invalid_parameter("Unit image size"))?,
            release,
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            stopping,
        ));
        let request = provider
            .build_invoke_request(&record, &version, None, b"{}")
            .await?;
        let hash = version.code_sha256.clone();
        version.code_sha256 = "tampered".into();
        assert!(matches!(
            provider
                .build_invoke_request(&record, &version, None, b"{}")
                .await,
            Err(LambdaServiceError::InvalidParameter { .. })
        ));
        version.code_sha256 = hash;
        stop.send_replace(true);
        assert!(matches!(
            provider
                .build_invoke_request(&record, &version, None, b"{}")
                .await,
            Err(LambdaServiceError::ResourceNotReady { .. })
        ));
        drop(version);
        assert!(
            !released
                .has_changed()
                .map_err(|_| invalid_parameter("Lease lost before request"))?
        );
        assert!(matches!(
            request.revision.artifact,
            DeploymentArtifact::Image(_)
        ));
        drop(request);
        assert!(released.has_changed().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_should_reject_unresolved_or_inconsistent_artifacts_before_work_admission()
    -> Result<(), LambdaServiceError> {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("artifact-capture"))
            .await?;
        let record = provider.get_record("artifact-capture")?;
        let mut invalid_zip = record.latest.clone();
        invalid_zip.code_sha256 = "different".into();
        assert!(matches!(
            provider
                .build_invoke_request(&record, &invalid_zip, None, b"{}")
                .await,
            Err(LambdaServiceError::InvalidParameter { .. })
        ));
        let mut image = record.latest.clone();
        image.package_type = "Image".into();
        image.runtime = None;
        image.handler = None;
        image.zip_bytes = None;
        image.code_path = None;
        let resolved = crate::artifact::ResolvedImage::fixture(Architecture::X86_64);
        image.image_uri = Some(resolved.metadata().requested_reference.as_str().into());
        assert!(matches!(
            provider
                .build_invoke_request(&record, &image, None, b"{}")
                .await,
            Err(LambdaServiceError::ResourceNotReady { .. })
        ));
        image.image = ImageArtifact::Restored(resolved);
        image.architectures = vec!["arm64".into()];
        assert!(matches!(
            provider
                .build_invoke_request(&record, &image, None, b"{}")
                .await,
            Err(LambdaServiceError::InvalidParameter { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_should_create_and_get_function() {
        let provider = test_provider();

        let config = provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();
        assert_eq!(config.function_name, Some("my-func".to_owned()));
        assert_eq!(config.runtime, Some("python3.12".to_owned()));
        assert_eq!(config.state, Some("Active".to_owned()));

        let output = provider.get_function("my-func", None).unwrap();
        assert_eq!(
            output.configuration.as_ref().unwrap().function_name,
            Some("my-func".to_owned()),
        );
    }

    // ------------------------------------------------------------------
    // S3 code packages (issue #34)
    // ------------------------------------------------------------------

    /// Test double for the S3 code fetcher seam.
    #[derive(Debug)]
    enum FakeFetchResult {
        Ok(Bytes),
        BucketNotFound,
        ObjectNotFound,
        VersionNotFound,
    }

    #[derive(Debug)]
    struct FakeCodeFetcher(FakeFetchResult);

    #[async_trait::async_trait]
    impl S3CodeFetcher for FakeCodeFetcher {
        async fn fetch_code(
            &self,
            _bucket: &str,
            _key: &str,
            _version: Option<&str>,
        ) -> Result<Bytes, S3CodeFetchError> {
            match &self.0 {
                FakeFetchResult::Ok(bytes) => Ok(bytes.clone()),
                FakeFetchResult::BucketNotFound => Err(S3CodeFetchError::BucketNotFound {
                    bucket: "b".to_owned(),
                }),
                FakeFetchResult::ObjectNotFound => Err(S3CodeFetchError::ObjectNotFound {
                    bucket: "b".to_owned(),
                    key: "k".to_owned(),
                }),
                FakeFetchResult::VersionNotFound => Err(S3CodeFetchError::VersionNotFound {
                    bucket: "b".to_owned(),
                    key: "k".to_owned(),
                    version: "v".to_owned(),
                }),
            }
        }
    }

    fn s3_code_input(name: &str) -> CreateFunctionInput {
        CreateFunctionInput {
            function_name: name.to_owned(),
            runtime: Some("python3.12".to_owned()),
            role: "arn:aws:iam::000000000000:role/test-role".to_owned(),
            handler: Some("index.handler".to_owned()),
            code: rustack_lambda_model::types::FunctionCode {
                s3_bucket: Some("code-bucket".to_owned()),
                s3_key: Some("demo.zip".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn provider_with_fetcher(fetcher: FakeCodeFetcher) -> RustackLambda {
        test_provider().with_code_fetcher(Arc::new(fetcher))
    }

    #[tokio::test]
    async fn test_should_create_function_with_s3_code() {
        let provider = provider_with_fetcher(FakeCodeFetcher(FakeFetchResult::Ok(Bytes::from(
            crate::test_zip::minimal_zip(b"s3-code"),
        ))));

        let config = provider
            .create_function(s3_code_input("s3-func"))
            .await
            .unwrap();
        assert_eq!(config.function_name, Some("s3-func".to_owned()));
        assert_eq!(config.state, Some("Active".to_owned()));
        // The downloaded package must populate the code metadata exactly like
        // an inline ZipFile package.
        assert!(config.code_sha256.is_some());
        let sha = config.code_sha256.as_ref().unwrap();
        assert!(!sha.is_empty(), "code_sha256 must be populated");
        assert!(
            config.code_size.unwrap_or(0) > 0,
            "code_size must be populated"
        );

        // The function is invokable: the record carries the zip bytes.
        let record = provider.get_record("s3-func").unwrap();
        assert!(record.latest.code_path.is_some(), "code_path must be set");
        assert_eq!(
            record.latest.zip_bytes.as_deref(),
            Some(crate::test_zip::minimal_zip(b"s3-code").as_slice()),
        );
    }

    #[tokio::test]
    async fn test_should_fail_create_function_when_s3_bucket_missing() {
        let provider = provider_with_fetcher(FakeCodeFetcher(FakeFetchResult::BucketNotFound));
        let err = provider
            .create_function(s3_code_input("s3-func"))
            .await
            .expect_err("missing bucket must fail");
        let message = err.to_string();
        assert!(message.contains("NoSuchBucket"), "got: {message}");
        assert!(
            provider.get_record("s3-func").is_err(),
            "no record should exist"
        );
    }

    #[tokio::test]
    async fn test_should_fail_create_function_when_s3_object_missing() {
        let provider = provider_with_fetcher(FakeCodeFetcher(FakeFetchResult::ObjectNotFound));
        let err = provider
            .create_function(s3_code_input("s3-func"))
            .await
            .expect_err("missing object must fail");
        let message = err.to_string();
        assert!(message.contains("NoSuchKey"), "got: {message}");
    }

    #[tokio::test]
    async fn test_should_fail_create_function_when_s3_version_missing() {
        let provider = provider_with_fetcher(FakeCodeFetcher(FakeFetchResult::VersionNotFound));
        let mut input = s3_code_input("s3-func");
        input.code.s3_object_version = Some("nope".to_owned());
        let err = provider
            .create_function(input)
            .await
            .expect_err("missing version must fail");
        let message = err.to_string();
        assert!(message.contains("NoSuchVersion"), "got: {message}");
    }

    #[tokio::test]
    async fn test_should_reject_empty_s3_bucket() {
        let provider = test_provider();
        let mut input = s3_code_input("s3-func");
        input.code.s3_bucket = Some(String::new());
        let err = provider
            .create_function(input)
            .await
            .expect_err("empty bucket must be rejected");
        let message = err.to_string();
        assert!(message.contains("must not be empty"), "got: {message}");
    }

    #[tokio::test]
    async fn test_should_reject_oversize_s3_key() {
        let provider = test_provider();
        let mut input = s3_code_input("s3-func");
        input.code.s3_key = Some("x".repeat(1025));
        let err = provider
            .create_function(input)
            .await
            .expect_err("oversize key must be rejected");
        let message = err.to_string();
        assert!(message.contains("at most 1024 bytes"), "got: {message}");
    }

    #[tokio::test]
    async fn test_should_reject_image_uri_combined_with_s3_code() {
        let provider = test_provider();
        let mut input = s3_code_input("s3-func");
        input.code.image_uri = Some("dkr.ecr.us-east-1.amazonaws.com/fn:latest".to_owned());
        let err = provider
            .create_function(input)
            .await
            .expect_err("image + s3 must be rejected");
        let message = err.to_string();
        assert!(
            message.contains("ImageUri cannot be combined"),
            "got: {message}"
        );
    }

    #[tokio::test]
    async fn test_should_reject_image_uri_combined_with_zip_file() {
        let provider = test_provider();
        let mut input = sample_create_input("img-func");
        input.code.image_uri = Some("dkr.ecr.us-east-1.amazonaws.com/fn:latest".to_owned());
        let err = provider
            .create_function(input)
            .await
            .expect_err("image + zip must be rejected");
        let message = err.to_string();
        assert!(
            message.contains("ImageUri cannot be combined"),
            "got: {message}"
        );
    }

    #[tokio::test]
    async fn test_should_reject_zip_file_and_s3_bucket_together() {
        use base64::Engine;

        let provider = test_provider();
        let mut input = s3_code_input("s3-func");
        input.code.zip_file = Some(
            base64::engine::general_purpose::STANDARD
                .encode(crate::test_zip::minimal_zip(b"fixture")),
        );
        let err = provider
            .create_function(input)
            .await
            .expect_err("zip + s3 must be rejected");
        let message = err.to_string();
        assert!(message.contains("mutually exclusive"), "got: {message}");
    }

    #[tokio::test]
    async fn test_should_require_s3_key_when_bucket_provided() {
        let provider = test_provider();
        let mut input = s3_code_input("s3-func");
        input.code.s3_key = None;
        let err = provider
            .create_function(input)
            .await
            .expect_err("missing s3 key must be rejected");
        let message = err.to_string();
        assert!(message.contains("S3Key is required"), "got: {message}");
    }

    #[tokio::test]
    async fn test_should_require_s3_bucket_when_key_provided() {
        let provider = test_provider();
        let mut input = s3_code_input("s3-func");
        input.code.s3_bucket = None;
        let err = provider
            .create_function(input)
            .await
            .expect_err("s3 key without bucket must be rejected");
        let message = err.to_string();
        assert!(message.contains("S3Bucket is required"), "got: {message}");
    }

    #[tokio::test]
    async fn test_should_reject_oversize_s3_code_before_storage() {
        // 50 MB zipped limit (Appendix C) — one byte over must fail fast,
        // before any storage or extraction happens.
        let oversized = vec![0u8; 50 * 1024 * 1024 + 1];
        let provider =
            provider_with_fetcher(FakeCodeFetcher(FakeFetchResult::Ok(Bytes::from(oversized))));
        let err = provider
            .create_function(s3_code_input("s3-func"))
            .await
            .expect_err("oversize S3 package must be rejected");
        let message = err.to_string();
        assert!(
            message.contains("Unzipped size must be smaller"),
            "got: {message}"
        );
        assert!(
            provider.get_record("s3-func").is_err(),
            "no record should exist for an oversized package",
        );
    }

    #[tokio::test]
    async fn test_should_reject_oversize_s3_code_on_update() {
        let oversized = vec![0u8; 50 * 1024 * 1024 + 1];
        let provider =
            provider_with_fetcher(FakeCodeFetcher(FakeFetchResult::Ok(Bytes::from(oversized))));
        provider
            .create_function(sample_create_input("s3-func"))
            .await
            .unwrap();
        let err = provider
            .update_function_code(
                "s3-func",
                rustack_lambda_model::input::UpdateFunctionCodeInput {
                    s3_bucket: Some("code-bucket".to_owned()),
                    s3_key: Some("demo.zip".to_owned()),
                    ..Default::default()
                },
            )
            .await
            .expect_err("oversize update must be rejected");
        let message = err.to_string();
        assert!(
            message.contains("Unzipped size must be smaller"),
            "got: {message}"
        );
    }

    #[tokio::test]
    async fn test_should_reject_s3_version_without_location() {
        let provider = test_provider();
        let mut input = s3_code_input("s3-func");
        input.code.s3_bucket = None;
        input.code.s3_key = None;
        input.code.s3_object_version = Some("v1".to_owned());
        let err = provider
            .create_function(input)
            .await
            .expect_err("version without location must be rejected");
        let message = err.to_string();
        assert!(
            message.contains("Code.S3ObjectVersion requires"),
            "got: {message}"
        );
    }

    #[tokio::test]
    async fn test_should_reject_s3_code_when_no_fetcher_configured() {
        // test_provider() uses the default unavailable fetcher.
        let provider = test_provider();
        let err = provider
            .create_function(s3_code_input("s3-func"))
            .await
            .expect_err("S3 code without a fetcher must fail fast");
        let message = err.to_string();
        assert!(
            message.contains("S3 service is not enabled"),
            "got: {message}"
        );
    }

    #[tokio::test]
    async fn test_should_update_function_code_from_s3() {
        let provider = provider_with_fetcher(FakeCodeFetcher(FakeFetchResult::Ok(Bytes::from(
            crate::test_zip::minimal_zip(b"s3-update"),
        ))));
        // Start from an inline zip, then switch to an S3 package.
        provider
            .create_function(sample_create_input("s3-func"))
            .await
            .unwrap();

        let config = provider
            .update_function_code(
                "s3-func",
                rustack_lambda_model::input::UpdateFunctionCodeInput {
                    s3_bucket: Some("code-bucket".to_owned()),
                    s3_key: Some("demo.zip".to_owned()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(config.code_sha256.is_some());
        let sha = config.code_sha256.as_ref().unwrap();
        assert_eq!(
            sha,
            &compute_sha256(&crate::test_zip::minimal_zip(b"s3-update")),
        );
        assert_eq!(
            config.code_size,
            Some(i64::try_from(crate::test_zip::minimal_zip(b"s3-update").len()).unwrap())
        );
    }

    #[tokio::test]
    async fn test_should_return_empty_code_signing_config_when_unset() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let output = provider
            .get_function_code_signing_config("my-func")
            .unwrap();

        assert_eq!(output.function_name, "my-func");
        assert_eq!(output.code_signing_config_arn, "");
    }

    #[tokio::test]
    async fn test_should_return_code_signing_config_when_set() {
        let provider = test_provider();
        let mut input = sample_create_input("my-func");
        input.code_signing_config_arn =
            Some("arn:aws:lambda:us-east-1:000000000000:code-signing-config:csc-123".to_owned());

        provider.create_function(input).await.unwrap();
        let output = provider
            .get_function_code_signing_config("my-func")
            .unwrap();

        assert_eq!(output.function_name, "my-func");
        assert_eq!(
            output.code_signing_config_arn,
            "arn:aws:lambda:us-east-1:000000000000:code-signing-config:csc-123"
        );
    }

    #[tokio::test]
    async fn test_should_reject_duplicate_create() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let err = provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap_err();
        assert!(matches!(err, LambdaServiceError::ResourceConflict { .. }));
    }

    #[tokio::test]
    async fn test_should_get_function_configuration() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let config = provider
            .get_function_configuration("my-func", None)
            .unwrap();
        assert_eq!(config.function_name, Some("my-func".to_owned()));
        assert_eq!(config.handler, Some("index.handler".to_owned()));
    }

    #[tokio::test]
    async fn test_should_update_function_configuration() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let input = UpdateFunctionConfigurationInput {
            timeout: Some(30),
            memory_size: Some(256),
            description: Some("Updated function".to_owned()),
            ..Default::default()
        };

        let config = provider
            .update_function_configuration("my-func", &input)
            .unwrap();
        assert_eq!(config.timeout, Some(30));
        assert_eq!(config.memory_size, Some(256));
        assert_eq!(config.description, Some("Updated function".to_owned()));
    }

    #[tokio::test]
    async fn test_should_update_function_code() {
        use base64::Engine;

        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let new_zip = base64::engine::general_purpose::STANDARD
            .encode(crate::test_zip::minimal_zip(b"new-code"));
        let input = UpdateFunctionCodeInput {
            zip_file: Some(new_zip),
            ..Default::default()
        };

        let config = provider
            .update_function_code("my-func", input)
            .await
            .unwrap();
        assert_eq!(config.function_name, Some("my-func".to_owned()));
        // Code size should change.
        assert!(config.code_size.unwrap() > 0);
    }

    #[tokio::test]
    async fn test_should_delete_function() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        provider.delete_function("my-func", None).await.unwrap();

        let err = provider.get_function("my-func", None).unwrap_err();
        assert!(matches!(err, LambdaServiceError::FunctionNotFound { .. }));
    }

    #[tokio::test]
    async fn test_should_list_functions() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("alpha"))
            .await
            .unwrap();
        provider
            .create_function(sample_create_input("bravo"))
            .await
            .unwrap();

        let output = provider.list_functions(None, None);
        assert_eq!(output.functions.as_ref().unwrap().len(), 2);
        assert_eq!(
            output.functions.as_ref().unwrap()[0].function_name,
            Some("alpha".to_owned()),
        );
    }

    #[tokio::test]
    async fn test_should_invoke_dry_run() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let outcome = provider
            .invoke("my-func", None, b"{}", InvokeKind::DryRun)
            .await
            .unwrap();
        assert!(matches!(outcome, InvokeOutcome::DryRun));
    }

    #[tokio::test]
    async fn test_should_reject_sync_execution_when_disabled() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let error = provider
            .invoke("my-func", None, b"{}", InvokeKind::RequestResponse)
            .await
            .unwrap_err();
        assert!(matches!(error, LambdaServiceError::ResourceNotReady { .. }));
    }

    #[tokio::test]
    async fn test_should_reject_event_before_acceptance_when_disabled() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let error = provider
            .invoke("my-func", None, b"{}", InvokeKind::Event)
            .await
            .unwrap_err();
        assert!(matches!(error, LambdaServiceError::ResourceNotReady { .. }));
    }

    #[tokio::test]
    async fn test_should_error_on_nonexistent_function() {
        let provider = test_provider();
        let err = provider.get_function("nonexistent", None).unwrap_err();
        assert!(matches!(err, LambdaServiceError::FunctionNotFound { .. }));
    }

    #[tokio::test]
    async fn test_should_reject_create_without_code() {
        let provider = test_provider();
        let input = CreateFunctionInput {
            function_name: "my-func".to_owned(),
            runtime: Some("python3.12".to_owned()),
            role: "arn:aws:iam::000000000000:role/test-role".to_owned(),
            handler: Some("index.handler".to_owned()),
            code: rustack_lambda_model::types::FunctionCode::default(),
            ..Default::default()
        };
        let err = provider.create_function(input).await.unwrap_err();
        assert!(matches!(err, LambdaServiceError::InvalidParameter { .. }));
    }

    #[tokio::test]
    async fn test_should_reject_create_without_runtime_for_zip() {
        use base64::Engine;
        let provider = test_provider();
        let zip_data = base64::engine::general_purpose::STANDARD
            .encode(crate::test_zip::minimal_zip(b"fixture"));
        let input = CreateFunctionInput {
            function_name: "my-func".to_owned(),
            runtime: None,
            role: "arn:aws:iam::000000000000:role/test-role".to_owned(),
            handler: Some("index.handler".to_owned()),
            code: rustack_lambda_model::types::FunctionCode {
                zip_file: Some(zip_data),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = provider.create_function(input).await.unwrap_err();
        assert!(matches!(err, LambdaServiceError::InvalidParameter { .. }));
    }

    #[tokio::test]
    async fn test_should_reject_update_code_without_source() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let input = UpdateFunctionCodeInput::default();
        let err = provider
            .update_function_code("my-func", input)
            .await
            .unwrap_err();
        assert!(matches!(err, LambdaServiceError::InvalidParameter { .. }));
    }

    #[tokio::test]
    async fn test_should_publish_on_create() {
        let provider = test_provider();
        let mut input = sample_create_input("my-func");
        input.publish = Some(true);

        let config = provider.create_function(input).await.unwrap();
        // When publish=true, the returned config should be version "1".
        assert_eq!(config.version, Some("1".to_owned()));

        // The function should have version 1 in versions.
        let versions = provider
            .list_versions_by_function("my-func", None, None)
            .unwrap();
        assert_eq!(versions.versions.as_ref().unwrap().len(), 2); // $LATEST + 1
    }

    #[tokio::test]
    async fn test_should_reject_alias_to_nonexistent_version() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let input = CreateAliasInput {
            name: "prod".to_owned(),
            function_version: "99".to_owned(),
            ..Default::default()
        };
        let err = provider.create_alias("my-func", input).unwrap_err();
        assert!(matches!(err, LambdaServiceError::VersionNotFound { .. }));
    }

    #[tokio::test]
    async fn test_should_reject_duplicate_permission_sid() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let input = AddPermissionInput {
            statement_id: Some("stmt-1".to_owned()),
            action: Some("lambda:InvokeFunction".to_owned()),
            principal: Some("s3.amazonaws.com".to_owned()),
            ..Default::default()
        };
        provider.add_permission("my-func", None, &input).unwrap();

        // Adding same SID again should fail.
        let err = provider
            .add_permission("my-func", None, &input)
            .unwrap_err();
        assert!(matches!(err, LambdaServiceError::ResourceConflict { .. }));
    }

    // ---- Layer operation tests ----

    #[test]
    fn test_should_publish_and_get_layer_version() {
        use base64::Engine;
        let provider = test_provider();
        let zip_data = base64::engine::general_purpose::STANDARD
            .encode(crate::test_zip::minimal_zip(b"layer"));
        let input = PublishLayerVersionInput {
            description: Some("Test layer".to_owned()),
            content: Some(rustack_lambda_model::types::LayerVersionContentInput {
                zip_file: Some(zip_data),
                ..Default::default()
            }),
            compatible_runtimes: Some(vec!["python3.12".to_owned()]),
            ..Default::default()
        };

        let output = provider.publish_layer_version("my-layer", &input).unwrap();
        assert_eq!(output.version, Some(1));
        assert_eq!(output.description, Some("Test layer".to_owned()));
        assert!(
            output
                .layer_arn
                .as_ref()
                .unwrap()
                .contains("layer:my-layer")
        );
        assert!(
            output
                .layer_version_arn
                .as_ref()
                .unwrap()
                .contains("layer:my-layer:1")
        );

        // Get the layer version.
        let get_output = provider.get_layer_version("my-layer", 1).unwrap();
        assert_eq!(get_output.version, Some(1));
        assert_eq!(get_output.description, Some("Test layer".to_owned()));
    }

    #[test]
    fn test_should_publish_multiple_layer_versions() {
        let provider = test_provider();
        let input = PublishLayerVersionInput::default();

        let v1 = provider.publish_layer_version("my-layer", &input).unwrap();
        let v2 = provider.publish_layer_version("my-layer", &input).unwrap();

        assert_eq!(v1.version, Some(1));
        assert_eq!(v2.version, Some(2));
    }

    #[test]
    fn test_should_list_layer_versions() {
        let provider = test_provider();
        let input = PublishLayerVersionInput::default();

        provider.publish_layer_version("my-layer", &input).unwrap();
        provider.publish_layer_version("my-layer", &input).unwrap();
        provider.publish_layer_version("my-layer", &input).unwrap();

        let output = provider
            .list_layer_versions("my-layer", None, None)
            .unwrap();
        assert_eq!(output.layer_versions.as_ref().unwrap().len(), 3);
    }

    #[test]
    fn test_should_list_layers() {
        let provider = test_provider();
        let input = PublishLayerVersionInput::default();

        provider
            .publish_layer_version("alpha-layer", &input)
            .unwrap();
        provider
            .publish_layer_version("bravo-layer", &input)
            .unwrap();

        let output = provider.list_layers(None, None);
        let layers = output.layers.as_ref().unwrap();
        assert_eq!(layers.len(), 2);
        assert_eq!(layers[0].layer_name, Some("alpha-layer".to_owned()),);
        assert_eq!(layers[1].layer_name, Some("bravo-layer".to_owned()),);
    }

    #[test]
    fn test_should_delete_layer_version() {
        let provider = test_provider();
        let input = PublishLayerVersionInput::default();

        provider.publish_layer_version("my-layer", &input).unwrap();
        provider.publish_layer_version("my-layer", &input).unwrap();

        provider.delete_layer_version("my-layer", 1).unwrap();

        // Version 1 should be gone.
        let err = provider.get_layer_version("my-layer", 1);
        assert!(err.is_err());

        // Version 2 should still exist.
        let output = provider.get_layer_version("my-layer", 2).unwrap();
        assert_eq!(output.version, Some(2));
    }

    #[test]
    fn test_should_delete_nonexistent_layer_version_silently() {
        let provider = test_provider();
        // Should not error even if layer doesn't exist.
        provider.delete_layer_version("nonexistent", 99).unwrap();
    }

    #[test]
    fn test_should_add_and_get_layer_version_policy() {
        let provider = test_provider();
        let input = PublishLayerVersionInput::default();
        provider.publish_layer_version("my-layer", &input).unwrap();

        let perm_input = AddLayerVersionPermissionInput {
            statement_id: Some("stmt-1".to_owned()),
            action: Some("lambda:GetLayerVersion".to_owned()),
            principal: Some("*".to_owned()),
            ..Default::default()
        };
        let output = provider
            .add_layer_version_permission("my-layer", 1, &perm_input)
            .unwrap();
        assert!(output.statement.is_some());

        let policy = provider.get_layer_version_policy("my-layer", 1).unwrap();
        assert!(policy.policy.as_ref().unwrap().contains("stmt-1"));
    }

    #[test]
    fn test_should_reject_duplicate_layer_permission_sid() {
        let provider = test_provider();
        let input = PublishLayerVersionInput::default();
        provider.publish_layer_version("my-layer", &input).unwrap();

        let perm_input = AddLayerVersionPermissionInput {
            statement_id: Some("stmt-1".to_owned()),
            action: Some("lambda:GetLayerVersion".to_owned()),
            principal: Some("*".to_owned()),
            ..Default::default()
        };
        provider
            .add_layer_version_permission("my-layer", 1, &perm_input)
            .unwrap();

        let err = provider
            .add_layer_version_permission("my-layer", 1, &perm_input)
            .unwrap_err();
        assert!(matches!(err, LambdaServiceError::ResourceConflict { .. }));
    }

    #[test]
    fn test_should_remove_layer_version_permission() {
        let provider = test_provider();
        let input = PublishLayerVersionInput::default();
        provider.publish_layer_version("my-layer", &input).unwrap();

        let perm_input = AddLayerVersionPermissionInput {
            statement_id: Some("stmt-1".to_owned()),
            action: Some("lambda:GetLayerVersion".to_owned()),
            principal: Some("*".to_owned()),
            ..Default::default()
        };
        provider
            .add_layer_version_permission("my-layer", 1, &perm_input)
            .unwrap();

        provider
            .remove_layer_version_permission("my-layer", 1, "stmt-1")
            .unwrap();

        // Policy should now be empty.
        let err = provider.get_layer_version_policy("my-layer", 1);
        assert!(err.is_err());
    }

    #[test]
    fn test_should_get_layer_version_by_arn() {
        let provider = test_provider();
        let input = PublishLayerVersionInput::default();
        provider.publish_layer_version("my-layer", &input).unwrap();

        let arn = "arn:aws:lambda:us-east-1:000000000000:layer:my-layer:1";
        let output = provider.get_layer_version_by_arn(arn).unwrap();
        assert_eq!(output.version, Some(1));
    }

    #[test]
    fn test_should_error_on_empty_layer_name() {
        let provider = test_provider();
        let input = PublishLayerVersionInput::default();
        let err = provider.publish_layer_version("", &input).unwrap_err();
        assert!(matches!(err, LambdaServiceError::InvalidParameter { .. }));
    }

    #[tokio::test]
    async fn test_should_generate_local_function_url() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        let input = CreateFunctionUrlConfigInput {
            auth_type: "NONE".to_owned(),
            ..Default::default()
        };
        let url_config = provider
            .create_function_url_config("my-func", None, input)
            .unwrap();
        let url = url_config.function_url.unwrap();
        assert!(
            url.starts_with("http://localhost:4566/lambda-url/my-func/"),
            "URL should use local format, got: {url}"
        );
    }

    #[tokio::test]
    async fn test_should_paginate_versions() {
        let provider = test_provider();
        provider
            .create_function(sample_create_input("my-func"))
            .await
            .unwrap();

        // Publish 3 versions.
        for _ in 0..3 {
            provider
                .publish_version("my-func", &PublishVersionInput::default())
                .unwrap();
        }

        // Get first page of 2.
        let output = provider
            .list_versions_by_function("my-func", None, Some(2))
            .unwrap();
        assert_eq!(output.versions.as_ref().unwrap().len(), 2);
        assert!(output.next_marker.is_some());

        // Get next page.
        let output2 = provider
            .list_versions_by_function("my-func", output.next_marker.as_deref(), Some(2))
            .unwrap();
        assert_eq!(output2.versions.as_ref().unwrap().len(), 2);
    }

    // ---- Event Source Mapping tests ----

    fn sample_esm_input() -> CreateEventSourceMappingInput {
        CreateEventSourceMappingInput {
            event_source_arn: "arn:aws:sqs:us-east-1:000000000000:my-queue".to_owned(),
            function_name: "my-func".to_owned(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_should_create_event_source_mapping() {
        let provider = test_provider();
        create_test_function(&provider, "my-func").await;

        let config = provider
            .create_event_source_mapping(&sample_esm_input())
            .unwrap();

        assert!(config.uuid.is_some());
        assert_eq!(
            config.event_source_arn.as_deref(),
            Some("arn:aws:sqs:us-east-1:000000000000:my-queue")
        );
        assert!(config.function_arn.is_some());
        assert_eq!(config.state.as_deref(), Some("Enabled"));
        assert_eq!(config.batch_size, Some(10));
        assert_eq!(config.maximum_batching_window_in_seconds, Some(0));
    }

    #[tokio::test]
    async fn test_should_create_esm_disabled() {
        let provider = test_provider();
        create_test_function(&provider, "my-func").await;

        let mut input = sample_esm_input();
        input.enabled = Some(false);
        input.batch_size = Some(50);

        let config = provider.create_event_source_mapping(&input).unwrap();
        assert_eq!(config.state.as_deref(), Some("Disabled"));
        assert_eq!(config.batch_size, Some(50));
    }

    #[tokio::test]
    async fn test_should_reject_esm_for_nonexistent_function() {
        let provider = test_provider();
        let err = provider
            .create_event_source_mapping(&sample_esm_input())
            .unwrap_err();
        assert!(matches!(err, LambdaServiceError::FunctionNotFound { .. }));
    }

    #[test]
    fn test_should_reject_esm_with_empty_event_source_arn() {
        let provider = test_provider();
        let input = CreateEventSourceMappingInput {
            event_source_arn: String::new(),
            function_name: "my-func".to_owned(),
            ..Default::default()
        };
        let err = provider.create_event_source_mapping(&input).unwrap_err();
        assert!(matches!(err, LambdaServiceError::InvalidParameter { .. }));
    }

    #[tokio::test]
    async fn test_should_get_event_source_mapping() {
        let provider = test_provider();
        create_test_function(&provider, "my-func").await;

        let created = provider
            .create_event_source_mapping(&sample_esm_input())
            .unwrap();
        let uuid = created.uuid.as_ref().unwrap();

        let retrieved = provider.get_event_source_mapping(uuid).unwrap();
        assert_eq!(retrieved.uuid.as_deref(), Some(uuid.as_str()));
        assert_eq!(retrieved.batch_size, Some(10));
    }

    #[test]
    fn test_should_error_on_get_nonexistent_esm() {
        let provider = test_provider();
        let err = provider
            .get_event_source_mapping("no-such-uuid")
            .unwrap_err();
        assert!(matches!(
            err,
            LambdaServiceError::EventSourceMappingNotFound { .. }
        ));
    }

    #[tokio::test]
    async fn test_should_update_event_source_mapping() {
        let provider = test_provider();
        create_test_function(&provider, "my-func").await;

        let created = provider
            .create_event_source_mapping(&sample_esm_input())
            .unwrap();
        let uuid = created.uuid.as_ref().unwrap();

        let update_input = UpdateEventSourceMappingInput {
            batch_size: Some(100),
            enabled: Some(false),
            maximum_retry_attempts: Some(3),
            ..Default::default()
        };

        let updated = provider
            .update_event_source_mapping(uuid, &update_input)
            .unwrap();
        assert_eq!(updated.batch_size, Some(100));
        assert_eq!(updated.state.as_deref(), Some("Disabled"));
        assert_eq!(updated.maximum_retry_attempts, Some(3));
    }

    #[test]
    fn test_should_error_on_update_nonexistent_esm() {
        let provider = test_provider();
        let input = UpdateEventSourceMappingInput::default();
        let err = provider
            .update_event_source_mapping("no-such-uuid", &input)
            .unwrap_err();
        assert!(matches!(
            err,
            LambdaServiceError::EventSourceMappingNotFound { .. }
        ));
    }

    #[tokio::test]
    async fn test_should_delete_event_source_mapping() {
        let provider = test_provider();
        create_test_function(&provider, "my-func").await;

        let created = provider
            .create_event_source_mapping(&sample_esm_input())
            .unwrap();
        let uuid = created.uuid.as_ref().unwrap();

        let deleted = provider.delete_event_source_mapping(uuid).unwrap();
        assert_eq!(deleted.state.as_deref(), Some("Deleting"));

        // Should no longer be findable.
        let err = provider.get_event_source_mapping(uuid).unwrap_err();
        assert!(matches!(
            err,
            LambdaServiceError::EventSourceMappingNotFound { .. }
        ));
    }

    #[test]
    fn test_should_error_on_delete_nonexistent_esm() {
        let provider = test_provider();
        let err = provider
            .delete_event_source_mapping("no-such-uuid")
            .unwrap_err();
        assert!(matches!(
            err,
            LambdaServiceError::EventSourceMappingNotFound { .. }
        ));
    }

    #[tokio::test]
    async fn test_should_list_event_source_mappings() {
        let provider = test_provider();
        create_test_function(&provider, "my-func").await;

        // Create 3 mappings.
        for _ in 0..3 {
            provider
                .create_event_source_mapping(&sample_esm_input())
                .unwrap();
        }

        let output = provider.list_event_source_mappings(None, None, None, None);
        assert_eq!(output.event_source_mappings.as_ref().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn test_should_list_esm_with_function_filter() {
        let provider = test_provider();
        create_test_function(&provider, "func-a").await;
        create_test_function(&provider, "func-b").await;

        let input_a = CreateEventSourceMappingInput {
            event_source_arn: "arn:aws:sqs:us-east-1:000000000000:queue".to_owned(),
            function_name: "func-a".to_owned(),
            ..Default::default()
        };
        let input_b = CreateEventSourceMappingInput {
            event_source_arn: "arn:aws:sqs:us-east-1:000000000000:queue".to_owned(),
            function_name: "func-b".to_owned(),
            ..Default::default()
        };

        provider.create_event_source_mapping(&input_a).unwrap();
        provider.create_event_source_mapping(&input_b).unwrap();

        let output = provider.list_event_source_mappings(Some("func-a"), None, None, None);
        assert_eq!(output.event_source_mappings.as_ref().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_should_list_esm_with_pagination() {
        let provider = test_provider();
        create_test_function(&provider, "my-func").await;

        for _ in 0..5 {
            provider
                .create_event_source_mapping(&sample_esm_input())
                .unwrap();
        }

        let page1 = provider.list_event_source_mappings(None, None, None, Some(2));
        assert_eq!(page1.event_source_mappings.as_ref().unwrap().len(), 2);
        assert!(page1.next_marker.is_some());

        let page2 =
            provider.list_event_source_mappings(None, None, page1.next_marker.as_deref(), Some(2));
        assert_eq!(page2.event_source_mappings.as_ref().unwrap().len(), 2);
    }

    /// Helper to create a test function for ESM tests.
    async fn create_test_function(provider: &RustackLambda, name: &str) {
        provider
            .create_function(sample_create_input(name))
            .await
            .unwrap();
    }
}

#[cfg(all(test, unix))]
#[path = "provider/zip_tests.rs"]
pub(crate) mod provided_zip_tests;
