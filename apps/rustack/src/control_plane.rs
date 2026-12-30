//! Control plane HTTP handlers (`/_rustack/*`) for observability, simulation,
//! FinOps attribution, IAM audit/enforcement, chaos faults, hot snapshots, and
//! embedded Inspector UI.

use std::sync::Arc;

use http::{
    Method, Response, StatusCode,
    header::{ALLOW, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE},
};
use hyper::body::Incoming;
use rustack_core::{
    faults::{FaultRegistry, FaultRuleSpec},
    finops::FinOpsTracker,
    health_guard::BenchmarkHealthGuard,
    http::{BodyBudget, collect_body},
    iam_eval::{IamEvaluator, IamMode, PolicyDocument},
    memory_governor::GlobalMemoryGovernor,
    metrics::GatewayMetrics,
    physics::{PhysicsConfig, PhysicsEngine, PhysicsProfile},
    recorder::{RecorderFilter, RequestRecorder},
    tenant::NamespaceRegistry,
    trace_ctx::TraceStore,
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::{
    inspector::INSPECTOR_HTML,
    runtime::RuntimeWorkers,
    service::{GatewayBody, gateway_body_from_string},
};

/// Security policy protecting `/_rustack/*` control-plane endpoints.
#[derive(Debug, Clone, Default)]
pub(crate) struct AdminSecurity {
    /// Optional secret token validated in constant time via `X-Rustack-Admin-Token`
    /// or `Authorization: Bearer <token>` for all control-plane endpoints.
    pub(crate) token: Option<Arc<SecretString>>,
    /// Optional read-only token granting `GET`/`HEAD` access to observability
    /// endpoints without permitting mutating actions (`reset`/`faults`/`clock`).
    pub(crate) readonly_token: Option<Arc<SecretString>>,
    /// Fail closed on mutating control endpoints when bound to a non-loopback address
    /// without a token or dedicated loopback admin listener.
    pub(crate) fail_closed_non_loopback: bool,
}

#[derive(Deserialize)]
struct RecorderToggle {
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PhysicsUpdate {
    Full(PhysicsConfig),
    Preset { profile: PhysicsProfile },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReproBundle {
    seed: Option<u64>,
    physics: Option<PhysicsConfig>,
    iam_mode: Option<IamMode>,
    #[serde(default)]
    fault_rules: Vec<FaultRuleSpec>,
}

#[derive(Deserialize, Default)]
struct BaselineReq {
    label: Option<String>,
}

impl AdminSecurity {
    fn extract_token(req: &http::Request<Incoming>) -> Option<&str> {
        req.headers()
            .get("x-rustack-admin-token")
            .and_then(|v| v.to_str().ok())
            .or_else(|| {
                req.headers()
                    .get(AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("Bearer "))
            })
    }

    fn matches_secret(provided: Option<&str>, expected: &SecretString) -> bool {
        provided.is_some_and(|got| {
            bool::from(got.as_bytes().ct_eq(expected.expose_secret().as_bytes()))
        })
    }

    /// Authorize a read-only observability request (accepts admin OR read-only token
    /// when `readonly_token` is configured; open when no read-only token is configured).
    pub(crate) fn authorize_read(
        &self,
        req: &http::Request<Incoming>,
    ) -> Result<(), Box<Response<GatewayBody>>> {
        let Some(ref ro_expected) = self.readonly_token else {
            return Ok(());
        };
        let provided = Self::extract_token(req);
        let ok = Self::matches_secret(provided, ro_expected)
            || self
                .token
                .as_ref()
                .is_some_and(|admin| Self::matches_secret(provided, admin));
        if ok {
            Ok(())
        } else {
            Err(Box::new(json_response(
                StatusCode::UNAUTHORIZED,
                &serde_json::json!({
                    "error": "missing or invalid X-Rustack-Admin-Token (read-only or admin token required)"
                }),
            )))
        }
    }

    /// Authorize a control-plane mutation request.
    pub(crate) fn authorize(
        &self,
        req: &http::Request<Incoming>,
    ) -> Result<(), Box<Response<GatewayBody>>> {
        if let Some(ref expected) = self.token {
            let provided = Self::extract_token(req);
            if !Self::matches_secret(provided, expected) {
                return Err(Box::new(json_response(
                    StatusCode::UNAUTHORIZED,
                    &serde_json::json!({
                        "error": "missing or invalid X-Rustack-Admin-Token"
                    }),
                )));
            }
            return Ok(());
        }
        if self.fail_closed_non_loopback {
            return Err(Box::new(json_response(
                StatusCode::FORBIDDEN,
                &serde_json::json!({
                    "error": "mutating control-plane endpoints are disabled on non-loopback binds; configure RUSTACK_ADMIN_TOKEN or --admin-listen 127.0.0.1:<port>"
                }),
            )));
        }
        Ok(())
    }
}

/// Shared state for all `/_rustack/*` simulation, observability, and chaos endpoints.
#[derive(Clone)]
pub(crate) struct ControlPlane {
    pub(crate) faults: Arc<FaultRegistry>,
    pub(crate) metrics: Arc<GatewayMetrics>,
    pub(crate) recorder: Arc<RequestRecorder>,
    pub(crate) physics: Arc<PhysicsEngine>,
    pub(crate) finops: Arc<FinOpsTracker>,
    pub(crate) iam: Arc<IamEvaluator>,
    pub(crate) health_guard: Arc<BenchmarkHealthGuard>,
    pub(crate) namespaces: Arc<NamespaceRegistry>,
    pub(crate) traces: Arc<TraceStore>,
    pub(crate) workers: Arc<RuntimeWorkers>,
    pub(crate) security: AdminSecurity,
}

impl ControlPlane {
    /// Returns `true` if `path` is owned by the extended `/_rustack/*` control plane.
    pub(crate) fn owns_path(path: &str) -> bool {
        path == "/_rustack/ui"
            || path == "/_rustack/metrics"
            || path == "/_rustack/metrics/json"
            || path == "/_rustack/health/guard"
            || path == "/_rustack/namespaces"
            || path.starts_with("/_rustack/namespaces/")
            || path == "/_rustack/traces"
            || path == "/_rustack/repro/export"
            || path == "/_rustack/repro/load"
            || path == "/_rustack/report/well-architected"
            || path == "/_rustack/recorder"
            || path == "/_rustack/clock"
            || path.starts_with("/_rustack/clock/")
            || path == "/_rustack/physics"
            || path.starts_with("/_rustack/physics/")
            || path == "/_rustack/finops/report"
            || path == "/_rustack/finops/reset"
            || path == "/_rustack/finops/baseline"
            || path == "/_rustack/finops/diff"
            || path == "/_rustack/finops/what-if"
            || path.starts_with("/_rustack/browse/")
            || path.starts_with("/_rustack/iam/")
            || path == "/_rustack/faults"
            || path.starts_with("/_rustack/faults/")
            || path == "/_rustack/chaos/scorecard"
            || path == "/_rustack/chaos/scorecard/reset"
            || path == "/_rustack/bedrock/rules"
            || path == "/_rustack/snapshots/hot"
            || path.starts_with("/_rustack/snapshots/hot/")
            || path == "/_rustack/admin/stats"
            || path == "/_rustack/admin/reset"
            || path == "/_rustack/admin/cognito/rotate-keys"
            || path == "/_rustack/admin/secrets/rotate"
            || path == "/_rustack/admin/route53/health"
            || path == "/_rustack/admin/bedrock/kb"
            || path == "/_rustack/xray/service-graph"
            || path == "/_rustack/lifecycle"
    }

    /// Dispatch a `/_rustack/*` control-plane request.
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn handle(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        let path = req.uri().path().to_owned();
        let method = req.method().clone();

        if path == "/_rustack/ui" {
            return handle_ui(&method);
        }
        if path == "/_rustack/metrics" {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            return self.handle_metrics_prometheus(&method);
        }
        if path == "/_rustack/metrics/json" {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            return json_response(StatusCode::OK, &self.metrics.snapshot());
        }
        if path == "/_rustack/health/guard" {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            return self.handle_health_guard(&method);
        }
        if path == "/_rustack/namespaces" || path.starts_with("/_rustack/namespaces/") {
            return self.handle_namespaces(&req);
        }
        if path == "/_rustack/traces" {
            return self.handle_traces(&req);
        }
        if path == "/_rustack/repro/export" || path == "/_rustack/repro/load" {
            return self.handle_repro(req).await;
        }
        if path == "/_rustack/report/well-architected" {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            return self.handle_well_architected(&method);
        }
        if path == "/_rustack/admin/stats" {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            return self.handle_admin_stats(&method);
        }
        if path == "/_rustack/admin/reset" {
            if let Err(resp) = self.security.authorize(&req) {
                return *resp;
            }
            return self.handle_admin_reset(&method);
        }
        if path == "/_rustack/admin/cognito/rotate-keys" {
            return self.handle_cognito_rotate_keys(req).await;
        }
        if path == "/_rustack/admin/secrets/rotate" {
            return self.handle_secrets_rotate(req).await;
        }
        if path == "/_rustack/admin/route53/health" {
            return self.handle_route53_health(req).await;
        }
        if path == "/_rustack/admin/bedrock/kb" {
            return self.handle_bedrock_kb(req).await;
        }
        if path == "/_rustack/xray/service-graph" {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            if !matches!(method, Method::GET | Method::HEAD) {
                return method_not_allowed("GET, HEAD", "xray service-graph requires GET or HEAD");
            }
            return match &self.workers.xray {
                Some(xray) => json_response(StatusCode::OK, &xray.build_service_graph()),
                None => json_response(StatusCode::OK, &serde_json::json!({ "Services": [] })),
            };
        }
        if path == "/_rustack/chaos/scorecard" || path == "/_rustack/chaos/scorecard/reset" {
            return self.handle_chaos_scorecard(&req, &path);
        }
        if path == "/_rustack/bedrock/rules" {
            return self.handle_bedrock_rules(req).await;
        }
        if path == "/_rustack/lifecycle" {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            if !matches!(method, Method::GET | Method::HEAD) {
                return method_not_allowed("GET, HEAD", "lifecycle requires GET or HEAD");
            }
            return json_response(StatusCode::OK, &self.workers.lifecycle_report());
        }
        if path == "/_rustack/recorder" {
            return self.handle_recorder(req).await;
        }
        if path == "/_rustack/clock" || path.starts_with("/_rustack/clock/") {
            return self.handle_clock(req).await;
        }
        if path == "/_rustack/physics" || path.starts_with("/_rustack/physics/") {
            return self.handle_physics(req).await;
        }
        if path.starts_with("/_rustack/finops/") {
            return self.handle_finops(req).await;
        }
        if path.starts_with("/_rustack/browse/") {
            return self.handle_browse(&req).await;
        }
        if path.starts_with("/_rustack/iam/") {
            return self.handle_iam(req).await;
        }
        if path == "/_rustack/faults" || path.starts_with("/_rustack/faults/") {
            return self.handle_faults(req).await;
        }
        if path == "/_rustack/snapshots/hot" || path.starts_with("/_rustack/snapshots/hot/") {
            return self.handle_hot_snapshots(req).await;
        }
        json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({"error": "unknown control-plane path"}),
        )
    }

    async fn handle_bedrock_rules(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        let Some(ref bedrock) = self.workers.bedrock else {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({ "error": "bedrock-runtime service is not enabled" }),
            );
        };
        let method = req.method().clone();
        if matches!(method, Method::GET | Method::HEAD) {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            return json_response(StatusCode::OK, &bedrock.snapshot());
        }
        if let Err(resp) = self.security.authorize(&req) {
            return *resp;
        }
        match method {
            Method::POST => {
                let spec: crate::services::bedrock::BedrockRuleSpec = match read_json(req).await {
                    Ok(v) => v,
                    Err(resp) => return *resp,
                };
                let rec = bedrock.add_rule(spec);
                json_response(StatusCode::CREATED, &rec)
            }
            Method::DELETE => {
                bedrock.reset();
                json_response(StatusCode::OK, &serde_json::json!({ "status": "cleared" }))
            }
            _ => method_not_allowed(
                "GET, HEAD, POST, DELETE",
                "bedrock rules require GET, POST, or DELETE",
            ),
        }
    }

    fn handle_chaos_scorecard(
        &self,
        req: &http::Request<Incoming>,
        path: &str,
    ) -> Response<GatewayBody> {
        let method = req.method();
        if path == "/_rustack/chaos/scorecard" {
            if let Err(resp) = self.security.authorize_read(req) {
                return *resp;
            }
            if !matches!(*method, Method::GET | Method::HEAD) {
                return method_not_allowed("GET, HEAD", "chaos scorecard requires GET or HEAD");
            }
            return json_response(StatusCode::OK, &self.faults.scorecard());
        }
        if let Err(resp) = self.security.authorize(req) {
            return *resp;
        }
        if *method != Method::POST {
            return method_not_allowed("POST", "chaos scorecard reset requires POST");
        }
        self.faults.reset_scorecard();
        json_response(StatusCode::OK, &serde_json::json!({ "status": "ok" }))
    }

    async fn handle_cognito_rotate_keys(
        &self,
        req: http::Request<Incoming>,
    ) -> Response<GatewayBody> {
        if let Err(resp) = self.security.authorize(&req) {
            return *resp;
        }
        if *req.method() != Method::POST {
            return method_not_allowed("POST", "cognito key rotation requires POST");
        }
        let payload: serde_json::Value = match read_json(req).await {
            Ok(v) => v,
            Err(resp) => return *resp,
        };
        let Some(pool_id) = payload
            .get("userPoolId")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return json_response(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({ "error": "userPoolId is required" }),
            );
        };
        let revoke_previous = payload
            .get("revokePrevious")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let Some(ref cog) = self.workers.cognito else {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({ "error": "cognito-idp service is not enabled" }),
            );
        };
        match cog.rotate_keys(pool_id, revoke_previous) {
            Ok(result) => json_response(StatusCode::OK, &result),
            Err(err) => json_response(StatusCode::NOT_FOUND, &serde_json::json!({ "error": err })),
        }
    }

    #[cfg_attr(
        not(feature = "secretsmanager"),
        allow(
            unused_variables,
            clippy::unused_async,
            clippy::unused_async_trait_impl
        )
    )]
    async fn handle_secrets_rotate(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        if let Err(resp) = self.security.authorize(&req) {
            return *resp;
        }
        if *req.method() != Method::POST {
            return method_not_allowed("POST", "secrets rotation requires POST");
        }
        #[cfg(feature = "secretsmanager")]
        {
            let payload: serde_json::Value = match read_json(req).await {
                Ok(v) => v,
                Err(resp) => return *resp,
            };
            let Some(secret_id) = payload
                .get("secretId")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &serde_json::json!({ "error": "secretId is required" }),
                );
            };
            let new_value = payload
                .get("newSecretString")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let promote_immediately = payload
                .get("promoteImmediately")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            let Some(ref sm) = self.workers.secretsmanager else {
                return json_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    &serde_json::json!({ "error": "secretsmanager service is not enabled" }),
                );
            };
            match sm.force_rotate_secret(secret_id, new_value, promote_immediately) {
                Ok((arn, name, version_id, stage)) => json_response(
                    StatusCode::OK,
                    &serde_json::json!({
                        "arn": arn,
                        "name": name,
                        "versionId": version_id,
                        "stage": stage,
                    }),
                ),
                Err(err) => json_response(
                    StatusCode::BAD_REQUEST,
                    &serde_json::json!({ "error": err.to_string() }),
                ),
            }
        }
        #[cfg(not(feature = "secretsmanager"))]
        {
            json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({ "error": "secretsmanager feature is not enabled" }),
            )
        }
    }

    async fn handle_route53_health(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        if let Err(resp) = self.security.authorize(&req) {
            return *resp;
        }
        if *req.method() != Method::POST {
            return method_not_allowed("POST", "route53 health override requires POST");
        }
        let payload: serde_json::Value = match read_json(req).await {
            Ok(v) => v,
            Err(resp) => return *resp,
        };
        let Some(hc_id) = payload
            .get("healthCheckId")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return json_response(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({ "error": "healthCheckId is required" }),
            );
        };
        let healthy = payload
            .get("healthy")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        let Some(ref r53) = self.workers.route53 else {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({ "error": "route53 service is not enabled" }),
            );
        };
        match r53.set_health_check_status(hc_id, healthy) {
            Ok(out) => json_response(StatusCode::OK, &out),
            Err(err) => json_response(StatusCode::NOT_FOUND, &serde_json::json!({ "error": err })),
        }
    }

    async fn handle_bedrock_kb(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        let method = req.method().clone();
        if matches!(method, Method::GET | Method::HEAD) {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            return match &self.workers.bedrock_agent {
                Some(ba) => json_response(StatusCode::OK, &ba.stats_summary()),
                None => json_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    &serde_json::json!({ "error": "bedrock-agent-runtime is not enabled" }),
                ),
            };
        }
        if let Err(resp) = self.security.authorize(&req) {
            return *resp;
        }
        let Some(ref ba) = self.workers.bedrock_agent else {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({ "error": "bedrock-agent-runtime is not enabled" }),
            );
        };
        match method {
            Method::DELETE => {
                ba.reset();
                json_response(StatusCode::OK, &serde_json::json!({ "status": "ok" }))
            }
            Method::POST => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct UpsertKbBody {
                    knowledge_base_id: String,
                    #[serde(default)]
                    documents: Vec<crate::services::bedrock_agent::KbDocument>,
                    #[serde(default)]
                    chaos: Option<crate::services::bedrock_agent::KbChaosConfig>,
                }
                let body: UpsertKbBody = match read_json(req).await {
                    Ok(v) => v,
                    Err(resp) => return *resp,
                };
                let out = ba.upsert_kb(&body.knowledge_base_id, body.documents, body.chaos);
                json_response(StatusCode::OK, &out)
            }
            _ => method_not_allowed("GET, POST, DELETE", "bedrock kb supports GET, POST, DELETE"),
        }
    }

    fn handle_metrics_prometheus(&self, method: &Method) -> Response<GatewayBody> {
        if !matches!(*method, Method::GET | Method::HEAD) {
            return method_not_allowed("GET, HEAD", "metrics requires GET or HEAD");
        }
        let mut gauges = self.workers.prometheus_gauges();
        let guard_snap = self
            .health_guard
            .snapshot(self.metrics.internal_overload_total());
        let mem_snap = GlobalMemoryGovernor::global().snapshot();
        gauges.push((
            "rustack_scheduler_stall_us",
            "Tokio scheduler timer wake-up overshoot in microseconds.",
            guard_snap.scheduler_stall_us,
        ));
        gauges.push((
            "rustack_open_fds",
            "Open file descriptors in the Rustack process.",
            guard_snap.open_fds,
        ));
        gauges.push((
            "rustack_benchmark_distorted",
            "1 if emulator self-health indicates benchmark results may be distorted.",
            u64::from(guard_snap.benchmark_distorted),
        ));
        gauges.push((
            "rustack_memory_used_bytes",
            "Unified memory governor accounted bytes.",
            mem_snap.used_bytes,
        ));
        gauges.push((
            "rustack_stale_reads_total",
            "Total eventually-consistent stale reads served under physics lag.",
            self.physics.stale_reads_total(),
        ));
        let body = if *method == Method::HEAD {
            String::new()
        } else {
            self.metrics.render_prometheus(&gauges)
        };
        let mut resp = Response::new(gateway_body_from_string(body));
        *resp.status_mut() = StatusCode::OK;
        resp.headers_mut().insert(
            CONTENT_TYPE,
            http::HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        );
        resp.headers_mut()
            .insert(CACHE_CONTROL, http::HeaderValue::from_static("no-store"));
        resp
    }

    fn handle_health_guard(&self, method: &Method) -> Response<GatewayBody> {
        if *method != Method::GET {
            return method_not_allowed("GET", "health guard requires GET");
        }
        let guard = self
            .health_guard
            .snapshot(self.metrics.internal_overload_total());
        let memory = GlobalMemoryGovernor::global().snapshot();
        json_response(
            StatusCode::OK,
            &serde_json::json!({
                "schedulerStallUs": guard.scheduler_stall_us,
                "windowMaxSchedulerStallUs": guard.window_max_scheduler_stall_us,
                "maxSchedulerStallUs": guard.max_scheduler_stall_us,
                "openFds": guard.open_fds,
                "spillActive": guard.spill_active,
                "internalOverloadTotal": guard.internal_overload_total,
                "benchmarkDistorted": guard.benchmark_distorted,
                "reasons": guard.reasons,
                "memoryGovernor": memory,
            }),
        )
    }

    fn handle_namespaces(&self, req: &http::Request<Incoming>) -> Response<GatewayBody> {
        let path = req.uri().path();
        let method = req.method();
        if path == "/_rustack/namespaces" && *method == Method::GET {
            if let Err(resp) = self.security.authorize_read(req) {
                return *resp;
            }
            return json_response(
                StatusCode::OK,
                &serde_json::json!({ "namespaces": self.namespaces.list() }),
            );
        }
        if let Some(ns) = path.strip_prefix("/_rustack/namespaces/")
            && *method == Method::DELETE
        {
            if let Err(resp) = self.security.authorize(req) {
                return *resp;
            }
            let removed = self.namespaces.remove(ns);
            let (deleted_tables, deleted_buckets) = self.workers.cleanup_namespace(ns);
            return json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "namespace": ns,
                    "removed": removed,
                    "deletedTables": deleted_tables,
                    "deletedBuckets": deleted_buckets,
                }),
            );
        }
        method_not_allowed("GET, DELETE", "namespaces supports GET and DELETE")
    }

    fn handle_traces(&self, req: &http::Request<Incoming>) -> Response<GatewayBody> {
        match *req.method() {
            Method::GET => {
                if let Err(resp) = self.security.authorize_read(req) {
                    return *resp;
                }
                let params: Vec<(String, String)> = req
                    .uri()
                    .query()
                    .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
                    .unwrap_or_default();
                let find = |k: &str| {
                    params
                        .iter()
                        .find(|(key, _)| key == k)
                        .map(|(_, v)| v.as_str())
                };
                let limit = find("limit").and_then(|v| v.parse().ok()).unwrap_or(100);
                if find("format") == Some("otlp") {
                    let otlp = self
                        .traces
                        .to_otlp_json(find("traceId"), find("service"), limit);
                    return json_response(StatusCode::OK, &otlp);
                }
                let spans = self.traces.query(find("traceId"), find("service"), limit);
                json_response(
                    StatusCode::OK,
                    &serde_json::json!({
                        "buffered": self.traces.len(),
                        "spans": spans,
                    }),
                )
            }
            Method::DELETE => {
                if let Err(resp) = self.security.authorize(req) {
                    return *resp;
                }
                self.traces.clear();
                json_response(StatusCode::OK, &serde_json::json!({ "cleared": true }))
            }
            _ => method_not_allowed("GET, DELETE", "traces supports GET and DELETE"),
        }
    }

    async fn handle_repro(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        let path = req.uri().path().to_owned();
        let method = req.method().clone();
        if path == "/_rustack/repro/export" && method == Method::GET {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            let rules: Vec<FaultRuleSpec> = self
                .faults
                .list_rules()
                .into_iter()
                .map(|v| v.spec)
                .collect();
            let trace = self.recorder.query(&RecorderFilter {
                limit: 500,
                service: None,
                operation: None,
                min_status: None,
            });
            return json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "format": "rustack-repro-v1",
                    "seed": rustack_core::rng::global().seed(),
                    "clock": rustack_core::clock::global().snapshot(),
                    "physics": self.physics.config(),
                    "iamMode": self.iam.mode(),
                    "faultRules": rules,
                    "recordedTrace": trace,
                }),
            );
        }
        if path == "/_rustack/repro/load" && method == Method::POST {
            if let Err(resp) = self.security.authorize(&req) {
                return *resp;
            }
            let bundle: ReproBundle = match read_json(req).await {
                Ok(v) => v,
                Err(resp) => return *resp,
            };
            if let Some(seed) = bundle.seed {
                rustack_core::rng::global().reseed(seed);
                self.faults.set_seed(seed);
            }
            if let Some(cfg) = bundle.physics {
                self.physics.set_config(cfg);
            }
            if let Some(mode) = bundle.iam_mode {
                self.iam.set_mode(mode);
            }
            let mut installed_faults = 0usize;
            if self.faults.is_enabled() && !bundle.fault_rules.is_empty() {
                self.faults.clear();
                for rule in bundle.fault_rules {
                    if self.faults.add_rule(rule).is_ok() {
                        installed_faults += 1;
                    }
                }
            }
            return json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "loaded": true,
                    "seed": rustack_core::rng::global().seed(),
                    "installedFaults": installed_faults,
                }),
            );
        }
        method_not_allowed("GET, POST", "repro supports GET export and POST load")
    }

    fn handle_well_architected(&self, method: &Method) -> Response<GatewayBody> {
        if *method != Method::GET {
            return method_not_allowed("GET", "well-architected report requires GET");
        }
        let now_ms = rustack_core::clock::global().now_millis();
        let (ddb_bytes, s3_bytes) = self.workers.storage_footprint_bytes();
        let finops = self.finops.report(now_ms, ddb_bytes, s3_bytes);
        let finops_diff = self
            .finops
            .diff_against_baseline(now_ms, ddb_bytes, s3_bytes);
        let metrics = self.metrics.snapshot();
        let iam = self.iam.audit_report();
        let guard = self
            .health_guard
            .snapshot(self.metrics.internal_overload_total());
        let hot_partitions = self.physics.top_hot_partitions(10);
        let stale_reads = self.physics.stale_reads_total();
        let memory = GlobalMemoryGovernor::global().snapshot();

        let mut findings = Vec::new();
        if guard.benchmark_distorted {
            findings.push("Benchmark validity warning: emulator resource pressure detected.");
        }
        if hot_partitions.iter().any(|p| p.throttled > 0) {
            findings.push(
                "Hot partition / prefix throttling detected; consider write sharding or key \
                 salting.",
            );
        }
        if stale_reads > 0 {
            findings.push(
                "Eventually-consistent stale reads occurred; verify ConsistentRead on \
                 read-after-write flows.",
            );
        }
        if iam.denied > 0 {
            findings.push(
                "IAM policy violations detected; inspect recentViolations and \
                 leastPrivilegePolicy.",
            );
        }
        if finops.top_hotspots.iter().any(|h| h.hint.is_some()) {
            findings.push("High-cost AWS usage patterns detected in FinOps topHotspots.");
        }

        json_response(
            StatusCode::OK,
            &serde_json::json!({
                "generatedAtMs": now_ms,
                "benchmarkValidity": guard,
                "memoryGovernor": memory,
                "findings": findings,
                "hotPartitions": hot_partitions,
                "staleReadsTotal": stale_reads,
                "finops": finops,
                "finopsDiff": finops_diff,
                "iamSummary": {
                    "mode": iam.mode,
                    "evaluated": iam.total_evaluated,
                    "allowed": iam.allowed,
                    "denied": iam.denied,
                    "leastPrivilegeStatements": iam.least_privilege_policy.statement.len(),
                },
                "trafficSummary": {
                    "totalRequests": metrics.total_requests,
                    "internalOverloadTotal": metrics.internal_overload_total,
                    "s3BytesInTotal": metrics.s3_bytes_in_total,
                    "s3BytesOutTotal": metrics.s3_bytes_out_total,
                },
            }),
        )
    }

    fn handle_admin_stats(&self, method: &Method) -> Response<GatewayBody> {
        if !matches!(*method, Method::GET | Method::HEAD) {
            return method_not_allowed("GET, HEAD", "admin stats requires GET or HEAD");
        }
        let mut response = json_response(StatusCode::OK, &self.workers.admin_stats());
        if *method == Method::HEAD {
            *response.body_mut() = gateway_body_from_string("");
        }
        response
    }

    fn handle_admin_reset(&self, method: &Method) -> Response<GatewayBody> {
        if *method != Method::POST {
            return method_not_allowed("POST", "admin reset requires POST");
        }
        self.metrics.reset();
        self.faults.reset_scorecard();
        self.physics.reset();
        self.health_guard.reset();
        self.namespaces.reset();
        self.traces.clear();
        self.finops
            .reset(rustack_core::clock::global().now_millis());
        let _ = self.recorder.clear();
        json_response(StatusCode::OK, &self.workers.admin_reset())
    }

    async fn handle_recorder(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        let method = req.method().clone();
        match method {
            Method::GET => {
                let params: Vec<(String, String)> = req
                    .uri()
                    .query()
                    .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
                    .unwrap_or_default();
                let find = |k: &str| {
                    params
                        .iter()
                        .find(|(key, _)| key == k)
                        .map(|(_, v)| v.as_str())
                };
                let filter = RecorderFilter {
                    limit: find("limit").and_then(|v| v.parse().ok()).unwrap_or(100),
                    service: find("service"),
                    operation: find("operation"),
                    min_status: find("min_status").and_then(|v| v.parse().ok()),
                };
                json_response(
                    StatusCode::OK,
                    &serde_json::json!({
                        "enabled": self.recorder.is_enabled(),
                        "capacity": self.recorder.capacity(),
                        "buffered": self.recorder.len(),
                        "entries": self.recorder.query(&filter),
                    }),
                )
            }
            Method::POST => {
                if let Err(resp) = self.security.authorize(&req) {
                    return *resp;
                }
                match read_json::<RecorderToggle>(req).await {
                    Ok(body) => {
                        self.recorder.set_enabled(body.enabled);
                        json_response(
                            StatusCode::OK,
                            &serde_json::json!({ "enabled": self.recorder.is_enabled() }),
                        )
                    }
                    Err(resp) => *resp,
                }
            }
            Method::DELETE => {
                if let Err(resp) = self.security.authorize(&req) {
                    return *resp;
                }
                let cleared = self.recorder.clear();
                json_response(StatusCode::OK, &serde_json::json!({ "cleared": cleared }))
            }
            _ => method_not_allowed("GET, POST, DELETE", "recorder supports GET, POST, DELETE"),
        }
    }

    async fn handle_clock(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        let path = req.uri().path().to_owned();
        let method = req.method().clone();
        let clock = rustack_core::clock::global();

        if path == "/_rustack/clock" && method == Method::GET {
            return json_response(StatusCode::OK, &clock.snapshot());
        }
        if method != Method::POST {
            return method_not_allowed("GET, POST", "clock mutation endpoints require POST");
        }
        if let Err(resp) = self.security.authorize(&req) {
            return *resp;
        }
        match path.as_str() {
            "/_rustack/clock/advance" => {
                #[derive(Default, Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct AdvanceReq {
                    #[serde(default)]
                    seconds: i64,
                    #[serde(default)]
                    millis: i64,
                    #[serde(default)]
                    reap_ttl: bool,
                }
                let body: AdvanceReq = match read_json_optional(req).await {
                    Ok(v) => v,
                    Err(resp) => return *resp,
                };
                let delta_ms = body
                    .seconds
                    .saturating_mul(1_000)
                    .saturating_add(body.millis);
                clock.advance_millis(delta_ms);
                let reaped = if body.reap_ttl {
                    self.workers.reap_ttl_now()
                } else {
                    0
                };
                let scheduled_fired = self.workers.fire_due_events_now(clock.now_millis()).await;
                json_response(
                    StatusCode::OK,
                    &serde_json::json!({
                        "clock": clock.snapshot(),
                        "reapedTtlItems": reaped,
                        "scheduledRulesFired": scheduled_fired,
                    }),
                )
            }
            "/_rustack/clock/freeze" => {
                #[derive(Default, Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct FreezeReq {
                    epoch_ms: Option<i64>,
                }
                let body: FreezeReq = match read_json_optional(req).await {
                    Ok(v) => v,
                    Err(resp) => return *resp,
                };
                clock.freeze_at(body.epoch_ms);
                json_response(StatusCode::OK, &clock.snapshot())
            }
            "/_rustack/clock/resume" => {
                clock.resume();
                json_response(StatusCode::OK, &clock.snapshot())
            }
            "/_rustack/clock/reset" => {
                clock.reset();
                json_response(StatusCode::OK, &clock.snapshot())
            }
            _ => json_response(
                StatusCode::NOT_FOUND,
                &serde_json::json!({"error": "unknown clock action"}),
            ),
        }
    }

    async fn handle_physics(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        let path = req.uri().path().to_owned();
        let method = req.method().clone();
        if path == "/_rustack/physics" && method == Method::GET {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            return json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "active": self.physics.is_active(),
                    "throttledTotal": self.physics.throttled_total(),
                    "staleReadsTotal": self.physics.stale_reads_total(),
                    "topHotPartitions": self.physics.top_hot_partitions(16),
                    "config": self.physics.config(),
                }),
            );
        }
        if path == "/_rustack/physics/hot-partitions"
            && matches!(method, Method::GET | Method::HEAD)
        {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            let limit = req
                .uri()
                .query()
                .and_then(|q| {
                    q.split('&')
                        .find_map(|p| p.strip_prefix("limit="))
                        .and_then(|v| v.parse::<usize>().ok())
                })
                .map_or(25, |n| n.clamp(1, 256));
            return json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "active": self.physics.is_active(),
                    "throttledTotal": self.physics.throttled_total(),
                    "staleReadsTotal": self.physics.stale_reads_total(),
                    "hotPartitions": self.physics.top_hot_partitions(limit),
                }),
            );
        }
        if path == "/_rustack/physics/reset" && method == Method::POST {
            if let Err(resp) = self.security.authorize(&req) {
                return *resp;
            }
            self.physics.reset();
            return json_response(StatusCode::OK, &serde_json::json!({ "status": "ok" }));
        }
        if path == "/_rustack/physics" && matches!(method, Method::PUT | Method::POST) {
            if let Err(resp) = self.security.authorize(&req) {
                return *resp;
            }
            let update: PhysicsUpdate = match read_json(req).await {
                Ok(v) => v,
                Err(resp) => return *resp,
            };
            let cfg = match update {
                PhysicsUpdate::Full(c) => c,
                PhysicsUpdate::Preset { profile } => PhysicsConfig::for_profile(profile),
            };
            self.physics.set_config(cfg);
            return json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "active": self.physics.is_active(),
                    "config": self.physics.config(),
                }),
            );
        }
        method_not_allowed("GET, PUT, POST", "physics supports GET, PUT, POST")
    }

    async fn handle_finops(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        let path = req.uri().path().to_owned();
        let method = req.method().clone();
        if path == "/_rustack/finops/report" && method == Method::GET {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            let (ddb_bytes, s3_bytes) = self.workers.storage_footprint_bytes();
            let report = self.finops.report(
                rustack_core::clock::global().now_millis(),
                ddb_bytes,
                s3_bytes,
            );
            return json_response(StatusCode::OK, &report);
        }
        if path == "/_rustack/finops/what-if" && method == Method::GET {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            let (ddb_bytes, s3_bytes) = self.workers.storage_footprint_bytes();
            let report = self.finops.what_if_report(
                rustack_core::clock::global().now_millis(),
                ddb_bytes,
                s3_bytes,
            );
            return json_response(StatusCode::OK, &report);
        }
        if path == "/_rustack/finops/diff" && method == Method::GET {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            let (ddb_bytes, s3_bytes) = self.workers.storage_footprint_bytes();
            return match self.finops.diff_against_baseline(
                rustack_core::clock::global().now_millis(),
                ddb_bytes,
                s3_bytes,
            ) {
                Some(diff) => json_response(StatusCode::OK, &diff),
                None => json_response(
                    StatusCode::NOT_FOUND,
                    &serde_json::json!({ "error": "no FinOps baseline saved; POST /_rustack/finops/baseline first" }),
                ),
            };
        }
        if path == "/_rustack/finops/baseline" && method == Method::POST {
            if let Err(resp) = self.security.authorize(&req) {
                return *resp;
            }
            let body: BaselineReq = read_json(req).await.unwrap_or_default();
            let label = body.label.unwrap_or_else(|| "baseline".to_owned());
            let (ddb_bytes, s3_bytes) = self.workers.storage_footprint_bytes();
            let saved = self.finops.save_baseline(
                label,
                rustack_core::clock::global().now_millis(),
                ddb_bytes,
                s3_bytes,
            );
            return json_response(StatusCode::CREATED, &saved);
        }
        if path == "/_rustack/finops/reset" && method == Method::POST {
            if let Err(resp) = self.security.authorize(&req) {
                return *resp;
            }
            self.finops
                .reset(rustack_core::clock::global().now_millis());
            return json_response(StatusCode::OK, &serde_json::json!({ "status": "ok" }));
        }
        method_not_allowed("GET, POST", "invalid finops method")
    }

    async fn handle_browse(&self, req: &http::Request<Incoming>) -> Response<GatewayBody> {
        if *req.method() != Method::GET {
            return method_not_allowed("GET", "data browser endpoints require GET");
        }
        if let Err(resp) = self.security.authorize_read(req) {
            return *resp;
        }
        let path = req.uri().path();
        let params: Vec<(String, String)> = req
            .uri()
            .query()
            .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
            .unwrap_or_default();
        let find = |k: &str| {
            params
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        let limit = find("limit").and_then(|v| v.parse().ok()).unwrap_or(50);

        if path == "/_rustack/browse/dynamodb" {
            return json_response(StatusCode::OK, &self.workers.browse_dynamodb_tables());
        }
        if let Some(table) = path.strip_prefix("/_rustack/browse/dynamodb/")
            && !table.is_empty()
        {
            return match self.workers.browse_dynamodb_table(table, limit) {
                Ok(Some(data)) => json_response(StatusCode::OK, &data),
                Ok(None) => json_response(
                    StatusCode::NOT_FOUND,
                    &serde_json::json!({ "error": format!("table '{table}' not found") }),
                ),
                Err(error) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &serde_json::json!({ "error": error }),
                ),
            };
        }
        if path == "/_rustack/browse/s3" {
            return json_response(StatusCode::OK, &self.workers.browse_s3_buckets());
        }
        if let Some(bucket) = path.strip_prefix("/_rustack/browse/s3/")
            && !bucket.is_empty()
        {
            let prefix = find("prefix").unwrap_or("");
            return match self.workers.browse_s3_bucket(bucket, prefix, limit) {
                Some(data) => json_response(StatusCode::OK, &data),
                None => json_response(
                    StatusCode::NOT_FOUND,
                    &serde_json::json!({ "error": format!("bucket '{bucket}' not found") }),
                ),
            };
        }
        if path == "/_rustack/browse/sqs" {
            let data = self.workers.browse_sqs_queues().await;
            return json_response(StatusCode::OK, &data);
        }
        json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({ "error": "unknown browse resource; use dynamodb, s3, or sqs" }),
        )
    }

    async fn handle_iam(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        let path = req.uri().path().to_owned();
        let method = req.method().clone();
        if path == "/_rustack/iam/audit" && method == Method::GET {
            return json_response(StatusCode::OK, &self.iam.audit_report());
        }
        if let Err(resp) = self.security.authorize(&req) {
            return *resp;
        }
        if path == "/_rustack/iam/mode" && matches!(method, Method::PUT | Method::POST) {
            #[derive(Deserialize)]
            struct ModeReq {
                mode: IamMode,
            }
            let body: ModeReq = match read_json(req).await {
                Ok(v) => v,
                Err(resp) => return *resp,
            };
            self.iam.set_mode(body.mode);
            return json_response(
                StatusCode::OK,
                &serde_json::json!({ "mode": self.iam.mode() }),
            );
        }
        if path == "/_rustack/iam/policies" && method == Method::POST {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct PolicyReq {
                name: String,
                document: PolicyDocument,
            }
            let body: PolicyReq = match read_json(req).await {
                Ok(v) => v,
                Err(resp) => return *resp,
            };
            self.iam.put_policy(body.name.clone(), body.document);
            return json_response(
                StatusCode::CREATED,
                &serde_json::json!({ "installed": body.name }),
            );
        }
        if let Some(name) = path.strip_prefix("/_rustack/iam/policies/")
            && method == Method::DELETE
        {
            return if self.iam.remove_policy(name) {
                json_response(StatusCode::OK, &serde_json::json!({ "deleted": name }))
            } else {
                json_response(
                    StatusCode::NOT_FOUND,
                    &serde_json::json!({ "error": "policy not found" }),
                )
            };
        }
        json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({ "error": "unknown iam control endpoint" }),
        )
    }

    async fn handle_faults(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        if !self.faults.is_enabled() {
            return json_response(
                StatusCode::NOT_FOUND,
                &serde_json::json!({
                    "error": "fault injection is disabled; start rustack with --enable-faults or RUSTACK_ENABLE_FAULTS=true"
                }),
            );
        }
        let path = req.uri().path().to_owned();
        let method = req.method().clone();
        if path == "/_rustack/faults" && method == Method::GET {
            return json_response(
                StatusCode::OK,
                &serde_json::json!({ "rules": self.faults.list_rules() }),
            );
        }
        if let Err(resp) = self.security.authorize(&req) {
            return *resp;
        }
        if path == "/_rustack/faults/scenarios" && method == Method::POST {
            #[derive(Deserialize)]
            struct ScenarioReq {
                seed: Option<u64>,
                rules: Vec<FaultRuleSpec>,
            }
            let body: ScenarioReq = match read_json(req).await {
                Ok(v) => v,
                Err(resp) => return *resp,
            };
            if let Some(seed) = body.seed {
                self.faults.set_seed(seed);
            }
            return match self.faults.add_scenario(body.rules) {
                Ok(views) => {
                    json_response(StatusCode::CREATED, &serde_json::json!({ "rules": views }))
                }
                Err(msg) => json_response(
                    StatusCode::BAD_REQUEST,
                    &serde_json::json!({ "error": msg }),
                ),
            };
        }
        if path == "/_rustack/faults" {
            return match method {
                Method::POST => match read_json::<FaultRuleSpec>(req).await {
                    Ok(spec) => match self.faults.add_rule(spec) {
                        Ok(view) => json_response(StatusCode::CREATED, &view),
                        Err(msg) => json_response(
                            StatusCode::BAD_REQUEST,
                            &serde_json::json!({ "error": msg }),
                        ),
                    },
                    Err(resp) => *resp,
                },
                Method::DELETE => json_response(
                    StatusCode::OK,
                    &serde_json::json!({ "cleared": self.faults.clear() }),
                ),
                _ => method_not_allowed("GET, POST, DELETE", "faults supports GET, POST, DELETE"),
            };
        }
        if let Some(id) = path.strip_prefix("/_rustack/faults/")
            && !id.is_empty()
            && !id.contains('/')
        {
            if method != Method::DELETE {
                return method_not_allowed("DELETE", "fault rule item supports DELETE only");
            }
            return if self.faults.remove_rule(id) {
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

    async fn handle_hot_snapshots(&self, req: http::Request<Incoming>) -> Response<GatewayBody> {
        let path = req.uri().path().to_owned();
        let method = req.method().clone();
        if path == "/_rustack/snapshots/hot" && method == Method::GET {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            let list = self.workers.list_hot_snapshots().await;
            return json_response(StatusCode::OK, &serde_json::json!({ "snapshots": list }));
        }
        if let Some(rest) = path.strip_prefix("/_rustack/snapshots/hot/")
            && method == Method::GET
            && let Some((from, to)) = rest.split_once("/diff/")
            && is_valid_snapshot_name(from)
            && is_valid_snapshot_name(to)
        {
            if let Err(resp) = self.security.authorize_read(&req) {
                return *resp;
            }
            return match self.workers.diff_hot_snapshots(from, to).await {
                Some(diff) => json_response(StatusCode::OK, &diff),
                None => json_response(
                    StatusCode::NOT_FOUND,
                    &serde_json::json!({ "error": "one or both hot snapshots not found" }),
                ),
            };
        }
        if let Err(resp) = self.security.authorize(&req) {
            return *resp;
        }
        let Some(rest) = path.strip_prefix("/_rustack/snapshots/hot/") else {
            return json_response(
                StatusCode::NOT_FOUND,
                &serde_json::json!({ "error": "unknown hot snapshot path" }),
            );
        };
        if let Some(name) = rest.strip_suffix("/take")
            && method == Method::POST
            && is_valid_snapshot_name(name)
        {
            return match self.workers.take_hot_snapshot(name.to_owned()).await {
                Ok(info) => json_response(StatusCode::CREATED, &info),
                Err(err) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &serde_json::json!({ "error": err.to_string() }),
                ),
            };
        }
        if let Some(name) = rest.strip_suffix("/restore")
            && method == Method::POST
            && is_valid_snapshot_name(name)
        {
            return match self.workers.restore_hot_snapshot(name).await {
                Ok(true) => json_response(StatusCode::OK, &serde_json::json!({ "restored": name })),
                Ok(false) => json_response(
                    StatusCode::NOT_FOUND,
                    &serde_json::json!({ "error": "hot snapshot not found" }),
                ),
                Err(err) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &serde_json::json!({ "error": err.to_string() }),
                ),
            };
        }
        if method == Method::DELETE && is_valid_snapshot_name(rest) {
            return if self.workers.delete_hot_snapshot(rest).await {
                json_response(StatusCode::OK, &serde_json::json!({ "deleted": rest }))
            } else {
                json_response(
                    StatusCode::NOT_FOUND,
                    &serde_json::json!({ "error": "hot snapshot not found" }),
                )
            };
        }
        json_response(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": "invalid hot snapshot operation or name" }),
        )
    }
}

