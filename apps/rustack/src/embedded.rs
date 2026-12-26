//! Zero-subprocess, `< 2ms` in-process embedded Rustack gateway for Rust
//! integration tests and white-box + black-box hybrid verification.
//!
//! Unlike [`crate::harness::RustackTestServer`] (which spawns a child binary),
//! [`InProcessRustack`] runs the full [`crate::gateway::GatewayService`] and
//! [`crate::control_plane::ControlPlane`] directly inside the caller's Tokio
//! runtime on an ephemeral loopback port (`127.0.0.1:0`), giving tests direct
//! in-memory access to [`FaultRegistry`], [`PhysicsEngine`], [`TraceStore`],
//! [`LifecycleReport`], atomic reset, and hot snapshots.
//!
//! # Example
//!
//! ```no_run
//! # async fn demo() -> anyhow::Result<()> {
//! use rustack_cli::embedded::InProcessRustack;
//!
//! let server = InProcessRustack::builder()
//!     .enable_faults(true)
//!     .start()
//!     .await?;
//!
//! let endpoint = server.endpoint();
//! assert!(server.lifecycle_report().closed);
//! server.reset();
//! server.shutdown().await?;
//! # Ok(())
//! # }
//! ```

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto::Builder as HttpConnBuilder,
};
use rustack_core::{
    faults::FaultRegistry,
    finops::FinOpsTracker,
    health_guard::BenchmarkHealthGuard,
    iam_eval::{IamEvaluator, IamMode},
    lifecycle::LifecycleReport,
    metrics::GatewayMetrics,
    physics::{PhysicsConfig, PhysicsEngine, PhysicsProfile},
    recorder::{DEFAULT_RECORDER_CAPACITY, RequestRecorder},
    settings::{RuntimeBudgets, RuntimeProfile},
    tenant::NamespaceRegistry,
    trace_ctx::TraceStore,
};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, oneshot},
    task::{JoinHandle, JoinSet},
    time::Instant,
};

#[cfg(feature = "stepfunctions")]
use crate::workflows::WorkflowSupervisor;
use crate::{
    cli_args::parse_services_value,
    control_plane::{AdminSecurity, ControlPlane},
    gateway::GatewayService,
    runtime::RuntimeWorkers,
    server::{Runtime, build_services_with_runtime},
};

/// Builder for configuring an in-process [`InProcessRustack`] server.
#[derive(Debug, Clone)]
pub struct InProcessRustackBuilder {
    services: Option<String>,
    enable_faults: bool,
    iam_mode: IamMode,
    physics: PhysicsProfile,
    profile: RuntimeProfile,
    chaos_seed: Option<u64>,
}

impl Default for InProcessRustackBuilder {
    fn default() -> Self {
        Self {
            services: None,
            enable_faults: false,
            iam_mode: IamMode::Off,
            physics: PhysicsProfile::Instant,
            profile: RuntimeProfile::Dev,
            chaos_seed: None,
        }
    }
}

impl InProcessRustackBuilder {
    /// Restrict enabled AWS services (comma-separated, e.g. `"s3,dynamodb,sqs"`).
    /// When unset, all compiled-in services are started.
    #[must_use]
    pub fn services(mut self, services: impl Into<String>) -> Self {
        self.services = Some(services.into());
        self
    }

    /// Enable the `/_rustack/faults` chaos fault injection control plane.
    #[must_use]
    pub const fn enable_faults(mut self, enable: bool) -> Self {
        self.enable_faults = enable;
        self
    }

    /// Set the IAM evaluation mode (`Off`, `Audit`, or `Enforce`).
    #[must_use]
    pub const fn iam_mode(mut self, mode: IamMode) -> Self {
        self.iam_mode = mode;
        self
    }

    /// Set the AWS physics simulation profile (`Instant`, `AwsRealistic`, `AwsStressed`).
    #[must_use]
    pub const fn physics(mut self, profile: PhysicsProfile) -> Self {
        self.physics = profile;
        self
    }

    /// Set the connection/request admission profile (`Dev`, `Benchmark`, `Soak`).
    #[must_use]
    pub const fn profile(mut self, profile: RuntimeProfile) -> Self {
        self.profile = profile;
        self
    }

