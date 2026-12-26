//! AWS Fault Injection Service (`fis`) REST-JSON implementation bridging
//! standard AWS FIS experiment templates & experiments directly onto
//! Rustack's [`FaultRegistry`].
//!
//! Supported operations:
//! - `POST /experimentTemplates` (`CreateExperimentTemplate`)
//! - `GET /experimentTemplates` (`ListExperimentTemplates`)
//! - `GET /experimentTemplates/{id}` (`GetExperimentTemplate`)
//! - `PATCH /experimentTemplates/{id}` (`UpdateExperimentTemplate`)
//! - `DELETE /experimentTemplates/{id}` (`DeleteExperimentTemplate`)
//! - `POST /experiments` (`StartExperiment`)
//! - `GET /experiments` (`ListExperiments`)
//! - `GET /experiments/{id}` (`GetExperiment`)
//! - `DELETE /experiments/{id}` (`StopExperiment`)

use std::{collections::BTreeMap, convert::Infallible, future::Future, pin::Pin, sync::Arc};

use dashmap::DashMap;
use http::{Method, StatusCode, header::AUTHORIZATION};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use rustack_core::{
    ServiceId,
    clock::global as sim_clock,
    faults::{FaultAction, FaultPhase, FaultRegistry, FaultRuleSpec},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::service::{GatewayBody, ServiceRouter, gateway_body_from_string};

const MAX_FIS_BODY_BYTES: usize = 256 * 1024;

/// A single action within an AWS FIS experiment template.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FisActionSpec {
    pub(crate) action_id: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) parameters: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) targets: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) start_after: Vec<String>,
}

/// Stored AWS FIS experiment template.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExperimentTemplateRecord {
    id: String,
    arn: String,
    description: String,
    role_arn: String,
    actions: BTreeMap<String, FisActionSpec>,
    targets: BTreeMap<String, Value>,
    stop_conditions: Vec<Value>,
    tags: BTreeMap<String, String>,
    creation_time: i64,
    last_update_time: i64,
}

/// Stored AWS FIS experiment run, tracking all installed [`FaultRegistry`] rules.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExperimentRecord {
    id: String,
    arn: String,
    experiment_template_id: String,
    role_arn: String,
    state: ExperimentState,
    actions: BTreeMap<String, FisActionSpec>,
    targets: BTreeMap<String, Value>,
    stop_conditions: Vec<Value>,
    tags: BTreeMap<String, String>,
    start_time: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_time: Option<i64>,
    #[serde(skip_serializing)]
    installed_rule_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExperimentState {
    status: String,
    reason: String,
}

/// Stateful pure-Rust AWS Fault Injection Service provider.
/// In-memory hot snapshot of AWS FIS templates and experiments.
#[derive(Debug, Clone)]
pub(crate) struct FisSnapshot {
    templates: Vec<(String, ExperimentTemplateRecord)>,
    experiments: Vec<(String, ExperimentRecord)>,
}

#[derive(Debug)]
pub(crate) struct RustackFis {
    region: String,
    account_id: String,
    faults: Arc<FaultRegistry>,
    templates: DashMap<String, ExperimentTemplateRecord>,
    experiments: DashMap<String, ExperimentRecord>,
}

impl RustackFis {
    /// Create a new AWS FIS provider bound to the shared [`FaultRegistry`].
    pub(crate) fn new(region: String, account_id: String, faults: Arc<FaultRegistry>) -> Self {
        Self {
            region,
            account_id,
            faults,
            templates: DashMap::new(),
            experiments: DashMap::new(),
        }
    }

    /// Clear all templates, experiments, and any fault rules installed by active experiments.
    pub(crate) fn reset(&self) {
        for exp in &self.experiments {
            for rule_id in &exp.installed_rule_ids {
                let _ = self.faults.remove_rule(rule_id);
            }
        }
        self.experiments.clear();
        self.templates.clear();
    }

    pub(crate) fn export_snapshot(&self) -> FisSnapshot {
        FisSnapshot {
            templates: self
                .templates
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            experiments: self
                .experiments
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
        }
    }

