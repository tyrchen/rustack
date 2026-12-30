//! Gateway admission, routing, simulation middleware, and runtime health/capability reporting.

use std::{
    borrow::Cow,
    convert::Infallible,
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::Bytes;
use http::{
    Method, Response, StatusCode,
    header::{ALLOW, AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER},
};
use http_body_util::BodyExt;
use hyper::{
    body::{Body, Frame, Incoming, SizeHint},
    service::Service,
};
use rustack_core::{
    faults::{FaultAction, FaultContext, FaultRegistry},
    finops::{FinOpsSample, FinOpsTracker},
    health_guard::BenchmarkHealthGuard,
    http::{BodyBudget, BudgetedBody},
    iam_eval::{IamDecision, IamEvalContext, IamEvaluator},
    metrics::GatewayMetrics,
    physics::{PhysicsDecision, PhysicsEngine},
    recorder::{RecordedRequest, RequestRecorder},
    settings::RuntimeBudgets,
    telemetry::RequestTelemetry,
    tenant::NamespaceRegistry,
    trace_ctx::{TraceContext, TraceSpan, TraceStore},
};
#[cfg(feature = "lambda")]
use rustack_lambda_core::docker::{GatewayInstanceId, GatewayReply};
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    control_plane::{AdminSecurity, ControlPlane, json_response},
    runtime::RuntimeWorkers,
    service::{GatewayBody, ServiceRouter, gateway_body_from_string},
};

const RUNTIME_PROBE_PATH: &str = "/_rustack/runtime-probe";

/// Process state is independent from whether any service supports snapshots.
#[derive(Debug)]
pub(crate) struct RuntimeStatus {
    #[cfg(feature = "lambda")]
    instance: Option<GatewayInstanceId>,
    ready: AtomicBool,
    workers: Arc<RuntimeWorkers>,
}

impl RuntimeStatus {
    pub(crate) fn drain(&self) {
        self.ready.store(false, Ordering::Release);
    }
}

/// Service capability description: registration is not full AWS compatibility.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Capability {
    name: &'static str,
    status: &'static str,
    snapshot: &'static str,
    execution: &'static str,
}

/// Precomputed L1-cache-resident O(1) service dispatch index eliminating
/// 33-router linear scans on hot AWS JSON, SigV4 Query, and S3 data-plane requests.
///
/// Every fast-path hit is verified with a single `services[idx].matches(req)` check
/// and falls back seamlessly to standard ordered linear matching if declined.
#[derive(Debug, Default, Clone, Copy)]
struct RouteDispatchTable {
    dynamodb: Option<usize>,
    dynamodbstreams: Option<usize>,
    sqs: Option<usize>,
    ssm: Option<usize>,
    stepfunctions: Option<usize>,
    events: Option<usize>,
    logs: Option<usize>,
    kms: Option<usize>,
    kinesis: Option<usize>,
    secretsmanager: Option<usize>,
    cloudwatch: Option<usize>,
    cognito_idp: Option<usize>,
    cognito_identity: Option<usize>,
    firehose: Option<usize>,
    iam: Option<usize>,
    sts: Option<usize>,
    sns: Option<usize>,
    ses: Option<usize>,
    s3: Option<usize>,
}

impl RouteDispatchTable {
    fn from_services(services: &[Box<dyn ServiceRouter>]) -> Self {
        let mut table = Self::default();
        for (idx, svc) in services.iter().enumerate() {
            match svc.name() {
                "dynamodb" => table.dynamodb = Some(idx),
                "dynamodbstreams" => table.dynamodbstreams = Some(idx),
                "sqs" => table.sqs = Some(idx),
                "ssm" => table.ssm = Some(idx),
                "stepfunctions" => table.stepfunctions = Some(idx),
                "events" => table.events = Some(idx),
                "logs" => table.logs = Some(idx),
                "kms" => table.kms = Some(idx),
                "kinesis" => table.kinesis = Some(idx),
                "secretsmanager" => table.secretsmanager = Some(idx),
                "cloudwatch" => table.cloudwatch = Some(idx),
                "cognito-idp" => table.cognito_idp = Some(idx),
                "cognito-identity" => table.cognito_identity = Some(idx),
                "firehose" => table.firehose = Some(idx),
                "iam" => table.iam = Some(idx),
                "sts" => table.sts = Some(idx),
                "sns" => table.sns = Some(idx),
                "ses" => table.ses = Some(idx),
                "s3" => table.s3 = Some(idx),
                _ => {}
            }
        }
        table
    }

    #[inline]
    fn fast_candidate(&self, req: &http::Request<Incoming>) -> Option<usize> {
        self.fast_candidate_parts(req.headers(), req.uri().path())
    }

    #[inline]
    fn fast_candidate_parts(&self, headers: &http::HeaderMap, path: &str) -> Option<usize> {
        let mut targets = headers.get_all("x-amz-target").iter();
        if let Some(first) = targets.next() {
            // Multiple X-Amz-Target headers (for example conflicting DynamoDB + StepFunctions
            // targets) must fall back to priority-ordered routing so higher-priority routers can
            // reject the ambiguous envelope.
            if targets.next().is_some() {
                return None;
            }
            if let Ok(target) = first.to_str() {
                let prefix = target.split_once('.').map_or(target, |(p, _)| p);
                return match prefix {
                    p if p.starts_with("DynamoDB_") => self.dynamodb,
                    p if p.starts_with("DynamoDBStreams_") => self.dynamodbstreams,
                    "AmazonSQS" => self.sqs,
                    "AmazonSSM" => self.ssm,
                    "AWSStepFunctions" => self.stepfunctions,
                    "AWSEvents" => self.events,
                    "Logs_20140328" => self.logs,
                    "TrentService" => self.kms,
                    "Kinesis_20131202" => self.kinesis,
                    "secretsmanager" => self.secretsmanager,
                    "GraniteServiceVersion20100801" => self.cloudwatch,
                    "AWSCognitoIdentityProviderService" => self.cognito_idp,
                    "AWSCognitoIdentityService" => self.cognito_identity,
                    "Firehose_20150804" => self.firehose,
                    _ => None,
                };
            }
            return None;
        }
        if let Some(auth) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok())
            && let Some(rest) = auth.split("Credential=").nth(1)
            && let Some(svc) = rest.split('/').nth(3)
        {
            return match svc {
                "iam" => self.iam,
                "sts" => self.sts,
                "sns" => self.sns,
                "ses" | "email" => self.ses,
                "monitoring" => self.cloudwatch,
                "s3" => {
                    if path.starts_with("/_aws/")
                        || path.starts_with("/2020-05-31/")
                        || path.starts_with("/2013-04-01/")
                        || path.starts_with("/lambda-url/")
                        || path.starts_with("/restapis/")
                    {
                        None
                    } else {
                        self.s3
                    }
                }
                _ => None,
            };
        }
        None
    }

    #[inline]
    fn resolve(
        &self,
        services: &[Box<dyn ServiceRouter>],
        req: &http::Request<Incoming>,
    ) -> Option<usize> {
        if let Some(idx) = self.fast_candidate(req)
            && services.get(idx).is_some_and(|svc| svc.matches(req))
        {
            return Some(idx);
        }
        services.iter().position(|service| service.matches(req))
    }
}

/// Routable services with shared process-level in-flight admission and simulation control plane.
#[derive(Clone)]
pub(crate) struct GatewayService {
    services: Arc<Vec<Box<dyn ServiceRouter>>>,
    dispatch: RouteDispatchTable,
    admission: Arc<Semaphore>,
    budgets: RuntimeBudgets,
    state: Arc<RuntimeStatus>,
    control: Arc<ControlPlane>,
    conn_requests: Arc<AtomicU64>,
    health_only: bool,
    admin_only: bool,
}