    /// Set a deterministic seed for chaos and physics simulation.
    #[must_use]
    pub const fn chaos_seed(mut self, seed: u64) -> Self {
        self.chaos_seed = Some(seed);
        self
    }

    /// Bind an ephemeral loopback port (`127.0.0.1:0`) and start serving inside
    /// the current Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if service initialization or TCP binding fails.
    pub async fn start(self) -> Result<InProcessRustack> {
        let faults = Arc::new(match self.chaos_seed {
            Some(seed) => FaultRegistry::with_seed(self.enable_faults, seed),
            None => FaultRegistry::new(self.enable_faults),
        });
        let physics = Arc::new(PhysicsEngine::new(
            PhysicsConfig::for_profile(self.physics),
            self.chaos_seed.unwrap_or(0x51A7_C0DE_1234_5678),
        ));
        let iam = Arc::new(IamEvaluator::new(self.iam_mode));
        let recorder = Arc::new(RequestRecorder::new(false, DEFAULT_RECORDER_CAPACITY));
        let metrics = Arc::new(GatewayMetrics::new());
        let finops = Arc::new(FinOpsTracker::default());
        let health_guard = Arc::new(BenchmarkHealthGuard::new());
        let namespaces = Arc::new(NamespaceRegistry::new());
        let traces = Arc::new(TraceStore::default());
        let budgets = self.profile.apply_to(RuntimeBudgets::default());

        let enabled = parse_services_value(self.services.as_deref().unwrap_or(""));
        let runtime = build_services_with_runtime(
            |name| enabled.iter().any(|s| s == name),
            &faults,
            &physics,
            &traces,
            #[cfg(all(feature = "lambda", unix))]
            None,
        )?;

        let Runtime {
            services,
            providers: _,
            workers,
            #[cfg(feature = "stepfunctions")]
            workflows,
        } = runtime;
        let workers = Arc::new(workers);
        iam.set_live_resolver(Arc::new(crate::iam_bridge::LiveAwsPolicyResolver {
            #[cfg(feature = "iam")]
            iam: workers.iam.clone(),
            #[cfg(feature = "sts")]
            sts: workers.sts.clone(),
            #[cfg(feature = "s3")]
            s3: workers.s3.clone(),
            #[cfg(feature = "sqs")]
            sqs: workers.sqs.clone(),
        }));

        let control = Arc::new(ControlPlane {
            faults: Arc::clone(&faults),
            metrics,
            recorder,
            physics: Arc::clone(&physics),
            finops,
            iam,
            health_guard,
            namespaces,
            traces: Arc::clone(&traces),
            workers: Arc::clone(&workers),
            security: AdminSecurity::default(),
        });
        let gateway = GatewayService::new(services)
            .with_budgets(budgets.clone())
            .with_control_plane(control);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("bind ephemeral loopback socket")?;
        let addr = listener.local_addr().context("read bound address")?;

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let serve_task = spawn_in_process_listener(listener, gateway, &budgets, shutdown_rx);

        Ok(InProcessRustack {
            addr,
            endpoint: format!("http://{addr}"),
            faults,
            physics,
            traces,
            workers,
            #[cfg(feature = "stepfunctions")]
            workflows,
            shutdown_tx: Some(shutdown_tx),
            serve_task: Some(serve_task),
        })
    }
}

fn spawn_in_process_listener(
    listener: TcpListener,
    serve_gateway: GatewayService,
    budgets: &RuntimeBudgets,
    mut shutdown_rx: oneshot::Receiver<()>,
) -> JoinHandle<()> {
    let header_seconds = budgets.header_seconds;
    let max_connections = budgets.connections;
    tokio::spawn(async move {
        let graceful = hyper_util::server::graceful::GracefulShutdown::new();
        let mut http = HttpConnBuilder::new(TokioExecutor::new());
        http.http1()
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_secs(header_seconds));
        let connections = Arc::new(Semaphore::new(max_connections));
        let mut tasks = JoinSet::new();

        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown_rx => break,
                _ = tasks.join_next(), if !tasks.is_empty() => {}
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break; };
                    if serve_gateway.faults().evaluate_accept_reset() {
                        drop(stream);
                        continue;
                    }
                    let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };
                    let svc = serve_gateway.for_new_connection();
                    let conn = graceful
                        .watch(http.serve_connection(TokioIo::new(stream), svc).into_owned());
                    tasks.spawn(async move {
                        let _permit = permit;
                        let _ = conn.await;
                    });
                }
            }
        }
        serve_gateway.state().drain();
        drop(listener);
        let _ = tokio::time::timeout(Duration::from_secs(2), graceful.shutdown()).await;
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    })
}