    pub(crate) fn import_snapshot(&self, snapshot: FisSnapshot) {
        self.reset();
        for (k, v) in snapshot.templates {
            self.templates.insert(k, v);
        }
        for (k, v) in snapshot.experiments {
            self.experiments.insert(k, v);
        }
    }

    fn handle_request(&self, method: &Method, path: &str, body: &Value) -> (StatusCode, Value) {
        let trimmed = path.trim_matches('/');
        let mut segments = trimmed.split('/');
        let Some(root) = segments.next() else {
            return error_json(StatusCode::NOT_FOUND, "Not found");
        };
        let resource_id = segments.next().filter(|s| !s.is_empty());
        if segments.next().is_some() {
            return error_json(StatusCode::NOT_FOUND, "Unknown FIS path");
        }

        match (root, resource_id, method) {
            ("experimentTemplates", None, &Method::POST) => self.create_template(body),
            ("experimentTemplates", None, &Method::GET) => self.list_templates(),
            ("experimentTemplates", Some(id), &Method::GET) => self.get_template(id),
            ("experimentTemplates", Some(id), &Method::PATCH) => self.update_template(id, body),
            ("experimentTemplates", Some(id), &Method::DELETE) => self.delete_template(id),
            ("experiments", None, &Method::POST) => self.start_experiment(body),
            ("experiments", None, &Method::GET) => self.list_experiments(),
            ("experiments", Some(id), &Method::GET) => self.get_experiment(id),
            ("experiments", Some(id), &Method::DELETE) => self.stop_experiment(id),
            _ => error_json(StatusCode::METHOD_NOT_ALLOWED, "Unsupported FIS method"),
        }
    }