impl GatewayService {
    pub(crate) fn new(services: Vec<Box<dyn ServiceRouter>>) -> Self {
        let dispatch = RouteDispatchTable::from_services(&services);
        let budgets = rustack_core::settings::budgets();
        let workers = Arc::new(RuntimeWorkers::default());
        let control = Arc::new(ControlPlane {
            faults: Arc::new(FaultRegistry::default()),
            metrics: Arc::new(GatewayMetrics::new()),
            recorder: Arc::new(RequestRecorder::default()),
            physics: Arc::new(PhysicsEngine::default()),
            finops: Arc::new(FinOpsTracker::default()),
            iam: Arc::new(IamEvaluator::default()),
            health_guard: Arc::new(BenchmarkHealthGuard::new()),
            namespaces: Arc::new(NamespaceRegistry::new()),
            traces: Arc::new(TraceStore::default()),
            workers: Arc::clone(&workers),
            security: AdminSecurity::default(),
        });
        Self {
            services: Arc::new(services),
            dispatch,
            admission: Arc::new(Semaphore::new(budgets.requests)),
            budgets,
            state: Arc::new(RuntimeStatus {
                #[cfg(feature = "lambda")]
                instance: None,
                ready: AtomicBool::new(true),
                workers,
            }),
            control,
            conn_requests: Arc::new(AtomicU64::new(0)),
            health_only: false,
            admin_only: false,
        }
    }

    /// Clone this gateway service with a fresh per-TCP-connection request sequence counter
    /// (used for `StaleConnectionReset` Keep-Alive pool poisoning).
    pub(crate) fn for_new_connection(&self) -> Self {
        let mut cloned = self.clone();
        cloned.conn_requests = Arc::new(AtomicU64::new(0));
        cloned
    }

    pub(crate) fn with_budgets(mut self, budgets: RuntimeBudgets) -> Self {
        self.admission = Arc::new(Semaphore::new(budgets.requests));
        self.budgets = budgets;
        self
    }

    pub(crate) fn with_control_plane(mut self, control: Arc<ControlPlane>) -> Self {
        let workers = Arc::clone(&control.workers);
        self.state = Arc::new(RuntimeStatus {
            #[cfg(feature = "lambda")]
            instance: self.state.instance,
            ready: AtomicBool::new(self.state.ready.load(Ordering::Acquire)),
            workers,
        });
        self.control = control;
        self
    }

    #[cfg(all(test, feature = "dynamodb", feature = "s3"))]
    pub(crate) fn with_faults(mut self, faults: Arc<FaultRegistry>) -> Self {
        let mut next = (*self.control).clone();
        next.faults = faults;
        self.control = Arc::new(next);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_workers(mut self, workers: Arc<RuntimeWorkers>) -> Self {
        let mut next = (*self.control).clone();
        next.workers = Arc::clone(&workers);
        self.control = Arc::new(next);
        self.state = Arc::new(RuntimeStatus {
            #[cfg(feature = "lambda")]
            instance: self.state.instance,
            ready: AtomicBool::new(self.state.ready.load(Ordering::Acquire)),
            workers,
        });
        self
    }

    #[cfg(feature = "lambda")]
    pub(crate) fn with_runtime_identity(mut self, instance: GatewayInstanceId) -> Self {
        self.state = Arc::new(RuntimeStatus {
            ready: AtomicBool::new(self.state.ready.load(Ordering::Acquire)),
            workers: self.state.workers.clone(),
            instance: Some(instance),
        });
        self
    }

    /// Restrict this gateway view to dedicated admin + health endpoints only.
    pub(crate) fn admin_only(mut self) -> Self {
        let mut next = (*self.control).clone();
        next.security.fail_closed_non_loopback = false;
        self.control = Arc::new(next);
        self.admin_only = true;
        self
    }

    fn runtime_probe<T: Serialize>(method: &Method, installed: Option<T>) -> Response<GatewayBody> {
        let mut response = match installed {
            Some(reply) if matches!(*method, Method::GET | Method::HEAD) => {
                json_response(StatusCode::OK, &reply)
            }
            Some(_) => {
                let mut reply = json_response(
                    StatusCode::METHOD_NOT_ALLOWED,
                    &serde_json::json!({"error":"runtime probe requires GET or HEAD"}),
                );
                reply
                    .headers_mut()
                    .insert(ALLOW, http::HeaderValue::from_static("GET, HEAD"));
                reply
            }
            None => json_response(
                StatusCode::NOT_FOUND,
                &serde_json::json!({"error":"runtime probe is not installed"}),
            ),
        };
        response
            .headers_mut()
            .insert(CACHE_CONTROL, http::HeaderValue::from_static("no-store"));
        if *method == Method::HEAD {
            if let Some(size) = response.body().size_hint().exact() {
                response
                    .headers_mut()
                    .insert(CONTENT_LENGTH, http::HeaderValue::from(size));
            }
            *response.body_mut() = gateway_body_from_string("");
        }
        response
    }

    #[cfg(all(test, feature = "stepfunctions"))]
    pub(crate) fn with_request_seconds(mut self, seconds: std::num::NonZeroU64) -> Self {
        self.budgets.request_seconds = seconds.get();
        self
    }

    pub(crate) fn service_names(&self) -> Vec<&'static str> {
        self.services.iter().map(|service| service.name()).collect()
    }

    pub(crate) fn state(&self) -> Arc<RuntimeStatus> {
        Arc::clone(&self.state)
    }

    pub(crate) fn faults(&self) -> &Arc<FaultRegistry> {
        &self.control.faults
    }

    /// Reserved connections only serve diagnostics, never additional business load.
    pub(crate) fn health_only(mut self) -> Self {
        self.health_only = true;
        self
    }

    fn diagnostics(&self, req: &http::Request<Incoming>) -> Option<Response<GatewayBody>> {
        let path = req.uri().path();
        if path == RUNTIME_PROBE_PATH {
            #[cfg(feature = "lambda")]
            let reply = self.state.instance.map(GatewayReply::new);
            #[cfg(not(feature = "lambda"))]
            let reply = None::<serde_json::Value>;
            return Some(Self::runtime_probe(req.method(), reply));
        }
        if !(is_health_check(req.method(), path)
            || matches!(*req.method(), Method::GET | Method::HEAD)
                && path == "/_rustack/capabilities")
        {
            return None;
        }
        let workers = self.state.workers.diagnostics();
        let ready =
            self.state.ready.load(Ordering::Acquire) && workers.ready && !self.services.is_empty();
        let status = if path == "/_health/live" || path == "/minio/health/live" || ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        let draining = !self.state.ready.load(Ordering::Acquire);
        let mut response = if path == "/_rustack/capabilities" {
            let capabilities: Vec<Capability> = self
                .services
                .iter()
                .map(|service| capability(service.name()))
                .collect();
            #[cfg(feature = "stepfunctions")]
            let workflows = self.state.workers.workflow_capabilities();
            #[cfg(not(feature = "stepfunctions"))]
            let workflows = None::<serde_json::Value>;
            json_response(
                status,
                &serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "ready": ready,
                    "strictAws": rustack_core::settings::is_strict_aws(),
                    "faultsEnabled": self.control.faults.is_enabled(),
                    "physicsProfile": self.control.physics.config().profile,
                    "iamMode": self.control.iam.mode(),
                    "services": capabilities,
                    "workers": workers,
                    "workflows": workflows,
                    "localEndpoints": {
                        "apiGateway": "/_aws/execute-api/{apiId}/{stage}",
                        "lambda": "/lambda-url/{functionName}/",
                        "cloudFront": "/_aws/cloudfront/{distributionId}/",
                        "inspector": "/_rustack/ui",
                        "metrics": "/_rustack/metrics",
                        "finops": "/_rustack/finops/report"
                    },
                    "limitations": [
                        "Snapshot resources-only services do not retain messages",
                        "routed does not imply complete operation semantics"
                    ]
                }),
            )
        } else {
            let services: std::collections::BTreeMap<_, _> = self
                .services
                .iter()
                .map(|service| {
                    (
                        service.name(),
                        service_status(service.name(), draining, &workers),
                    )
                })
                .collect();
            json_response(
                status,
                &serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "ready": ready,
                    "strictAws": rustack_core::settings::is_strict_aws(),
                    "services": services,
                    "workers": workers
                }),
            )
        };
        if *req.method() == Method::HEAD {
            *response.body_mut() = gateway_body_from_string("");
        }
        Some(response)
    }
}