/// Running in-process Rustack gateway sharing the caller's Tokio runtime.
pub struct InProcessRustack {
    addr: SocketAddr,
    endpoint: String,
    faults: Arc<FaultRegistry>,
    physics: Arc<PhysicsEngine>,
    traces: Arc<TraceStore>,
    workers: Arc<RuntimeWorkers>,
    #[cfg(feature = "stepfunctions")]
    workflows: Option<WorkflowSupervisor>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    serve_task: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for InProcessRustack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InProcessRustack")
            .field("addr", &self.addr)
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl InProcessRustack {
    /// Create a new [`InProcessRustackBuilder`].
    #[must_use]
    pub fn builder() -> InProcessRustackBuilder {
        InProcessRustackBuilder::default()
    }

    /// Base HTTP endpoint URL (e.g. `http://127.0.0.1:54321`).
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Bound loopback socket address.
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Direct reference to the live [`FaultRegistry`] for white-box fault authoring.
    #[must_use]
    pub fn faults(&self) -> &Arc<FaultRegistry> {
        &self.faults
    }

    /// Direct reference to the live [`PhysicsEngine`].
    #[must_use]
    pub fn physics(&self) -> &Arc<PhysicsEngine> {
        &self.physics
    }

    /// Direct reference to the live [`TraceStore`].
    #[must_use]
    pub fn traces(&self) -> &Arc<TraceStore> {
        &self.traces
    }

    /// Compute the live 9-dimension [`LifecycleReport`] directly in memory.
    #[must_use]
    pub fn lifecycle_report(&self) -> LifecycleReport {
        self.workers.lifecycle_report()
    }

    /// Reset all registered stateful service stores in memory and return the
    /// structured reset report.
    #[must_use]
    pub fn reset(&self) -> serde_json::Value {
        self.workers.admin_reset()
    }

    /// Capture an in-memory named hot snapshot across all snapshot-capable services.
    ///
    /// # Errors
    ///
    /// Returns an error if any underlying service snapshot export fails.
    pub async fn take_hot_snapshot(&self, name: impl Into<String>) -> Result<Vec<&'static str>> {
        let info = self.workers.take_hot_snapshot(name.into()).await?;
        Ok(info.services_captured)
    }

    /// Restore a previously captured named hot snapshot in memory.
    ///
    /// # Errors
    ///
    /// Returns an error if any underlying service snapshot restore fails.
    pub async fn restore_hot_snapshot(&self, name: &str) -> Result<bool> {
        self.workers.restore_hot_snapshot(name).await
    }

    /// Gracefully stop the HTTP listener, quiesce background workers, and free resources.
    ///
    /// # Errors
    ///
    /// Returns an error if worker shutdown exceeds the drain deadline.
    pub async fn shutdown(mut self) -> Result<()> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.serve_task.take() {
            let _ = handle.await;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        #[cfg(feature = "stepfunctions")]
        if let Some(mut wf) = self.workflows.take() {
            wf.shutdown(deadline).await?;
        }
        self.workers.shutdown(deadline).await?;
        Ok(())
    }
}

impl Drop for InProcessRustack {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.serve_task.take() {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_should_start_in_process_server_with_closed_lifecycle_and_clean_shutdown() {
        let srv = InProcessRustack::builder()
            .services("s3,dynamodb")
            .enable_faults(true)
            .start()
            .await
            .expect("in-process start");
        assert!(srv.endpoint().starts_with("http://127.0.0.1:"));
        let report = srv.lifecycle_report();
        assert!(report.closed);
        assert_eq!(report.closure_gaps.len(), 0);

        let captured = srv.take_hot_snapshot("embed-base").await.expect("snap");
        assert!(captured.contains(&"s3") || captured.contains(&"dynamodb"));
        assert!(
            srv.restore_hot_snapshot("embed-base")
                .await
                .expect("restore")
        );
        let reset = srv.reset();
        assert_eq!(reset["status"], "ok");
        srv.shutdown().await.expect("clean shutdown");
    }
}