    fn create_template(&self, body: &Value) -> (StatusCode, Value) {
        let description = body
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let role_arn = body
            .get("roleArn")
            .and_then(Value::as_str)
            .unwrap_or("arn:aws:iam::000000000000:role/fis-role")
            .to_owned();
        let actions: BTreeMap<String, FisActionSpec> = body
            .get("actions")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        if actions.is_empty() {
            return error_json(
                StatusCode::BAD_REQUEST,
                "experiment template must define at least one action",
            );
        }
        let targets: BTreeMap<String, Value> = body
            .get("targets")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let stop_conditions: Vec<Value> = body
            .get("stopConditions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| vec![json!({ "source": "none" })]);
        let tags: BTreeMap<String, String> = body
            .get("tags")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        let id = format!("EXT{}", &Uuid::new_v4().simple().to_string()[..12]);
        let arn = format!(
            "arn:aws:fis:{}:{}:experiment-template/{id}",
            self.region, self.account_id
        );
        let now = sim_clock().now_secs();
        let record = ExperimentTemplateRecord {
            id: id.clone(),
            arn,
            description,
            role_arn,
            actions,
            targets,
            stop_conditions,
            tags,
            creation_time: now,
            last_update_time: now,
        };
        let resp = json!({ "experimentTemplate": record });
        self.templates.insert(id, record);
        (StatusCode::CREATED, resp)
    }

    fn list_templates(&self) -> (StatusCode, Value) {
        let summaries: Vec<Value> = self
            .templates
            .iter()
            .map(|entry| {
                let t = entry.value();
                json!({
                    "id": t.id,
                    "arn": t.arn,
                    "description": t.description,
                    "creationTime": t.creation_time,
                    "lastUpdateTime": t.last_update_time,
                    "tags": t.tags,
                })
            })
            .collect();
        (StatusCode::OK, json!({ "experimentTemplates": summaries }))
    }

    fn get_template(&self, id: &str) -> (StatusCode, Value) {
        self.templates.get(id).map_or_else(
            || {
                error_json(
                    StatusCode::NOT_FOUND,
                    &format!("Experiment template '{id}' not found"),
                )
            },
            |entry| {
                (
                    StatusCode::OK,
                    json!({ "experimentTemplate": entry.value() }),
                )
            },
        )
    }

    fn update_template(&self, id: &str, body: &Value) -> (StatusCode, Value) {
        let Some(mut entry) = self.templates.get_mut(id) else {
            return error_json(
                StatusCode::NOT_FOUND,
                &format!("Experiment template '{id}' not found"),
            );
        };
        if let Some(desc) = body.get("description").and_then(Value::as_str) {
            desc.clone_into(&mut entry.description);
        }
        if let Some(role) = body.get("roleArn").and_then(Value::as_str) {
            role.clone_into(&mut entry.role_arn);
        }
        if let Some(actions_val) = body.get("actions")
            && let Ok(parsed) = serde_json::from_value(actions_val.clone())
        {
            entry.actions = parsed;
        }
        if let Some(targets_val) = body.get("targets")
            && let Ok(parsed) = serde_json::from_value(targets_val.clone())
        {
            entry.targets = parsed;
        }
        entry.last_update_time = sim_clock().now_secs();
        (
            StatusCode::OK,
            json!({ "experimentTemplate": entry.value() }),
        )
    }

    fn delete_template(&self, id: &str) -> (StatusCode, Value) {
        self.templates.remove(id).map_or_else(
            || {
                error_json(
                    StatusCode::NOT_FOUND,
                    &format!("Experiment template '{id}' not found"),
                )
            },
            |(_, record)| (StatusCode::OK, json!({ "experimentTemplate": record })),
        )
    }

    fn start_experiment(&self, body: &Value) -> (StatusCode, Value) {
        let Some(template_id) = body.get("experimentTemplateId").and_then(Value::as_str) else {
            return error_json(StatusCode::BAD_REQUEST, "experimentTemplateId is required");
        };
        let Some(template) = self.templates.get(template_id).map(|e| e.value().clone()) else {
            return error_json(
                StatusCode::NOT_FOUND,
                &format!("Experiment template '{template_id}' not found"),
            );
        };

        let mut tags = template.tags.clone();
        if let Some(extra_tags) = body
            .get("tags")
            .and_then(|v| serde_json::from_value::<BTreeMap<String, String>>(v.clone()).ok())
        {
            tags.extend(extra_tags);
        }

        let mut installed_rule_ids = Vec::new();
        for action in template.actions.values() {
            match translate_fis_action(action, &template.targets) {
                Ok(spec) => match self.faults.add_rule(spec) {
                    Ok(view) => installed_rule_ids.push(view.id),
                    Err(err) => {
                        for id in &installed_rule_ids {
                            let _ = self.faults.remove_rule(id);
                        }
                        return error_json(StatusCode::BAD_REQUEST, &err);
                    }
                },
                Err(err) => {
                    for id in &installed_rule_ids {
                        let _ = self.faults.remove_rule(id);
                    }
                    return error_json(StatusCode::BAD_REQUEST, &err);
                }
            }
        }

        let id = format!("EXP{}", &Uuid::new_v4().simple().to_string()[..12]);
        let arn = format!(
            "arn:aws:fis:{}:{}:experiment/{id}",
            self.region, self.account_id
        );
        let reason = if self.faults.is_enabled() {
            format!(
                "Experiment running ({} fault rule(s) active)",
                installed_rule_ids.len()
            )
        } else {
            "Experiment started (server running without --enable-faults)".to_owned()
        };
        let record = ExperimentRecord {
            id: id.clone(),
            arn,
            experiment_template_id: template.id,
            role_arn: template.role_arn,
            state: ExperimentState {
                status: "running".to_owned(),
                reason,
            },
            actions: template.actions,
            targets: template.targets,
            stop_conditions: template.stop_conditions,
            tags,
            start_time: sim_clock().now_secs(),
            end_time: None,
            installed_rule_ids,
        };
        let resp = json!({ "experiment": record });
        self.experiments.insert(id, record);
        (StatusCode::CREATED, resp)
    }

    fn list_experiments(&self) -> (StatusCode, Value) {
        let summaries: Vec<Value> = self
            .experiments
            .iter()
            .map(|entry| {
                let e = entry.value();
                json!({
                    "id": e.id,
                    "arn": e.arn,
                    "experimentTemplateId": e.experiment_template_id,
                    "state": e.state,
                    "creationTime": e.start_time,
                    "tags": e.tags,
                })
            })
            .collect();
        (StatusCode::OK, json!({ "experiments": summaries }))
    }

    fn get_experiment(&self, id: &str) -> (StatusCode, Value) {
        self.experiments.get(id).map_or_else(
            || {
                error_json(
                    StatusCode::NOT_FOUND,
                    &format!("Experiment '{id}' not found"),
                )
            },
            |entry| (StatusCode::OK, json!({ "experiment": entry.value() })),
        )
    }

    fn stop_experiment(&self, id: &str) -> (StatusCode, Value) {
        let Some(mut entry) = self.experiments.get_mut(id) else {
            return error_json(
                StatusCode::NOT_FOUND,
                &format!("Experiment '{id}' not found"),
            );
        };
        let removed = entry
            .installed_rule_ids
            .drain(..)
            .filter(|rule_id| self.faults.remove_rule(rule_id))
            .count();
        entry.state = ExperimentState {
            status: "stopped".to_owned(),
            reason: format!("Experiment stopped ({removed} fault rule(s) removed)"),
        };
        entry.end_time = Some(sim_clock().now_secs());
        (StatusCode::OK, json!({ "experiment": entry.value() }))
    }
}

fn translate_fis_action(
    spec: &FisActionSpec,
    targets: &BTreeMap<String, Value>,
) -> Result<FaultRuleSpec, String> {
    let params = &spec.parameters;
    let id = spec.action_id.as_str();

    let service = params
        .get("service")
        .cloned()
        .unwrap_or_else(|| infer_service_from_action_id(id).to_owned());
    let operation = params
        .get("operations")
        .or_else(|| params.get("operation"))
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let resource = params
        .get("resource")
        .cloned()
        .or_else(|| infer_resource_from_targets(&spec.targets, targets));
    let probability = params
        .get("percentage")
        .and_then(|p| p.parse::<f64>().ok())
        .map(|pct| (pct / 100.0).clamp(0.0, 1.0));
    let duration_ms = params
        .get("duration")
        .and_then(|d| parse_iso_duration_ms(d));
    let phase = match params.get("phase").map(String::as_str) {
        Some("postExecution") => FaultPhase::PostExecution,
        _ if id.contains("post-execution") => FaultPhase::PostExecution,
        _ => FaultPhase::PreExecution,
    };

    let action = build_fis_fault_action(id, params)?;

    Ok(FaultRuleSpec {
        service,
        operation,
        resource,
        key_prefix: None,
        region: params.get("region").cloned(),
        az: params.get("az").cloned(),
        after: 0,
        count: params.get("count").and_then(|c| c.parse().ok()),
        probability,
        start_after_ms: None,
        duration_ms,
        phase,
        waveform: None,
        action,
    })
}

fn build_fis_fault_action(
    id: &str,
    params: &BTreeMap<String, String>,
) -> Result<FaultAction, String> {
    let action = match id {
        a if a.contains("throttle") => FaultAction::Error {
            code: params
                .get("errorCode")
                .cloned()
                .unwrap_or_else(|| "ThrottlingException".to_owned()),
            message: Some("Rate exceeded (injected by AWS FIS)".to_owned()),
            status_code: Some(
                params
                    .get("httpStatusCode")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(429),
            ),
            cancellation_reason: None,
        },
        a if a.contains("unavailable") => FaultAction::Error {
            code: params
                .get("errorCode")
                .cloned()
                .unwrap_or_else(|| "ServiceUnavailable".to_owned()),
            message: Some("Service unavailable (injected by AWS FIS)".to_owned()),
            status_code: Some(503),
            cancellation_reason: None,
        },
        a if a.contains("delay") || a.contains("latency") => {
            let delay_ms = params
                .get("invocationDelayMilliseconds")
                .or_else(|| params.get("delayMilliseconds"))
                .or_else(|| params.get("latencyMs"))
                .and_then(|v| v.parse().ok())
                .unwrap_or(200);
            FaultAction::Delay { delay_ms }
        }
        a if a.contains("disrupt-connectivity") || a.contains("network") => FaultAction::TcpReset,
        a if a.contains("stale-read") => {
            let lag_ms = params
                .get("lagMs")
                .and_then(|v| v.parse().ok())
                .unwrap_or(5_000);
            FaultAction::StaleRead { lag_ms }
        }
        a if a.contains("clock-skew") => {
            let drift_seconds = params
                .get("driftSeconds")
                .and_then(|v| v.parse().ok())
                .unwrap_or(600);
            FaultAction::ClockSkew { drift_seconds }
        }
        a if a.contains("reorder") => FaultAction::SqsReorder,
        a if a.contains("error") || a.starts_with("aws:fis:") => FaultAction::Error {
            code: params
                .get("errorCode")
                .cloned()
                .unwrap_or_else(|| "InternalServerError".to_owned()),
            message: Some(
                params
                    .get("errorMessage")
                    .cloned()
                    .unwrap_or_else(|| "Fault injected by AWS FIS".to_owned()),
            ),
            status_code: Some(
                params
                    .get("httpStatusCode")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(500),
            ),
            cancellation_reason: None,
        },
        other => {
            return Err(format!("Unsupported AWS FIS actionId: '{other}'"));
        }
    };
    Ok(action)
}

fn infer_service_from_action_id(action_id: &str) -> &'static str {
    if action_id.contains("dynamodb") {
        "dynamodb"
    } else if action_id.contains("s3") {
        "s3"
    } else if action_id.contains("sqs") {
        "sqs"
    } else if action_id.contains("lambda") {
        "lambda"
    } else if action_id.contains("sns") {
        "sns"
    } else {
        "*"
    }
}