type BoxedGatewayFuture =
    Pin<Box<dyn Future<Output = Result<Response<GatewayBody>, Infallible>> + Send>>;

struct RecorderHint {
    method: Box<str>,
    path: Box<str>,
    target: Option<Box<str>>,
}

struct RequestMeta {
    service: &'static str,
    operation: Cow<'static, str>,
    resource: Option<Box<str>>,
    key: Option<Box<str>>,
    is_write: bool,
    recorder: Option<RecorderHint>,
    content_length: u64,
    principal: Option<Box<str>>,
    session_token: Option<Box<str>>,
    region: Option<Box<str>>,
    az: Option<Box<str>>,
    trace: Option<TraceContext>,
}

#[derive(Clone, Copy)]
enum BodyModifier {
    None,
    Truncate(usize),
    Corrupt(usize),
    Throttle(u64),
    Reset,
    Blackhole(u64),
}

impl Service<http::Request<Incoming>> for GatewayService {
    type Response = Response<GatewayBody>;
    type Error = Infallible;
    type Future = BoxedGatewayFuture;

    fn call(&self, mut req: http::Request<Incoming>) -> Self::Future {
        let req_path = req.uri().path();
        if ControlPlane::owns_path(req_path) {
            let control = Arc::clone(&self.control);
            return Box::pin(async move { Ok(control.handle(req).await) });
        }
        if let Some(response) = self.diagnostics(&req) {
            return Box::pin(async { Ok(response) });
        }
        if self.admin_only {
            return Box::pin(async {
                Ok(json_response(
                    StatusCode::NOT_FOUND,
                    &serde_json::json!({"error": "admin listener serves /_rustack/* and health endpoints only"}),
                ))
            });
        }
        if self.health_only || !self.state.ready.load(Ordering::Acquire) {
            self.control.metrics.record_internal_overload();
            return Box::pin(async {
                Ok(unavailable(
                    "runtime is draining or connection capacity is full",
                ))
            });
        }
        let Ok(permit) = Arc::clone(&self.admission).try_acquire_owned() else {
            self.control.metrics.record_internal_overload();
            return Box::pin(async { Ok(unavailable("request capacity is full")) });
        };

        let started = Instant::now();
        let selected_idx = self.dispatch.resolve(&self.services, &req);
        let selected = selected_idx.map(|idx| &self.services[idx]);
        let selected_name = selected.map(|service| service.name());
        if rustack_core::settings::is_strict_aws()
            && let Some(svc) = selected_name
            && let Some(skew_secs) = check_strict_amz_date_skew(req.headers())
        {
            let msg = format!(
                "The difference between the request time and the current time is too large \
                 ({skew_secs}s exceeds AWS 15-minute window)"
            );
            let resp = build_fault_error_response(
                svc,
                "RequestTimeTooSkewed",
                Some(&msg),
                Some(403),
                None,
            );
            return Box::pin(async move {
                drop(permit);
                Ok(resp)
            });
        }
        if selected_name == Some("s3") {
            rewrite_s3_namespace_uri(&mut req);
        }
        let meta = selected_name.map(|svc| extract_request_meta(svc, &req, &self.control));

        if let Some(ref m) = meta {
            if let Some(resp) = self.check_iam_and_physics_early(m, started) {
                return Box::pin(async move {
                    drop(permit);
                    Ok(resp)
                });
            }
        }

        let in_flight_guard = self.control.faults.enter_in_flight();

        // Evaluate physics latency and chaos fault action (both zero-cost when idle).
        let conn_req_seq = if self.control.faults.has_active_rules() {
            self.conn_requests.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            0
        };
        let (physics_delay_us, injected_fault) = match meta.as_ref() {
            Some(m) => self.evaluate_middleware(m, conn_req_seq),
            None => (0, None),
        };

        if let Some(FaultAction::RequestBodyReset) = injected_fault {
            if let Some(ref m) = meta {
                record_observation(
                    &self.control,
                    m,
                    499,
                    started,
                    false,
                    Some("requestBodyReset"),
                    None,
                    0,
                    None,
                );
            }
            let budget = self.budgets.clone();
            let mut resp = Response::new(gateway_body_from_string(""));
            *resp.status_mut() = StatusCode::BAD_REQUEST;
            return Box::pin(async move {
                drop(in_flight_guard);
                Ok(wrap_response_body(
                    resp,
                    &budget,
                    BodyModifier::Reset,
                    permit,
                ))
            });
        }

        if let Some(FaultAction::LambdaThrottle429) = injected_fault {
            let response = build_fault_error_response(
                selected_name.unwrap_or("lambda"),
                "TooManyRequestsException",
                Some("Rate Exceeded (simulated Lambda concurrent execution throttle)"),
                Some(429),
                None,
            );
            if let Some(ref m) = meta {
                record_observation(
                    &self.control,
                    m,
                    429,
                    started,
                    true,
                    Some("lambdaThrottle429"),
                    None,
                    0,
                    None,
                );
            }
            return Box::pin(async move {
                drop(in_flight_guard);
                drop(permit);
                Ok(response)
            });
        }

        if let Some(FaultAction::ClockSkew { drift_seconds }) = injected_fault {
            let svc = selected_name.unwrap_or("unknown");
            let status = if svc == "s3" { 403 } else { 400 };
            let msg = format!(
                "The difference between the request time and the current time is too large \
                 (simulated drift: {drift_seconds}s)"
            );
            let response = build_fault_error_response(
                svc,
                "RequestTimeTooSkewed",
                Some(&msg),
                Some(status),
                None,
            );
            if let Some(ref m) = meta {
                record_observation(
                    &self.control,
                    m,
                    response.status().as_u16(),
                    started,
                    false,
                    Some("clockSkew"),
                    None,
                    0,
                    None,
                );
            }
            return Box::pin(async move {
                drop(in_flight_guard);
                drop(permit);
                Ok(response)
            });
        }

        if let Some(FaultAction::CredentialExpiry { code, message }) = injected_fault {
            let svc = selected_name.unwrap_or("unknown");
            let err_code = code.as_deref().unwrap_or(if svc == "s3" {
                "ExpiredToken"
            } else {
                "ExpiredTokenException"
            });
            let err_msg = message.as_deref().unwrap_or(
                "The security token included in the request is expired (simulated credential \
                 expiry)",
            );
            let response =
                build_fault_error_response(svc, err_code, Some(err_msg), Some(400), None);
            if let Some(ref m) = meta {
                record_observation(
                    &self.control,
                    m,
                    response.status().as_u16(),
                    started,
                    false,
                    Some("credentialExpiry"),
                    None,
                    0,
                    None,
                );
            }
            return Box::pin(async move {
                drop(in_flight_guard);
                drop(permit);
                Ok(response)
            });
        }

        if let Some(FaultAction::Error {
            code,
            message,
            status_code,
            cancellation_reason,
        }) = injected_fault
        {
            let svc = selected_name.unwrap_or("unknown");
            let response = build_fault_error_response(
                svc,
                &code,
                message.as_deref(),
                status_code,
                cancellation_reason.as_deref(),
            );
            if let Some(ref m) = meta {
                record_observation(
                    &self.control,
                    m,
                    response.status().as_u16(),
                    started,
                    false,
                    Some("error"),
                    None,
                    0,
                    None,
                );
            }
            return Box::pin(async move {
                drop(in_flight_guard);
                drop(permit);
                Ok(response)
            });
        }

        let barrier_ticket = meta.as_ref().and_then(|m| self.evaluate_barrier(m));
        let request_seconds =
            request_deadline_seconds(selected_name, req.uri().path(), &self.budgets);
        let owns_deadline = selected.is_some_and(|service| service.owns_request_deadline());
        let (fault_delay_us, modifier, mut fault_label) =
            classify_fault_effect(injected_fault.as_ref());
        if barrier_ticket.is_some() && fault_label.is_none() {
            fault_label = Some("barrierRace");
        }
        let total_delay_us = physics_delay_us.saturating_add(fault_delay_us);

        let (deferred_dispatch, immediate_future) = if let (true, Some(idx)) =
            (total_delay_us > 0 || barrier_ticket.is_some(), selected_idx)
        {
            (
                Some((
                    barrier_ticket,
                    total_delay_us,
                    Arc::clone(&self.services),
                    idx,
                    req,
                )),
                None,
            )
        } else {
            (None, selected.map(|service| service.call(req)))
        };

        let budget = self.budgets.clone();
        let control = Arc::clone(&self.control);
        control.metrics.inc_active();
        Box::pin(async move {
            let service_future = if let Some((ticket, us, services, idx, req)) = deferred_dispatch {
                if let Some(t) = ticket {
                    let _collided = control.faults.await_barrier(t).await;
                }
                if us > 0 {
                    tokio::time::sleep(Duration::from_micros(us)).await;
                }
                Some(services[idx].call(req))
            } else {
                immediate_future
            };
            let mut response =
                await_service_response(service_future, owns_deadline, request_seconds).await;
            control.metrics.dec_active();
            let mut effective_modifier = modifier;
            let mut effective_fault_label = fault_label;

            // Evaluate PostExecution ambiguous-outcome chaos after the service has already
            // committed/executed state (tests client idempotency on retry).
            if let Some(ref m) = meta
                && control.faults.has_post_execution_rules()
            {
                let post_ctx = FaultContext {
                    service: m.service,
                    operation: Some(m.operation.as_ref()),
                    resource: m.resource.as_deref(),
                    key: m.key.as_deref(),
                    region: m.region.as_deref(),
                    az: m.az.as_deref(),
                };
                if let Some(post_fault) = control.faults.evaluate_post_execution(&post_ctx) {
                    control.faults.record_post_execution_fault();
                    match post_fault {
                        FaultAction::Error {
                            code,
                            message,
                            status_code,
                            cancellation_reason,
                        } => {
                            response = build_fault_error_response(
                                m.service,
                                &code,
                                message.as_deref(),
                                status_code,
                                cancellation_reason.as_deref(),
                            );
                            effective_fault_label = Some("postExecError");
                        }
                        FaultAction::Delay { delay_ms } => {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            effective_fault_label = Some("postExecDelay");
                        }
                        other => {
                            let (_, post_mod, post_lbl) = classify_fault_effect(Some(&other));
                            effective_modifier = post_mod;
                            effective_fault_label = post_lbl.or(Some("postExecFault"));
                        }
                    }
                }
            }

            if let Some(ref m) = meta {
                if let Some(ref tc) = m.trace {
                    if let Ok(v) = http::HeaderValue::from_str(&tc.to_traceparent()) {
                        response
                            .headers_mut()
                            .insert(http::header::HeaderName::from_static("traceparent"), v);
                    }
                    if let Ok(v) = http::HeaderValue::from_str(&tc.to_xray_header()) {
                        response
                            .headers_mut()
                            .insert(http::header::HeaderName::from_static("x-amzn-trace-id"), v);
                    }
                }
                let telemetry = response.extensions_mut().remove::<RequestTelemetry>();
                let bytes_out = response
                    .headers()
                    .get(CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let phys_tag = (physics_delay_us > 0).then_some("delay");
                record_observation(
                    &control,
                    m,
                    response.status().as_u16(),
                    started,
                    false,
                    effective_fault_label,
                    phys_tag,
                    bytes_out,
                    telemetry.as_ref(),
                );
            }
            drop(in_flight_guard);
            Ok(wrap_response_body(
                response,
                &budget,
                effective_modifier,
                permit,
            ))
        })
    }
}

impl GatewayService {
    fn check_iam_and_physics_early(
        &self,
        meta: &RequestMeta,
        started: Instant,
    ) -> Option<Response<GatewayBody>> {
        if self.control.iam.is_active() {
            let principal = meta.principal.as_deref().unwrap_or("anonymous");
            let action = format!("{}:{}", meta.service, meta.operation);
            let arn = build_resource_arn(meta);
            let ctx = IamEvalContext {
                principal,
                session_token: meta.session_token.as_deref(),
                action: &action,
                resource: &arn,
                source_ip: None,
                region: meta.region.as_deref(),
            };
            if self.control.iam.evaluate_context(&ctx) == IamDecision::Deny {
                let code = if meta.service == "s3" {
                    "AccessDenied"
                } else {
                    "AccessDeniedException"
                };
                let status = if meta.service == "s3" { 403 } else { 400 };
                let resp = build_fault_error_response(
                    meta.service,
                    code,
                    Some(&format!(
                        "User '{principal}' is not authorized to perform: {action} on resource: \
                         {arn}"
                    )),
                    Some(status),
                    None,
                );
                record_observation(
                    &self.control,
                    meta,
                    resp.status().as_u16(),
                    started,
                    false,
                    None,
                    Some("iam_deny"),
                    0,
                    None,
                );
                return Some(resp);
            }
        }
        None
    }