fn is_valid_snapshot_name(name: &str) -> bool {
    rustack_core::SnapshotName::parse(name).is_ok()
}

fn handle_ui(method: &Method) -> Response<GatewayBody> {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return method_not_allowed("GET, HEAD", "UI requires GET or HEAD");
    }
    let body = if *method == Method::HEAD {
        ""
    } else {
        INSPECTOR_HTML
    };
    let mut resp = Response::new(gateway_body_from_string(body));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp
}

async fn read_json<T: for<'de> Deserialize<'de>>(
    req: http::Request<Incoming>,
) -> Result<T, Box<Response<GatewayBody>>> {
    let bytes = collect_body(req.into_body(), BodyBudget::control())
        .await
        .map_err(|err| {
            Box::new(json_response(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({ "error": format!("failed to read body: {err}") }),
            ))
        })?;
    serde_json::from_slice(&bytes).map_err(|err| {
        Box::new(json_response(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": format!("invalid JSON payload: {err}") }),
        ))
    })
}

async fn read_json_optional<T: Default + for<'de> Deserialize<'de>>(
    req: http::Request<Incoming>,
) -> Result<T, Box<Response<GatewayBody>>> {
    let bytes = collect_body(req.into_body(), BodyBudget::control())
        .await
        .map_err(|err| {
            Box::new(json_response(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({ "error": format!("failed to read body: {err}") }),
            ))
        })?;
    if bytes.is_empty() {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes).map_err(|err| {
        Box::new(json_response(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": format!("invalid JSON payload: {err}") }),
        ))
    })
}

fn method_not_allowed(allow: &'static str, msg: &str) -> Response<GatewayBody> {
    let mut reply = json_response(
        StatusCode::METHOD_NOT_ALLOWED,
        &serde_json::json!({ "error": msg }),
    );
    reply
        .headers_mut()
        .insert(ALLOW, http::HeaderValue::from_static(allow));
    reply
}

pub(crate) fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response<GatewayBody> {
    let (status, body) = match serde_json::to_string(value) {
        Ok(body) => (status, body),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "{\"error\":\"serialization failed\"}".to_owned(),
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