fn infer_resource_from_targets(
    action_targets: &BTreeMap<String, String>,
    template_targets: &BTreeMap<String, Value>,
) -> Option<String> {
    for target_name in action_targets.values() {
        if let Some(target_def) = template_targets.get(target_name)
            && let Some(first_arn) = target_def
                .get("resourceArns")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
        {
            // Extract table/bucket/queue short name from ARN tail.
            if let Some((_, tail)) = first_arn.rsplit_once('/') {
                return Some(tail.to_owned());
            }
            if let Some((_, tail)) = first_arn.rsplit_once(':') {
                return Some(tail.to_owned());
            }
        }
    }
    None
}

fn parse_iso_duration_ms(raw: &str) -> Option<u64> {
    let rest = raw.trim().strip_prefix("PT")?;
    if let Some(secs) = rest.strip_suffix('S') {
        return secs.parse::<u64>().ok().map(|s| s.saturating_mul(1_000));
    }
    if let Some(mins) = rest.strip_suffix('M') {
        return mins.parse::<u64>().ok().map(|m| m.saturating_mul(60_000));
    }
    if let Some(hrs) = rest.strip_suffix('H') {
        return hrs.parse::<u64>().ok().map(|h| h.saturating_mul(3_600_000));
    }
    None
}

fn error_json(status: StatusCode, message: &str) -> (StatusCode, Value) {
    (status, json!({ "message": message }))
}