    fn evaluate_middleware(
        &self,
        meta: &RequestMeta,
        conn_req_seq: u64,
    ) -> (u64, Option<FaultAction>) {
        let mut delay_us = 0u64;
        if self.control.physics.is_active() {
            if meta.service == "dynamodb" {
                delay_us = self.control.physics.sample_service_latency("dynamodb");
            } else {
                let bucket_key = match (&meta.resource, &meta.key) {
                    (Some(b), Some(k)) => {
                        let prefix = k.split('/').next().unwrap_or("");
                        Cow::Owned(format!("{b}/{prefix}"))
                    }
                    (Some(b), None) => Cow::Borrowed(b.as_ref()),
                    _ => Cow::Borrowed(meta.operation.as_ref()),
                };
                match self.control.physics.evaluate(
                    meta.service,
                    &meta.operation,
                    bucket_key.as_ref(),
                    meta.is_write,
                    1.0,
                    rustack_core::clock::global().now_millis(),
                ) {
                    PhysicsDecision::Allow { delay_us: d } => delay_us = d,
                    PhysicsDecision::Throttle {
                        code,
                        status,
                        message,
                    } => {
                        return (
                            0,
                            Some(FaultAction::Error {
                                code: code.to_owned(),
                                message: Some(message),
                                status_code: Some(status),
                                cancellation_reason: None,
                            }),
                        );
                    }
                }
            }
        }
        let fault = if self.control.faults.has_active_rules() {
            let ctx = FaultContext {
                service: meta.service,
                operation: Some(meta.operation.as_ref()),
                resource: meta.resource.as_deref(),
                key: meta.key.as_deref(),
                region: meta.region.as_deref(),
                az: meta.az.as_deref(),
            };
            if let Some(region_fault) = self
                .control
                .faults
                .evaluate_region_fault(&ctx, meta.is_write)
            {
                Some(region_fault)
            } else if self
                .control
                .faults
                .evaluate_stale_connection_reset(&ctx, conn_req_seq)
            {
                Some(FaultAction::TcpReset)
            } else if let Some(meta_fault) = self.control.faults.evaluate_metastable(&ctx) {
                Some(meta_fault)
            } else {
                self.control.faults.evaluate_gateway(&ctx)
            }
        } else {
            None
        };
        (delay_us, fault)
    }

