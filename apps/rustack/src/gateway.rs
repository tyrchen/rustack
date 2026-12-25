//! Gateway admission, routing, and explicit runtime health/capability reporting.

use std::{
    convert::Infallible,
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use bytes::Bytes;
use http::{
    Method, Response, StatusCode,
    header::{ALLOW, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER},
};
use http_body_util::BodyExt;
use hyper::{
    body::{Body, Frame, Incoming, SizeHint},
    service::Service,
};
use rustack_core::{
    faults::{FaultAction, FaultContext, FaultRegistry, FaultRuleSpec},
    http::{BodyBudget, BudgetedBody, collect_body},
    settings::RuntimeBudgets,
};
#[cfg(feature = "lambda")]
use rustack_lambda_core::docker::{GatewayInstanceId, GatewayReply};
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    runtime::RuntimeWorkers,
    service::{GatewayBody, ServiceRouter, gateway_body_from_string},
};

const RUNTIME_PROBE_PATH: &str = "/_rustack/runtime-probe";
const ADMIN_STATS_PATH: &str = "/_rustack/admin/stats";
const ADMIN_RESET_PATH: &str = "/_rustack/admin/reset";
const FAULTS_PATH: &str = "/_rustack/faults";
const FAULTS_PREFIX: &str = "/_rustack/faults/";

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

/// Routable services with shared process-level in-flight admission.
#[derive(Clone)]
pub(crate) struct GatewayService {
    services: Arc<Vec<Box<dyn ServiceRouter>>>,
    admission: Arc<Semaphore>,
    budgets: RuntimeBudgets,
    state: Arc<RuntimeStatus>,
    faults: Arc<FaultRegistry>,
    health_only: bool,
}

impl GatewayService {
    pub(crate) fn new(services: Vec<Box<dyn ServiceRouter>>) -> Self {
        let budgets = rustack_core::settings::budgets();
        Self {
            services: Arc::new(services),
            admission: Arc::new(Semaphore::new(budgets.requests)),
            budgets,
            state: Arc::new(RuntimeStatus {
                #[cfg(feature = "lambda")]
                instance: None,
                ready: AtomicBool::new(true),
                workers: Arc::new(RuntimeWorkers::default()),
            }),
            faults: Arc::new(FaultRegistry::default()),
            health_only: false,
        }
    }

    pub(crate) fn with_faults(mut self, faults: Arc<FaultRegistry>) -> Self {
        self.faults = faults;
        self
    }