fn is_sigv4_s3(req: &http::Request<Incoming>) -> bool {
    req.headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|auth| auth.contains("/s3/aws4_request"))
}

/// Gateway router for AWS Fault Injection Service (`fis`).
pub(crate) struct FisServiceRouter {
    provider: Arc<RustackFis>,
}

impl FisServiceRouter {
    pub(crate) fn new(provider: Arc<RustackFis>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for FisServiceRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::Fis
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        if is_sigv4_s3(req) {
            return false;
        }
        let path = req.uri().path();
        path == "/experimentTemplates"
            || path.starts_with("/experimentTemplates/")
            || path == "/experiments"
            || path.starts_with("/experiments/")
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let method = req.method().clone();
            let path = req.uri().path().to_owned();
            let body_bytes = match Limited::new(req.into_body(), MAX_FIS_BODY_BYTES)
                .collect()
                .await
            {
                Ok(collected) => collected.to_bytes(),
                Err(err) => {
                    return Ok(build_json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "message": err.to_string() }),
                    ));
                }
            };
            let body_json: Value = if body_bytes.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(err) => {
                        return Ok(build_json_response(
                            StatusCode::BAD_REQUEST,
                            &json!({ "message": format!("Invalid JSON body: {err}") }),
                        ));
                    }
                }
            };
            let (status, payload) = provider.handle_request(&method, &path, &body_json);
            Ok(build_json_response(status, &payload))
        })
    }
}

fn build_json_response(status: StatusCode, payload: &Value) -> http::Response<GatewayBody> {
    http::Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(gateway_body_from_string(payload.to_string()))
        .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}")))
}