    fn evaluate_barrier(&self, meta: &RequestMeta) -> Option<rustack_core::faults::BarrierTicket> {
        if !self.control.faults.has_barrier_rules() {
            return None;
        }
        let ctx = FaultContext {
            service: meta.service,
            operation: Some(meta.operation.as_ref()),
            resource: meta.resource.as_deref(),
            key: meta.key.as_deref(),
            region: meta.region.as_deref(),
            az: meta.az.as_deref(),
        };
        self.control.faults.evaluate_barrier_race(&ctx)
    }
}

fn classify_fault_effect(
    action: Option<&FaultAction>,
) -> (u64, BodyModifier, Option<&'static str>) {
    match action {
        Some(FaultAction::Delay { delay_ms }) => (
            delay_ms.saturating_mul(1_000),
            BodyModifier::None,
            Some("delay"),
        ),
        Some(FaultAction::LambdaColdStart { delay_ms }) => (
            delay_ms.saturating_mul(1_000),
            BodyModifier::None,
            Some("lambdaColdStart"),
        ),
        Some(FaultAction::TruncateBody { after_bytes }) => (
            0,
            BodyModifier::Truncate(*after_bytes),
            Some("truncateBody"),
        ),
        Some(FaultAction::CorruptBody { offset }) => {
            (0, BodyModifier::Corrupt(*offset), Some("corruptBody"))
        }
        Some(FaultAction::BandwidthThrottle { bytes_per_sec }) => (
            0,
            BodyModifier::Throttle((*bytes_per_sec).max(1)),
            Some("bandwidthThrottle"),
        ),
        Some(FaultAction::TcpReset) => (0, BodyModifier::Reset, Some("tcpReset")),
        Some(FaultAction::Blackhole { duration_ms }) => {
            (0, BodyModifier::Blackhole(*duration_ms), Some("blackhole"))
        }
        _ => (0, BodyModifier::None, None),
    }
}

#[allow(clippy::too_many_arguments)]
fn record_observation(
    control: &ControlPlane,
    meta: &RequestMeta,
    status: u16,
    started: Instant,
    throttled: bool,
    fault: Option<&'static str>,
    physics: Option<&'static str>,
    bytes_out: u64,
    telemetry: Option<&RequestTelemetry>,
) {
    let latency_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let is_throttled = throttled || status == 429 || (meta.service == "s3" && status == 503);
    control.faults.record_request(status, fault.is_some());
    control.metrics.observe(
        meta.service,
        &meta.operation,
        status,
        latency_us,
        is_throttled,
        fault.is_some(),
    );
    if meta.service == "s3" {
        if meta.content_length > 0 {
            control.metrics.add_s3_bytes_in(meta.content_length);
        }
        if bytes_out > 0 {
            control.metrics.add_s3_bytes_out(bytes_out);
        }
    }
    let effective_resource = telemetry
        .and_then(|t| t.resource.as_deref())
        .or(meta.resource.as_deref());
    control.finops.record(&FinOpsSample {
        service: meta.service,
        operation: &meta.operation,
        resource: effective_resource,
        rcu: telemetry.map_or(0.0, |t| t.exact_rcu),
        wcu: telemetry.map_or(0.0, |t| t.exact_wcu),
        bytes_in: meta.content_length,
        bytes_out,
        ..FinOpsSample::default()
    });
    if let Some(ref tc) = meta.trace {
        control.traces.record(TraceSpan {
            trace_id: tc.trace_id.clone(),
            span_id: tc.span_id.clone(),
            parent_span_id: tc.parent_span_id.clone(),
            service: meta.service.to_owned(),
            operation: meta.operation.to_string(),
            resource: effective_resource.map(str::to_owned),
            start_ms: rustack_core::clock::global().now_millis(),
            duration_us: latency_us,
            status,
            error: fault.or(physics).map(str::to_owned),
        });
    }
    if control.recorder.is_enabled() {
        let (method, path, target) = meta.recorder.as_ref().map_or_else(
            || ("UNKNOWN".to_owned(), "/".to_owned(), None),
            |h| {
                (
                    h.method.to_string(),
                    h.path.to_string(),
                    h.target.as_deref().map(str::to_owned),
                )
            },
        );
        control.recorder.record(RecordedRequest {
            seq: 0,
            timestamp_ms: rustack_core::clock::global().now_millis(),
            method,
            path,
            service: meta.service.to_owned(),
            operation: meta.operation.to_string(),
            resource: effective_resource.map(str::to_owned),
            status,
            latency_us,
            fault: fault.map(str::to_owned),
            physics: physics.map(str::to_owned),
            target,
            request_body: telemetry.and_then(|t| t.request_body.clone()),
        });
    }
}

fn intern_known_operation(op: &str) -> Cow<'static, str> {
    match op {
        "GetItem" => Cow::Borrowed("GetItem"),
        "PutItem" => Cow::Borrowed("PutItem"),
        "UpdateItem" => Cow::Borrowed("UpdateItem"),
        "DeleteItem" => Cow::Borrowed("DeleteItem"),
        "BatchGetItem" => Cow::Borrowed("BatchGetItem"),
        "BatchWriteItem" => Cow::Borrowed("BatchWriteItem"),
        "Query" => Cow::Borrowed("Query"),
        "Scan" => Cow::Borrowed("Scan"),
        "TransactWriteItems" => Cow::Borrowed("TransactWriteItems"),
        "TransactGetItems" => Cow::Borrowed("TransactGetItems"),
        "CreateTable" => Cow::Borrowed("CreateTable"),
        "DeleteTable" => Cow::Borrowed("DeleteTable"),
        "DescribeTable" => Cow::Borrowed("DescribeTable"),
        "ListTables" => Cow::Borrowed("ListTables"),
        "UpdateTable" => Cow::Borrowed("UpdateTable"),
        "SendMessage" => Cow::Borrowed("SendMessage"),
        "SendMessageBatch" => Cow::Borrowed("SendMessageBatch"),
        "ReceiveMessage" => Cow::Borrowed("ReceiveMessage"),
        "DeleteMessage" => Cow::Borrowed("DeleteMessage"),
        "DeleteMessageBatch" => Cow::Borrowed("DeleteMessageBatch"),
        "Publish" => Cow::Borrowed("Publish"),
        "PutEvents" => Cow::Borrowed("PutEvents"),
        "Invoke" => Cow::Borrowed("Invoke"),
        "POST" => Cow::Borrowed("POST"),
        "GET" => Cow::Borrowed("GET"),
        "PUT" => Cow::Borrowed("PUT"),
        "DELETE" => Cow::Borrowed("DELETE"),
        "HEAD" => Cow::Borrowed("HEAD"),
        other => Cow::Owned(other.to_owned()),
    }
}