    pub(crate) fn with_workers(mut self, workers: Arc<RuntimeWorkers>) -> Self {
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
        if path == ADMIN_STATS_PATH {
            if !matches!(*req.method(), Method::GET | Method::HEAD) {
                let mut reply = json_response(
                    StatusCode::METHOD_NOT_ALLOWED,
                    &serde_json::json!({"error": "admin stats requires GET or HEAD"}),
                );
                reply
                    .headers_mut()
                    .insert(ALLOW, http::HeaderValue::from_static("GET, HEAD"));
                return Some(reply);
            }
            let mut response = json_response(StatusCode::OK, &self.state.workers.admin_stats());
            if *req.method() == Method::HEAD {
                *response.body_mut() = gateway_body_from_string("");
            }
            return Some(response);
        }
        if path == ADMIN_RESET_PATH {
            if *req.method() != Method::POST {
                let mut reply = json_response(
                    StatusCode::METHOD_NOT_ALLOWED,
                    &serde_json::json!({"error": "admin reset requires POST"}),
                );
                reply
                    .headers_mut()
                    .insert(ALLOW, http::HeaderValue::from_static("POST"));
                return Some(reply);
            }
            return Some(json_response(
                StatusCode::OK,
                &self.state.workers.admin_reset(),
            ));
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
                &serde_json::json!({"version": env!("CARGO_PKG_VERSION"), "ready": ready, "faultsEnabled": self.faults.is_enabled(), "services": capabilities, "workers": workers, "workflows": workflows, "localEndpoints": {"apiGateway": "/_aws/execute-api/{apiId}/{stage}", "lambda": "/lambda-url/{functionName}/", "cloudFront": "/_aws/cloudfront/{distributionId}/"}, "limitations": ["No multi-tenant isolation or production IAM enforcement", "Snapshot resources-only services do not retain messages", "routed does not imply complete operation semantics"]}),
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
                &serde_json::json!({"version": env!("CARGO_PKG_VERSION"), "ready": ready, "services": services, "workers": workers}),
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

impl Service<http::Request<Incoming>> for GatewayService {
    type Response = Response<GatewayBody>;
    type Error = Infallible;
    type Future = BoxedGatewayFuture;

    fn call(&self, req: http::Request<Incoming>) -> Self::Future {
        let req_path = req.uri().path();
        if req_path == FAULTS_PATH || req_path.starts_with(FAULTS_PREFIX) {
            let faults = Arc::clone(&self.faults);
            return Box::pin(async move { Ok(handle_faults_api(&faults, req).await) });
        }
        if let Some(response) = self.diagnostics(&req) {
            return Box::pin(async { Ok(response) });
        }
        if self.health_only || !self.state.ready.load(Ordering::Acquire) {
            return Box::pin(async {
                Ok(unavailable(
                    "runtime is draining or connection capacity is full",
                ))
            });
        }
        let Ok(permit) = Arc::clone(&self.admission).try_acquire_owned() else {
            return Box::pin(async { Ok(unavailable("request capacity is full")) });
        };
        let selected_idx = self
            .services
            .iter()
            .position(|service| service.matches(&req));
        let selected = selected_idx.map(|idx| &self.services[idx]);
        let selected_name = selected.map(|service| service.name());

        // Zero-cost fast path: single atomic load when no chaos rules are installed.
        let injected_fault = if self.faults.has_active_rules() {
            selected_name
                .and_then(|service_name| evaluate_request_fault(&self.faults, service_name, &req))
        } else {
            None
        };

        if let Some(FaultAction::Error {
            code,
            message,
            status_code,
            cancellation_reason,
        }) = injected_fault
        {
            let service_name = selected_name.unwrap_or("unknown");
            let response = build_fault_error_response(
                service_name,
                &code,
                message.as_deref(),
                status_code,
                cancellation_reason.as_deref(),
            );
            return Box::pin(async move {
                drop(permit);
                Ok(response)
            });
        }

        // Object streams and synchronous invocations exceed the control deadline.
        let request_seconds =
            request_deadline_seconds(selected_name, req.uri().path(), &self.budgets);
        let owns_deadline = selected.is_some_and(|service| service.owns_request_deadline());
        let (delay_ms, truncate_after) = match injected_fault {
            Some(FaultAction::Delay { delay_ms }) => (Some(delay_ms), None),
            Some(FaultAction::TruncateBody { after_bytes }) => (None, Some(after_bytes)),
            _ => (None, None),
        };
        let (delayed_dispatch, immediate_future) =
            if let (Some(ms), Some(idx)) = (delay_ms, selected_idx) {
                (Some((ms, Arc::clone(&self.services), idx, req)), None)
            } else {
                (None, selected.map(|service| service.call(req)))
            };
        let budget = self.budgets.clone();
        Box::pin(async move {
            let service_future = if let Some((ms, services, idx, req)) = delayed_dispatch {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Some(services[idx].call(req))
            } else {
                immediate_future
            };
            let response =
                await_service_response(service_future, owns_deadline, request_seconds).await;
            Ok(wrap_response_body(
                response,
                &budget,
                truncate_after,
                permit,
            ))
        })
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
    truncate_after: Option<usize>,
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
        let body = match truncate_after {
            Some(after_bytes) => TruncatedBody {
                inner: body,
                remaining: after_bytes,
                fail_next: false,
                yield_before_fail: false,
                truncated: false,
            }
            .boxed(),
            None => body,
        };
        PermitBody {
            inner: BudgetedBody::new(body, response_budget),
            permit: Some(permit),
        }
        .boxed()
    })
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
            // Yield once with Pending so hyper flushes HTTP headers and any
            // buffered prefix bytes to the socket before terminating mid-body.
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

async fn handle_faults_api(
    faults: &FaultRegistry,
    req: http::Request<Incoming>,
) -> Response<GatewayBody> {
    if !faults.is_enabled() {
        return json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({
                "error": "fault injection is disabled; start rustack with --enable-faults or RUSTACK_ENABLE_FAULTS=true"
            }),
        );
    }

    let method = req.method().clone();
    let path = req.uri().path().to_owned();

    if path == FAULTS_PATH {
        return match method {
            Method::GET => json_response(
                StatusCode::OK,
                &serde_json::json!({ "rules": faults.list_rules() }),
            ),
            Method::POST => {
                let bytes = match collect_body(req.into_body(), BodyBudget::control()).await {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        return json_response(
                            StatusCode::BAD_REQUEST,
                            &serde_json::json!({ "error": format!("failed to read body: {error}") }),
                        );
                    }
                };
                let spec: FaultRuleSpec = match serde_json::from_slice(&bytes) {
                    Ok(spec) => spec,
                    Err(error) => {
                        return json_response(
                            StatusCode::BAD_REQUEST,
                            &serde_json::json!({ "error": format!("invalid fault rule JSON: {error}") }),
                        );
                    }
                };
                match faults.add_rule(spec) {
                    Ok(view) => json_response(StatusCode::CREATED, &view),
                    Err(message) => json_response(
                        StatusCode::BAD_REQUEST,
                        &serde_json::json!({ "error": message }),
                    ),
                }
            }
            Method::DELETE => {
                let cleared = faults.clear();
                json_response(StatusCode::OK, &serde_json::json!({ "cleared": cleared }))
            }
            _ => {
                let mut reply = json_response(
                    StatusCode::METHOD_NOT_ALLOWED,
                    &serde_json::json!({ "error": "faults endpoint supports GET, POST, DELETE" }),
                );
                reply
                    .headers_mut()
                    .insert(ALLOW, http::HeaderValue::from_static("GET, POST, DELETE"));
                reply
            }
        };
    }

    if let Some(id) = path.strip_prefix(FAULTS_PREFIX) {
        if id.is_empty() || id.contains('/') {
            return json_response(
                StatusCode::NOT_FOUND,
                &serde_json::json!({ "error": "invalid fault rule id" }),
            );
        }
        if method != Method::DELETE {
            let mut reply = json_response(
                StatusCode::METHOD_NOT_ALLOWED,
                &serde_json::json!({ "error": "fault rule item supports DELETE only" }),
            );
            reply
                .headers_mut()
                .insert(ALLOW, http::HeaderValue::from_static("DELETE"));
            return reply;
        }
        return if faults.remove_rule(id) {
            json_response(StatusCode::OK, &serde_json::json!({ "deleted": id }))
        } else {
            json_response(
                StatusCode::NOT_FOUND,
                &serde_json::json!({ "error": "fault rule not found" }),
            )
        };
    }

    json_response(
        StatusCode::NOT_FOUND,
        &serde_json::json!({ "error": "unknown fault endpoint" }),
    )
}

fn evaluate_request_fault(
    faults: &FaultRegistry,
    service_name: &str,
    req: &http::Request<Incoming>,
) -> Option<FaultAction> {
    if service_name == "s3" {
        let trimmed = req.uri().path().trim_start_matches('/');
        let (bucket, key) = match trimmed.split_once('/') {
            Some((b, k)) if !b.is_empty() && !k.is_empty() => (Some(b), Some(k)),
            Some((b, _)) if !b.is_empty() => (Some(b), None),
            None if !trimmed.is_empty() => (Some(trimmed), None),
            _ => (None, None),
        };
        let query = req.uri().query().unwrap_or("");
        let operation = infer_s3_operation(req.method(), bucket.is_some(), key.is_some(), query);
        let ctx = FaultContext {
            service: "s3",
            operation: Some(operation),
            resource: bucket,
            key,
        };
        return faults.evaluate_gateway(&ctx);
    }

    let target_op = req
        .headers()
        .get("x-amz-target")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.rsplit_once('.').map(|(_, op)| op));
    let ctx = FaultContext {
        service: service_name,
        operation: target_op,
        resource: None,
        key: None,
    };
    faults.evaluate_gateway(&ctx)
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
        "sns" | "events" => "SQS targets only; target availability validated",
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
    response
}

fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response<GatewayBody> {
    let (status, body) = match serde_json::to_string(value) {
        Ok(body) => (status, body),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "{\"error\":\"diagnostic serialization failed\"}".to_owned(),
        ),
    };
    let mut response = Response::new(gateway_body_from_string(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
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
}

#[cfg(test)]
mod endpoint_tests;