#[allow(clippy::too_many_lines)]
fn extract_request_meta(
    service: &'static str,
    req: &http::Request<Incoming>,
    control: &ControlPlane,
) -> RequestMeta {
    let content_length = req
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let iam_active = control.iam.is_active();
    let faults_active = control.faults.has_active_rules();
    let need_key = iam_active || faults_active || control.physics.is_active();
    let principal = iam_active.then(|| extract_principal(req));
    let session_token = if iam_active {
        req.headers()
            .get("x-amz-security-token")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(Box::from)
    } else {
        None
    };
    let region = if iam_active || faults_active {
        req.headers()
            .get("x-rustack-region")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(Box::from)
            .or_else(|| extract_sigv4_region(req))
            .or_else(|| Some(Box::from("us-east-1")))
    } else {
        None
    };
    let az = if faults_active {
        req.headers()
            .get("x-rustack-az")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(Box::from)
    } else {
        None
    };
    if let Some(ns) = req
        .headers()
        .get("x-rustack-namespace")
        .and_then(|v| v.to_str().ok())
        .and_then(rustack_core::tenant::normalize_isolated_namespace)
    {
        control.namespaces.observe(ns);
    }
    let traceparent = req
        .headers()
        .get("traceparent")
        .and_then(|v| v.to_str().ok());
    let trace = if traceparent.is_some() || control.recorder.is_enabled() {
        Some(TraceContext::from_traceparent_or_new(traceparent))
    } else {
        None
    };
    let recorder = control.recorder.is_enabled().then(|| RecorderHint {
        method: Box::from(req.method().as_str()),
        path: Box::from(req.uri().path()),
        target: req
            .headers()
            .get("x-amz-target")
            .and_then(|v| v.to_str().ok())
            .map(Box::from),
    });

    if service == "s3" {
        let trimmed = req.uri().path().trim_start_matches('/');
        let (bucket_str, key_str) = match trimmed.split_once('/') {
            Some((b, k)) if !b.is_empty() && !k.is_empty() => (Some(b), Some(k)),
            Some((b, _)) if !b.is_empty() => (Some(b), None),
            None if !trimmed.is_empty() => (Some(trimmed), None),
            _ => (None, None),
        };
        let query = req.uri().query().unwrap_or("");
        let operation =
            infer_s3_operation(req.method(), bucket_str.is_some(), key_str.is_some(), query);
        let is_write = matches!(*req.method(), Method::PUT | Method::POST | Method::DELETE);
        return RequestMeta {
            service,
            operation: Cow::Borrowed(operation),
            resource: bucket_str.map(Box::from),
            key: if need_key {
                key_str.map(Box::from)
            } else {
                None
            },
            is_write,
            recorder,
            content_length,
            principal,
            session_token,
            region,
            az,
            trace,
        };
    }

    let op = req
        .headers()
        .get("x-amz-target")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.rsplit_once('.').map(|(_, op)| op))
        .unwrap_or_else(|| {
            if service == "lambda"
                && *req.method() == Method::POST
                && req.uri().path().ends_with("/invocations")
            {
                "Invoke"
            } else {
                req.method().as_str()
            }
        });
    let is_write = matches!(
        op,
        "PutItem"
            | "UpdateItem"
            | "DeleteItem"
            | "BatchWriteItem"
            | "TransactWriteItems"
            | "CreateTable"
            | "DeleteTable"
            | "UpdateTable"
    );
    let resource = req
        .headers()
        .get("x-rustack-resource")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(Box::from)
        .or_else(|| {
            if service == "sqs" {
                req.uri()
                    .path()
                    .trim_matches('/')
                    .rsplit('/')
                    .next()
                    .filter(|s| !s.is_empty())
                    .map(Box::from)
            } else {
                None
            }
        })
        .or_else(|| {
            req.headers()
                .get("x-rustack-namespace")
                .and_then(|v| v.to_str().ok())
                .and_then(rustack_core::tenant::normalize_isolated_namespace)
                .map(Box::from)
        });
    RequestMeta {
        service,
        operation: intern_known_operation(op),
        resource,
        key: None,
        is_write,
        recorder,
        content_length,
        principal,
        session_token,
        region,
        az,
        trace,
    }
}

/// Parse SigV4 `X-Amz-Date` (`YYYYMMDDTHHMMSSZ`) in zero allocations and return
/// `Some(abs_skew_secs)` if it deviates from `SimClock::global()` by more than AWS's
/// 15-minute (900s) window.
fn check_strict_amz_date_skew(headers: &http::HeaderMap) -> Option<i64> {
    let raw = headers.get("x-amz-date")?.to_str().ok()?;
    let req_secs = parse_amz_date_utc_secs(raw)?;
    let now_secs = rustack_core::clock::global().now_secs();
    let skew = (now_secs - req_secs).abs();
    (skew > 900).then_some(skew)
}

fn parse_amz_date_utc_secs(raw: &str) -> Option<i64> {
    let b = raw.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let year: i64 = raw.get(0..4)?.parse().ok()?;
    let month: u32 = raw.get(4..6)?.parse().ok()?;
    let day: u32 = raw.get(6..8)?.parse().ok()?;
    let hour: i64 = raw.get(9..11)?.parse().ok()?;
    let min: i64 = raw.get(11..13)?.parse().ok()?;
    let sec: i64 = raw.get(13..15)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    // Howard Hinnant civil-from-days inverse (exact proleptic Gregorian -> Unix epoch days).
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

fn rewrite_s3_namespace_uri(req: &mut http::Request<Incoming>) {
    let Some(ns) = req
        .headers()
        .get("x-rustack-namespace")
        .and_then(|v| v.to_str().ok())
        .and_then(rustack_core::tenant::normalize_isolated_namespace)
    else {
        return;
    };
    let prefix = rustack_core::tenant::s3_namespace_prefix(ns);
    let path = req.uri().path();
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() || trimmed.starts_with(&prefix) {
        return;
    }
    let new_path = format!("/{prefix}{trimmed}");
    let new_pq = match req.uri().query() {
        Some(q) => format!("{new_path}?{q}"),
        None => new_path,
    };
    let mut parts = req.uri().clone().into_parts();
    if let Ok(pq) = new_pq.parse::<http::uri::PathAndQuery>() {
        parts.path_and_query = Some(pq);
        if let Ok(uri) = http::Uri::from_parts(parts) {
            *req.uri_mut() = uri;
        }
    }
}

fn extract_sigv4_region(req: &http::Request<Incoming>) -> Option<Box<str>> {
    req.headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|auth| auth.split("Credential=").nth(1))
        .and_then(|rest| rest.split('/').nth(2))
        .filter(|s| !s.is_empty())
        .map(Box::from)
}

fn extract_principal(req: &http::Request<Incoming>) -> Box<str> {
    req.headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|auth| auth.split("Credential=").nth(1))
        .and_then(|rest| rest.split('/').next())
        .filter(|s| !s.is_empty())
        .unwrap_or("anonymous")
        .into()
}

fn build_resource_arn(meta: &RequestMeta) -> String {
    match meta.service {
        "s3" => match (&meta.resource, &meta.key) {
            (Some(b), Some(k)) => format!("arn:aws:s3:::{b}/{k}"),
            (Some(b), None) => format!("arn:aws:s3:::{b}"),
            _ => "arn:aws:s3:::*".to_owned(),
        },
        "dynamodb" => match &meta.resource {
            Some(t) => format!("arn:aws:dynamodb:*:*:table/{t}"),
            None => "arn:aws:dynamodb:*:*:table/*".to_owned(),
        },
        "sqs" => match &meta.resource {
            Some(q) => format!("arn:aws:sqs:*:000000000000:{q}"),
            None => "arn:aws:sqs:*:*:*".to_owned(),
        },
        other => format!("arn:aws:{other}:*:*:*"),
    }
}

fn request_deadline_seconds(
    selected_name: Option<&str>,
    path: &str,
    budgets: &RuntimeBudgets,
) -> u64 {
    match selected_name {
        Some("s3") => budgets.s3_body_total_seconds,
        Some("lambda") if path.ends_with("/invocations") || path.starts_with("/lambda-url/") => {
            budgets.lambda_invoke_seconds
        }
        _ => budgets.request_seconds,
    }
}

async fn await_service_response(
    service_future: Option<BoxedGatewayFuture>,
    owns_deadline: bool,
    request_seconds: u64,
) -> Response<GatewayBody> {
    match service_future {
        Some(future) if owns_deadline => match future.await {
            Ok(response) => response,
            Err(never) => match never {},
        },
        Some(future) => {
            match tokio::time::timeout(Duration::from_secs(request_seconds), future).await {
                Ok(Ok(response)) => response,
                Err(_) => json_response(
                    StatusCode::GATEWAY_TIMEOUT,
                    &serde_json::json!({"error": "request deadline exceeded"}),
                ),
                Ok(Err(never)) => match never {},
            }
        }
        None => json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({"error": "no service matched the request"}),
        ),
    }
}

fn wrap_response_body(
    response: Response<GatewayBody>,
    budget: &RuntimeBudgets,
    modifier: BodyModifier,
    permit: OwnedSemaphorePermit,
) -> Response<GatewayBody> {
    let Ok(response_budget) = BodyBudget::new(
        budget.s3_object_body_bytes,
        Duration::from_secs(budget.s3_body_total_seconds),
        Duration::from_secs(budget.body_idle_seconds),
    ) else {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &serde_json::json!({"error": "invalid response budget"}),
        );
    };
    response.map(|body| {
        let body = match modifier {
            BodyModifier::None => body,
            BodyModifier::Truncate(after_bytes) => TruncatedBody {
                inner: body,
                remaining: after_bytes,
                fail_next: false,
                yield_before_fail: false,
                truncated: false,
            }
            .boxed(),
            BodyModifier::Corrupt(offset) => CorruptedBody {
                inner: body,
                target_offset: offset,
                seen_bytes: 0,
                corrupted: false,
            }
            .boxed(),
            BodyModifier::Throttle(bytes_per_sec) => ThrottledBody {
                inner: body,
                bytes_per_sec,
                sleep: None,
                pending_frame: None,
            }
            .boxed(),
            BodyModifier::Reset => ResetBody.boxed(),
            BodyModifier::Blackhole(duration_ms) => BlackholeBody {
                sleep: Box::pin(tokio::time::sleep(Duration::from_millis(duration_ms))),
                done: false,
            }
            .boxed(),
        };
        PermitBody {
            inner: BudgetedBody::new(body, response_budget),
            permit: Some(permit),
        }
        .boxed()
    })
}

struct ResetBody;

impl Body for ResetBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Poll::Ready(Some(Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "injected transport TCP reset",
        ))))
    }
}

struct BlackholeBody {
    sleep: Pin<Box<tokio::time::Sleep>>,
    done: bool,
}

impl Body for BlackholeBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        match this.sleep.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(()) => {
                this.done = true;
                Poll::Ready(Some(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "injected transport blackhole timeout",
                ))))
            }
        }
    }
}

struct TruncatedBody {
    inner: GatewayBody,
    remaining: usize,
    fail_next: bool,
    yield_before_fail: bool,
    truncated: bool,
}

impl Body for TruncatedBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.truncated {
            return Poll::Ready(None);
        }
        if this.fail_next {
            if this.yield_before_fail {
                this.yield_before_fail = false;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            this.fail_next = false;
            this.truncated = true;
            return Poll::Ready(Some(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "injected body truncation",
            ))));
        }
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                Ok(data) => {
                    if data.len() <= this.remaining {
                        this.remaining -= data.len();
                        Poll::Ready(Some(Ok(Frame::data(data))))
                    } else if this.remaining > 0 {
                        let prefix = data.slice(..this.remaining);
                        this.remaining = 0;
                        this.fail_next = true;
                        this.yield_before_fail = true;
                        Poll::Ready(Some(Ok(Frame::data(prefix))))
                    } else {
                        this.fail_next = true;
                        this.yield_before_fail = true;
                        Poll::Ready(Some(Ok(Frame::data(Bytes::new()))))
                    }
                }
                Err(other) => Poll::Ready(Some(Ok(other))),
            },
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.truncated || (!self.fail_next && self.inner.is_end_stream())
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

struct CorruptedBody {
    inner: GatewayBody,
    target_offset: usize,
    seen_bytes: usize,
    corrupted: bool,
}

impl Body for CorruptedBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) if !this.corrupted => match frame.into_data() {
                Ok(data) => {
                    let end = this.seen_bytes.saturating_add(data.len());
                    if this.target_offset >= this.seen_bytes && this.target_offset < end {
                        let local_idx = this.target_offset - this.seen_bytes;
                        let mut mutated = data.to_vec();
                        mutated[local_idx] ^= 0xFF;
                        this.corrupted = true;
                        this.seen_bytes = end;
                        Poll::Ready(Some(Ok(Frame::data(Bytes::from(mutated)))))
                    } else {
                        this.seen_bytes = end;
                        Poll::Ready(Some(Ok(Frame::data(data))))
                    }
                }
                Err(other) => Poll::Ready(Some(Ok(other))),
            },
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

struct ThrottledBody {
    inner: GatewayBody,
    bytes_per_sec: u64,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
    pending_frame: Option<Frame<Bytes>>,
}

impl Body for ThrottledBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if let Some(ref mut sleep) = this.sleep {
            match sleep.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(()) => {
                    this.sleep = None;
                    if let Some(frame) = this.pending_frame.take() {
                        return Poll::Ready(Some(Ok(frame)));
                    }
                }
            }
        }
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                let len = frame.data_ref().map_or(0, Bytes::len) as u64;
                if len > 0 && this.bytes_per_sec > 0 {
                    let delay_us = len.saturating_mul(1_000_000) / this.bytes_per_sec;
                    if delay_us > 0 {
                        let mut sleep =
                            Box::pin(tokio::time::sleep(Duration::from_micros(delay_us)));
                        if sleep.as_mut().poll(cx).is_pending() {
                            this.sleep = Some(sleep);
                            this.pending_frame = Some(frame);
                            return Poll::Pending;
                        }
                    }
                }
                Poll::Ready(Some(Ok(frame)))
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.pending_frame.is_none() && self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

fn infer_s3_operation(
    method: &Method,
    has_bucket: bool,
    has_key: bool,
    query: &str,
) -> &'static str {
    match (method.as_str(), has_bucket, has_key) {
        ("GET", false, _) => "ListBuckets",
        ("GET", true, false) => "ListObjectsV2",
        ("GET", true, true) => "GetObject",
        ("HEAD", true, false) => "HeadBucket",
        ("HEAD", true, true) => "HeadObject",
        ("PUT", true, false) => "CreateBucket",
        ("PUT", true, true) if query.contains("partNumber=") => "UploadPart",
        ("PUT", true, true) => "PutObject",
        ("POST", true, false) if query.contains("delete") => "DeleteObjects",
        ("POST", true, true) if query.contains("uploadId=") => "CompleteMultipartUpload",
        ("POST", true, true) if query.contains("uploads") => "CreateMultipartUpload",
        ("DELETE", true, false) => "DeleteBucket",
        ("DELETE", true, true) if query.contains("uploadId=") => "AbortMultipartUpload",
        ("DELETE", true, true) => "DeleteObject",
        _ => "S3Request",
    }
}

fn build_fault_error_response(
    service_name: &str,
    code: &str,
    message: Option<&str>,
    status_override: Option<u16>,
    cancellation_reason: Option<&str>,
) -> Response<GatewayBody> {
    let msg = message.unwrap_or("Injected fault error");
    if service_name == "s3" {
        let default_status = match code {
            "SlowDown" | "ServiceUnavailable" => 503,
            "AccessDenied" => 403,
            "NoSuchKey" | "NoSuchBucket" => 404,
            "PreconditionFailed" => 412,
            _ => 500,
        };
        let status = StatusCode::from_u16(status_override.unwrap_or(default_status))
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let xml = format!(
            "<?xml version=\"1.0\" \
             encoding=\"UTF-8\"?><Error><Code>{}</Code><Message>{}</Message></Error>",
            escape_xml(code),
            escape_xml(msg),
        );
        let mut response = Response::new(gateway_body_from_string(xml));
        *response.status_mut() = status;
        response.headers_mut().insert(
            CONTENT_TYPE,
            http::HeaderValue::from_static("application/xml"),
        );
        return response;
    }

    if service_name == "dynamodb" || service_name == "dynamodbstreams" {
        let default_status = if code.contains("Internal") {
            500
        } else if code.contains("Unavailable") {
            503
        } else {
            400
        };
        let status = StatusCode::from_u16(status_override.unwrap_or(default_status))
            .unwrap_or(StatusCode::BAD_REQUEST);
        let prefix = if service_name == "dynamodbstreams" {
            "DynamoDBStreams_20120810"
        } else {
            "com.amazonaws.dynamodb.v20120810"
        };
        let payload = if let Some(reason) = cancellation_reason {
            serde_json::json!({
                "__type": format!("{prefix}#{code}"),
                "message": msg,
                "CancellationReasons": [{ "Code": reason, "Message": msg }],
            })
        } else {
            serde_json::json!({
                "__type": format!("{prefix}#{code}"),
                "message": msg,
            })
        };
        let mut response = json_response(status, &payload);
        response.headers_mut().insert(
            CONTENT_TYPE,
            http::HeaderValue::from_static("application/x-amz-json-1.0"),
        );
        return response;
    }

    let status = StatusCode::from_u16(status_override.unwrap_or(500))
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json_response(
        status,
        &serde_json::json!({ "__type": code, "message": msg }),
    )
}

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

struct PermitBody {
    inner: BudgetedBody<GatewayBody>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Body for PermitBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(None) => {
                this.permit.take();
                Poll::Ready(None)
            }
            Poll::Ready(Some(Err(error))) => {
                this.permit.take();
                Poll::Ready(Some(Err(io::Error::other(error))))
            }
            other => other.map(|frame| frame.map(|result| result.map_err(io::Error::other))),
        }
    }
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

fn capability(name: &'static str) -> Capability {
    let snapshot = crate::snapshot::snapshot_coverage(name);
    let execution = match name {
        "lambda" => "explicit backend required; native is trusted-code-only",
        "stepfunctions" => {
            "M1 STANDARD JSONPath; actual integrations and limits in workflows capability"
        }
        "events" => "SQS and Lambda targets supported; target availability validated",
        "sns" => "SQS targets validated",
        "fis" => "AWS FIS templates and experiments bridged onto live FaultRegistry",
        "scheduler" => "SimClock-driven at/rate/cron schedules delivering to SQS/SNS/EventBridge",
        "bedrock-runtime" => {
            "Deterministic InvokeModel, Converse & ConverseStream mock/chaos runtime"
        }
        "apigateway" => {
            "REST API v1 control plane, API keys/usage plans & live /_user_request_ execution"
        }
        "xray" => {
            "REST-JSON PutTraceSegments, TraceSummaries, BatchGetTraces & live fused ServiceGraph"
        }
        "route53" => {
            "REST-XML Hosted Zones, Record Sets, Health Checks & RegionBlackout-coupled \
             TestDNSAnswer"
        }
        "cognito-identity" => {
            "AWS JSON 1.1 Identity Pools bridging cognito-idp RS256 JWTs to temporary STS \
             credentials"
        }
        "bedrock-agent-runtime" => {
            "REST-JSON local Knowledge Base Retrieve, RetrieveAndGenerate, InvokeAgent & RAG chaos"
        }
        _ => "partial AWS compatibility; see service capability documentation",
    };
    Capability {
        name,
        status: "partial",
        snapshot,
        execution,
    }
}

/// Derive the health state of one registered service. Disabled is an explicit
/// capability (e.g. Lambda without an execution backend), not a failure.
fn service_status(
    name: &'static str,
    draining: bool,
    workers: &crate::runtime::WorkerDiagnostics,
) -> &'static str {
    if draining {
        return "draining";
    }
    if let Some(status) = workers.services.get(name) {
        return status;
    }
    if name == "lambda"
        && rustack_core::settings::var("LAMBDA_EXECUTOR")
            .ok()
            .as_deref()
            == Some("disabled")
    {
        return "disabled";
    }
    "running"
}

fn unavailable(message: &str) -> Response<GatewayBody> {
    let mut response = json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &serde_json::json!({"error": message}),
    );
    response
        .headers_mut()
        .insert(RETRY_AFTER, http::HeaderValue::from_static("1"));
    response.headers_mut().insert(
        http::header::HeaderName::from_static("x-rustack-internal-overload"),
        http::HeaderValue::from_static("true"),
    );
    response
}

fn is_health_check(method: &Method, path: &str) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
        && matches!(
            path,
            "/_localstack/health"
                | "/_health"
                | "/health"
                | "/_health/live"
                | "/_health/ready"
                | "/minio/health/live"
                | "/minio/health/ready"
                | "/minio/health/cluster"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_support_head_and_distinct_health_paths() {
        assert!(is_health_check(&Method::HEAD, "/_health/ready"));
        assert!(is_health_check(&Method::GET, "/_health/live"));
        assert!(!is_health_check(&Method::POST, "/_health"));
        assert!(!is_health_check(&Method::GET, "/bucket"));
    }

    #[test]
    fn test_should_report_snapshot_limits_without_full_support_claim() {
        assert_eq!(capability("sqs").snapshot, "resources-only");
        assert_eq!(capability("sns").snapshot, "unsupported");
        assert_eq!(capability("lambda").status, "partial");
    }

    #[tokio::test]
    async fn test_should_keep_permit_until_response_body_is_consumed()
    -> Result<(), Box<dyn std::error::Error>> {
        let admission = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&admission).acquire_owned().await?;
        let body = PermitBody {
            inner: BudgetedBody::new(gateway_body_from_string("data"), BodyBudget::control()),
            permit: Some(permit),
        };
        assert_eq!(admission.available_permits(), 0);
        let _ = body.collect().await?;
        assert_eq!(admission.available_permits(), 1);
        Ok(())
    }

    #[test]
    fn test_should_resolve_o1_dispatch_candidates_for_targets_and_sigv4() {
        let table = RouteDispatchTable {
            dynamodb: Some(0),
            sqs: Some(1),
            stepfunctions: Some(2),
            iam: Some(3),
            s3: Some(32),
            ..RouteDispatchTable::default()
        };

        let mut h = http::HeaderMap::new();
        h.insert(
            "x-amz-target",
            "DynamoDB_20120810.BatchWriteItem".parse().unwrap(),
        );
        assert_eq!(table.fast_candidate_parts(&h, "/"), Some(0));

        h.insert("x-amz-target", "AmazonSQS.SendMessage".parse().unwrap());
        assert_eq!(table.fast_candidate_parts(&h, "/"), Some(1));

        h.insert(
            "x-amz-target",
            "AWSStepFunctions.StartExecution".parse().unwrap(),
        );
        assert_eq!(table.fast_candidate_parts(&h, "/"), Some(2));

        let mut conflicting = http::HeaderMap::new();
        conflicting.append(
            "x-amz-target",
            "DynamoDB_20120810.ListTables".parse().unwrap(),
        );
        conflicting.append(
            "x-amz-target",
            "AWSStepFunctions.ListStateMachines".parse().unwrap(),
        );
        assert_eq!(table.fast_candidate_parts(&conflicting, "/"), None);

        let mut sig_s3 = http::HeaderMap::new();
        sig_s3.insert(
            AUTHORIZATION,
            "AWS4-HMAC-SHA256 Credential=test/20261226/us-east-1/s3/aws4_request, \
             SignedHeaders=host, Signature=ab"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            table.fast_candidate_parts(&sig_s3, "/my-bucket/key"),
            Some(32)
        );
        assert_eq!(
            table.fast_candidate_parts(&sig_s3, "/_aws/cloudfront/d1/"),
            None
        );

        let mut sig_iam = http::HeaderMap::new();
        sig_iam.insert(
            AUTHORIZATION,
            "AWS4-HMAC-SHA256 Credential=test/20261226/us-east-1/iam/aws4_request, \
             SignedHeaders=host, Signature=ab"
                .parse()
                .unwrap(),
        );
        assert_eq!(table.fast_candidate_parts(&sig_iam, "/"), Some(3));
    }
}

#[cfg(test)]
mod endpoint_tests;
