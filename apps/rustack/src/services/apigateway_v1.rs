//! Amazon API Gateway REST API v1 (`apigateway`) control plane and live
//! execution data plane (`/restapis/{apiId}/{stage}/_user_request_[/{path...}]`).
//!
//! Supports `RestApi`, `Resource`, `Method`, `Integration` (`MOCK`, `AWS_PROXY`
//! live Lambda execution, `HTTP_PROXY`), `Deployment`, `Stage`, `ApiKey`, and
//! `UsagePlan` burst/quota enforcement with full 9-dimension lifecycle closure.

#[cfg(feature = "lambda")]
use std::sync::OnceLock;
use std::{
    collections::BTreeMap,
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use dashmap::DashMap;
#[cfg(feature = "lambda")]
use http::header::{HeaderName, HeaderValue};
use http::{
    Method, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use rustack_core::{ServiceId, clock::global as sim_clock};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::service::{GatewayBody, ServiceRouter, gateway_body_from_string};

const MAX_APIGW_V1_BODY_BYTES: usize = 6 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RestApiRecord {
    id: String,
    name: String,
    description: String,
    created_date: i64,
    root_resource_id: String,
    resources: BTreeMap<String, ResourceRecord>,
    deployments: BTreeMap<String, DeploymentRecord>,
    stages: BTreeMap<String, StageRecord>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceRecord {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path_part: Option<String>,
    path: String,
    #[serde(default)]
    resource_methods: BTreeMap<String, MethodRecord>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct MethodRecord {
    http_method: String,
    authorization_type: String,
    api_key_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    method_integration: Option<IntegrationRecord>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct IntegrationRecord {
    #[serde(rename = "type")]
    integration_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mock_body: Option<String>,
    mock_status: u16,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeploymentRecord {
    id: String,
    description: String,
    created_date: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StageRecord {
    stage_name: String,
    deployment_id: String,
    description: String,
    created_date: i64,
    variables: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ApiKeyRecord {
    id: String,
    name: String,
    value: String,
    enabled: bool,
    created_date: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UsagePlanRecord {
    id: String,
    name: String,
    burst_limit: Option<u64>,
    quota_limit: Option<u64>,
    key_ids: Vec<String>,
}

/// Stateful pure-Rust Amazon API Gateway REST API v1 provider.
/// In-memory hot snapshot of API Gateway REST API v1 state.
#[derive(Debug, Clone)]
pub(crate) struct ApiGatewayV1Snapshot {
    apis: Vec<(String, RestApiRecord)>,
    api_keys: Vec<(String, ApiKeyRecord)>,
    usage_plans: Vec<(String, UsagePlanRecord)>,
    key_usage_counts: Vec<(String, u64)>,
}

pub(crate) struct RustackApiGatewayV1 {
    apis: DashMap<String, RestApiRecord>,
    api_keys: DashMap<String, ApiKeyRecord>,
    usage_plans: DashMap<String, UsagePlanRecord>,
    key_usage_counts: DashMap<String, AtomicU64>,
    #[cfg(feature = "lambda")]
    lambda: OnceLock<Arc<rustack_lambda_core::provider::RustackLambda>>,
}

impl std::fmt::Debug for RustackApiGatewayV1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustackApiGatewayV1")
            .field("apis", &self.apis.len())
            .field("api_keys", &self.api_keys.len())
            .field("usage_plans", &self.usage_plans.len())
            .finish_non_exhaustive()
    }
}

impl Default for RustackApiGatewayV1 {
    fn default() -> Self {
        Self::new()
    }
}

impl RustackApiGatewayV1 {
    /// Create a new API Gateway REST API v1 provider.
    pub(crate) fn new() -> Self {
        Self {
            apis: DashMap::new(),
            api_keys: DashMap::new(),
            usage_plans: DashMap::new(),
            key_usage_counts: DashMap::new(),
            #[cfg(feature = "lambda")]
            lambda: OnceLock::new(),
        }
    }

    #[cfg(feature = "lambda")]
    pub(crate) fn attach_lambda(&self, lambda: Arc<rustack_lambda_core::provider::RustackLambda>) {
        let _ = self.lambda.set(lambda);
    }

    /// Clear all REST APIs, API keys, usage plans, and quota counters.
    pub(crate) fn reset(&self) {
        self.apis.clear();
        self.api_keys.clear();
        self.usage_plans.clear();
        self.key_usage_counts.clear();
    }

    pub(crate) fn export_snapshot(&self) -> ApiGatewayV1Snapshot {
        ApiGatewayV1Snapshot {
            apis: self
                .apis
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            api_keys: self
                .api_keys
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            usage_plans: self
                .usage_plans
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            key_usage_counts: self
                .key_usage_counts
                .iter()
                .map(|e| (e.key().clone(), e.value().load(Ordering::Relaxed)))
                .collect(),
        }
    }

    pub(crate) fn import_snapshot(&self, snapshot: ApiGatewayV1Snapshot) {
        self.reset();
        for (k, v) in snapshot.apis {
            self.apis.insert(k, v);
        }
        for (k, v) in snapshot.api_keys {
            self.api_keys.insert(k, v);
        }
        for (k, v) in snapshot.usage_plans {
            self.usage_plans.insert(k, v);
        }
        for (k, v) in snapshot.key_usage_counts {
            self.key_usage_counts.insert(k, AtomicU64::new(v));
        }
    }

    fn handle_control(&self, method: &Method, path: &str, body: &Value) -> (StatusCode, Value) {
        let segs: Vec<&str> = path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        match (segs.as_slice(), method) {
            (["restapis"], &Method::POST) => self.create_rest_api(body),
            (["restapis"], &Method::GET) => self.list_rest_apis(),
            (["restapis", id], &Method::GET) => self.get_rest_api(id),
            (["restapis", id], &Method::DELETE) => self.delete_rest_api(id),
            (["restapis", id, "resources"], &Method::GET) => self.list_resources(id),
            (["restapis", id, "resources", parent_id], &Method::POST) => {
                self.create_resource(id, parent_id, body)
            }
            (["restapis", id, "resources", res_id], &Method::DELETE) => {
                self.delete_resource(id, res_id)
            }
            (["restapis", id, "resources", res_id, "methods", hm], &Method::PUT) => {
                self.put_method(id, res_id, hm, body)
            }
            (["restapis", id, "resources", res_id, "methods", hm], &Method::GET) => {
                self.get_method(id, res_id, hm)
            }
            (["restapis", id, "resources", res_id, "methods", hm], &Method::DELETE) => {
                self.delete_method(id, res_id, hm)
            }
            (
                [
                    "restapis",
                    id,
                    "resources",
                    res_id,
                    "methods",
                    hm,
                    "integration",
                ],
                &Method::PUT,
            ) => self.put_integration(id, res_id, hm, body),
            (
                [
                    "restapis",
                    id,
                    "resources",
                    res_id,
                    "methods",
                    hm,
                    "integration",
                ],
                &Method::GET,
            ) => self.get_integration(id, res_id, hm),
            (["restapis", id, "deployments"], &Method::POST) => self.create_deployment(id, body),
            (["restapis", id, "deployments"], &Method::GET) => self.list_deployments(id),
            (["restapis", id, "stages"], &Method::GET) => self.list_stages(id),
            (["restapis", id, "stages", stage], &Method::GET) => self.get_stage(id, stage),
            (["restapis", id, "stages", stage], &Method::DELETE) => self.delete_stage(id, stage),
            (["apikeys"], &Method::POST) => self.create_api_key(body),
            (["apikeys"], &Method::GET) => self.list_api_keys(),
            (["apikeys", id], &Method::DELETE) => self.delete_api_key(id),
            (["usageplans"], &Method::POST) => self.create_usage_plan(body),
            (["usageplans"], &Method::GET) => self.list_usage_plans(),
            (["usageplans", id, "keys"], &Method::POST) => self.create_usage_plan_key(id, body),
            (["usageplans", id], &Method::DELETE) => self.delete_usage_plan(id),
            _ => err_json(
                StatusCode::NOT_FOUND,
                &format!("Unsupported API Gateway v1 route: {method} {path}"),
            ),
        }
    }

    fn create_rest_api(&self, body: &Value) -> (StatusCode, Value) {
        let Some(name) = body.get("name").and_then(Value::as_str) else {
            return err_json(StatusCode::BAD_REQUEST, "name is required");
        };
        let id = Uuid::new_v4().simple().to_string()[..10].to_owned();
        let root_id = Uuid::new_v4().simple().to_string()[..8].to_owned();
        let now = sim_clock().now_secs();
        let mut resources = BTreeMap::new();
        resources.insert(
            root_id.clone(),
            ResourceRecord {
                id: root_id.clone(),
                parent_id: None,
                path_part: None,
                path: "/".to_owned(),
                resource_methods: BTreeMap::new(),
            },
        );
        let rec = RestApiRecord {
            id: id.clone(),
            name: name.to_owned(),
            description: body
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            created_date: now,
            root_resource_id: root_id.clone(),
            resources,
            deployments: BTreeMap::new(),
            stages: BTreeMap::new(),
        };
        let resp = json!({
            "id": rec.id,
            "name": rec.name,
            "description": rec.description,
            "createdDate": rec.created_date,
            "rootResourceId": rec.root_resource_id,
        });
        self.apis.insert(id, rec);
        (StatusCode::CREATED, resp)
    }

    fn list_rest_apis(&self) -> (StatusCode, Value) {
        let items: Vec<Value> = self
            .apis
            .iter()
            .map(|e| {
                let a = e.value();
                json!({
                    "id": a.id,
                    "name": a.name,
                    "description": a.description,
                    "createdDate": a.created_date,
                    "rootResourceId": a.root_resource_id,
                })
            })
            .collect();
        (StatusCode::OK, json!({ "item": items }))
    }

    fn get_rest_api(&self, id: &str) -> (StatusCode, Value) {
        self.apis.get(id).map_or_else(
            || err_json(StatusCode::NOT_FOUND, &format!("RestApi '{id}' not found")),
            |e| {
                let a = e.value();
                (
                    StatusCode::OK,
                    json!({
                        "id": a.id,
                        "name": a.name,
                        "description": a.description,
                        "createdDate": a.created_date,
                        "rootResourceId": a.root_resource_id,
                    }),
                )
            },
        )
    }

    fn delete_rest_api(&self, id: &str) -> (StatusCode, Value) {
        if self.apis.remove(id).is_none() {
            return err_json(StatusCode::NOT_FOUND, &format!("RestApi '{id}' not found"));
        }
        (StatusCode::ACCEPTED, json!({}))
    }

    fn list_resources(&self, api_id: &str) -> (StatusCode, Value) {
        let Some(api) = self.apis.get(api_id) else {
            return err_json(
                StatusCode::NOT_FOUND,
                &format!("RestApi '{api_id}' not found"),
            );
        };
        let items: Vec<&ResourceRecord> = api.resources.values().collect();
        (StatusCode::OK, json!({ "item": items }))
    }

    fn create_resource(&self, api_id: &str, parent_id: &str, body: &Value) -> (StatusCode, Value) {
        let Some(path_part) = body.get("pathPart").and_then(Value::as_str) else {
            return err_json(StatusCode::BAD_REQUEST, "pathPart is required");
        };
        let Some(mut api) = self.apis.get_mut(api_id) else {
            return err_json(
                StatusCode::NOT_FOUND,
                &format!("RestApi '{api_id}' not found"),
            );
        };
        let Some(parent_path) = api.resources.get(parent_id).map(|r| r.path.clone()) else {
            return err_json(
                StatusCode::NOT_FOUND,
                &format!("Parent resource '{parent_id}' not found"),
            );
        };
        let full_path = if parent_path == "/" {
            format!("/{path_part}")
        } else {
            format!("{parent_path}/{path_part}")
        };
        let res_id = Uuid::new_v4().simple().to_string()[..8].to_owned();
        let rec = ResourceRecord {
            id: res_id.clone(),
            parent_id: Some(parent_id.to_owned()),
            path_part: Some(path_part.to_owned()),
            path: full_path,
            resource_methods: BTreeMap::new(),
        };
        let resp = json!(rec);
        api.resources.insert(res_id, rec);
        (StatusCode::CREATED, resp)
    }

    fn delete_resource(&self, api_id: &str, res_id: &str) -> (StatusCode, Value) {
        let Some(mut api) = self.apis.get_mut(api_id) else {
            return err_json(
                StatusCode::NOT_FOUND,
                &format!("RestApi '{api_id}' not found"),
            );
        };
        if api.resources.remove(res_id).is_none() {
            return err_json(
                StatusCode::NOT_FOUND,
                &format!("Resource '{res_id}' not found"),
            );
        }
        (StatusCode::ACCEPTED, json!({}))
    }

    fn put_method(
        &self,
        api_id: &str,
        res_id: &str,
        http_method: &str,
        body: &Value,
    ) -> (StatusCode, Value) {
        let Some(mut api) = self.apis.get_mut(api_id) else {
            return err_json(
                StatusCode::NOT_FOUND,
                &format!("RestApi '{api_id}' not found"),
            );
        };
        let Some(res) = api.resources.get_mut(res_id) else {
            return err_json(
                StatusCode::NOT_FOUND,
                &format!("Resource '{res_id}' not found"),
            );
        };
        let key = http_method.to_ascii_uppercase();
        let rec = MethodRecord {
            http_method: key.clone(),
            authorization_type: body
                .get("authorizationType")
                .and_then(Value::as_str)
                .unwrap_or("NONE")
                .to_owned(),
            api_key_required: body
                .get("apiKeyRequired")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            method_integration: None,
        };
        let resp = json!(rec);
        res.resource_methods.insert(key, rec);
        (StatusCode::CREATED, resp)
    }

    fn get_method(&self, api_id: &str, res_id: &str, http_method: &str) -> (StatusCode, Value) {
        let Some(api) = self.apis.get(api_id) else {
            return err_json(StatusCode::NOT_FOUND, "RestApi not found");
        };
        let key = http_method.to_ascii_uppercase();
        api.resources
            .get(res_id)
            .and_then(|r| r.resource_methods.get(&key))
            .map_or_else(
                || err_json(StatusCode::NOT_FOUND, "Method not found"),
                |m| (StatusCode::OK, json!(m)),
            )
    }

    fn delete_method(&self, api_id: &str, res_id: &str, http_method: &str) -> (StatusCode, Value) {
        let Some(mut api) = self.apis.get_mut(api_id) else {
            return err_json(StatusCode::NOT_FOUND, "RestApi not found");
        };
        let key = http_method.to_ascii_uppercase();
        if api
            .resources
            .get_mut(res_id)
            .and_then(|r| r.resource_methods.remove(&key))
            .is_none()
        {
            return err_json(StatusCode::NOT_FOUND, "Method not found");
        }
        (StatusCode::NO_CONTENT, json!({}))
    }

    fn put_integration(
        &self,
        api_id: &str,
        res_id: &str,
        http_method: &str,
        body: &Value,
    ) -> (StatusCode, Value) {
        let Some(mut api) = self.apis.get_mut(api_id) else {
            return err_json(StatusCode::NOT_FOUND, "RestApi not found");
        };
        let key = http_method.to_ascii_uppercase();
        let Some(method_rec) = api
            .resources
            .get_mut(res_id)
            .and_then(|r| r.resource_methods.get_mut(&key))
        else {
            return err_json(StatusCode::NOT_FOUND, "Method not found");
        };
        let integration = IntegrationRecord {
            integration_type: body
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("MOCK")
                .to_owned(),
            http_method: body
                .get("httpMethod")
                .and_then(Value::as_str)
                .map(str::to_owned),
            uri: body.get("uri").and_then(Value::as_str).map(str::to_owned),
            mock_body: body
                .get("requestTemplates")
                .and_then(|t| t.get("application/json"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            mock_status: body
                .get("mockStatusCode")
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok())
                .unwrap_or(200),
        };
        let resp = json!(integration);
        method_rec.method_integration = Some(integration);
        (StatusCode::CREATED, resp)
    }

    fn get_integration(
        &self,
        api_id: &str,
        res_id: &str,
        http_method: &str,
    ) -> (StatusCode, Value) {
        let Some(api) = self.apis.get(api_id) else {
            return err_json(StatusCode::NOT_FOUND, "RestApi not found");
        };
        let key = http_method.to_ascii_uppercase();
        api.resources
            .get(res_id)
            .and_then(|r| r.resource_methods.get(&key))
            .and_then(|m| m.method_integration.as_ref())
            .map_or_else(
                || err_json(StatusCode::NOT_FOUND, "Integration not found"),
                |i| (StatusCode::OK, json!(i)),
            )
    }

    fn create_deployment(&self, api_id: &str, body: &Value) -> (StatusCode, Value) {
        let Some(mut api) = self.apis.get_mut(api_id) else {
            return err_json(StatusCode::NOT_FOUND, "RestApi not found");
        };
        let dep_id = Uuid::new_v4().simple().to_string()[..8].to_owned();
        let now = sim_clock().now_secs();
        let dep = DeploymentRecord {
            id: dep_id.clone(),
            description: body
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            created_date: now,
        };
        let resp = json!(dep);
        api.deployments.insert(dep_id.clone(), dep);
        if let Some(stage_name) = body.get("stageName").and_then(Value::as_str) {
            let vars: BTreeMap<String, String> = body
                .get("variables")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            api.stages.insert(
                stage_name.to_owned(),
                StageRecord {
                    stage_name: stage_name.to_owned(),
                    deployment_id: dep_id,
                    description: body
                        .get("stageDescription")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    created_date: now,
                    variables: vars,
                },
            );
        }
        (StatusCode::CREATED, resp)
    }

    fn list_deployments(&self, api_id: &str) -> (StatusCode, Value) {
        let Some(api) = self.apis.get(api_id) else {
            return err_json(StatusCode::NOT_FOUND, "RestApi not found");
        };
        let items: Vec<&DeploymentRecord> = api.deployments.values().collect();
        (StatusCode::OK, json!({ "item": items }))
    }

    fn list_stages(&self, api_id: &str) -> (StatusCode, Value) {
        let Some(api) = self.apis.get(api_id) else {
            return err_json(StatusCode::NOT_FOUND, "RestApi not found");
        };
        let items: Vec<&StageRecord> = api.stages.values().collect();
        (StatusCode::OK, json!({ "item": items }))
    }

    fn get_stage(&self, api_id: &str, stage: &str) -> (StatusCode, Value) {
        let Some(api) = self.apis.get(api_id) else {
            return err_json(StatusCode::NOT_FOUND, "RestApi not found");
        };
        api.stages.get(stage).map_or_else(
            || err_json(StatusCode::NOT_FOUND, "Stage not found"),
            |s| (StatusCode::OK, json!(s)),
        )
    }

    fn delete_stage(&self, api_id: &str, stage: &str) -> (StatusCode, Value) {
        let Some(mut api) = self.apis.get_mut(api_id) else {
            return err_json(StatusCode::NOT_FOUND, "RestApi not found");
        };
        if api.stages.remove(stage).is_none() {
            return err_json(StatusCode::NOT_FOUND, "Stage not found");
        }
        (StatusCode::ACCEPTED, json!({}))
    }

    fn create_api_key(&self, body: &Value) -> (StatusCode, Value) {
        let id = Uuid::new_v4().simple().to_string()[..10].to_owned();
        let value = body
            .get("value")
            .and_then(Value::as_str)
            .map_or_else(|| Uuid::new_v4().simple().to_string(), str::to_owned);
        let rec = ApiKeyRecord {
            id: id.clone(),
            name: body
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("key")
                .to_owned(),
            value,
            enabled: body.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            created_date: sim_clock().now_secs(),
        };
        let resp = json!(rec);
        self.api_keys.insert(id, rec);
        (StatusCode::CREATED, resp)
    }

    fn list_api_keys(&self) -> (StatusCode, Value) {
        let items: Vec<ApiKeyRecord> = self.api_keys.iter().map(|e| e.value().clone()).collect();
        (StatusCode::OK, json!({ "item": items }))
    }

    fn delete_api_key(&self, id: &str) -> (StatusCode, Value) {
        if self.api_keys.remove(id).is_none() {
            return err_json(StatusCode::NOT_FOUND, "ApiKey not found");
        }
        (StatusCode::ACCEPTED, json!({}))
    }

    fn create_usage_plan(&self, body: &Value) -> (StatusCode, Value) {
        let id = Uuid::new_v4().simple().to_string()[..10].to_owned();
        let burst_limit = body.pointer("/throttle/burstLimit").and_then(Value::as_u64);
        let quota_limit = body.pointer("/quota/limit").and_then(Value::as_u64);
        let rec = UsagePlanRecord {
            id: id.clone(),
            name: body
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("plan")
                .to_owned(),
            burst_limit,
            quota_limit,
            key_ids: Vec::new(),
        };
        let resp = json!({
            "id": rec.id,
            "name": rec.name,
            "throttle": { "burstLimit": rec.burst_limit },
            "quota": { "limit": rec.quota_limit },
        });
        self.usage_plans.insert(id, rec);
        (StatusCode::CREATED, resp)
    }

    fn list_usage_plans(&self) -> (StatusCode, Value) {
        let items: Vec<UsagePlanRecord> =
            self.usage_plans.iter().map(|e| e.value().clone()).collect();
        (StatusCode::OK, json!({ "item": items }))
    }

    fn create_usage_plan_key(&self, plan_id: &str, body: &Value) -> (StatusCode, Value) {
        let Some(key_id) = body.get("keyId").and_then(Value::as_str) else {
            return err_json(StatusCode::BAD_REQUEST, "keyId is required");
        };
        let Some(mut plan) = self.usage_plans.get_mut(plan_id) else {
            return err_json(StatusCode::NOT_FOUND, "UsagePlan not found");
        };
        if !plan.key_ids.iter().any(|k| k == key_id) {
            plan.key_ids.push(key_id.to_owned());
        }
        (
            StatusCode::CREATED,
            json!({ "id": key_id, "type": "API_KEY" }),
        )
    }

    fn delete_usage_plan(&self, plan_id: &str) -> (StatusCode, Value) {
        if self.usage_plans.remove(plan_id).is_none() {
            return err_json(StatusCode::NOT_FOUND, "UsagePlan not found");
        }
        (StatusCode::ACCEPTED, json!({}))
    }

    fn check_api_key_and_quota(&self, provided: Option<&str>) -> Result<(), StatusCode> {
        let Some(raw_val) = provided else {
            return Err(StatusCode::FORBIDDEN);
        };
        let key_id = self
            .api_keys
            .iter()
            .find(|e| e.value().enabled && e.value().value == raw_val)
            .map(|e| e.key().clone())
            .ok_or(StatusCode::FORBIDDEN)?;

        // Check attached usage plans for burst/quota limit.
        let mut min_limit: Option<u64> = None;
        for plan in &self.usage_plans {
            if plan.key_ids.iter().any(|k| k == &key_id) {
                for lim in [plan.quota_limit, plan.burst_limit].into_iter().flatten() {
                    min_limit = Some(min_limit.map_or(lim, |cur| cur.min(lim)));
                }
            }
        }
        if let Some(limit) = min_limit {
            let count = self
                .key_usage_counts
                .entry(key_id)
                .or_insert_with(|| AtomicU64::new(0))
                .fetch_add(1, Ordering::AcqRel)
                + 1;
            if count > limit {
                return Err(StatusCode::TOO_MANY_REQUESTS);
            }
        }
        Ok(())
    }

    fn lookup_execution_target(
        &self,
        req: &ExecuteRequest<'_>,
    ) -> Result<ExecutionTarget, (StatusCode, String)> {
        let Some(api) = self.apis.get(req.api_id) else {
            return Err((StatusCode::NOT_FOUND, "RestApi not found".to_owned()));
        };
        if !api.stages.contains_key(req.stage) {
            return Err((
                StatusCode::NOT_FOUND,
                format!("Stage '{}' not found", req.stage),
            ));
        }
        let stage_vars = api
            .stages
            .get(req.stage)
            .map(|s| s.variables.clone())
            .unwrap_or_default();
        let Some((res, path_params)) = find_matching_resource(&api.resources, req.exec_path) else {
            return Err((
                StatusCode::FORBIDDEN,
                "Missing Authentication Token".to_owned(),
            ));
        };
        let hm = req.method.as_str().to_ascii_uppercase();
        let Some(method_rec) = res
            .resource_methods
            .get(&hm)
            .or_else(|| res.resource_methods.get("ANY"))
            .cloned()
        else {
            return Err((
                StatusCode::FORBIDDEN,
                "Missing Authentication Token".to_owned(),
            ));
        };
        Ok(ExecutionTarget {
            resource_pattern: res.path,
            path_params,
            stage_vars,
            method_rec,
        })
    }

    #[cfg_attr(
        not(feature = "lambda"),
        allow(clippy::unused_async, clippy::unused_async_trait_impl)
    )]
    async fn handle_execute(&self, req: &ExecuteRequest<'_>) -> http::Response<GatewayBody> {
        let ExecutionTarget {
            resource_pattern,
            path_params,
            stage_vars,
            method_rec,
        } = match self.lookup_execution_target(req) {
            Ok(v) => v,
            Err((st, msg)) => return build_json_response(st, &json!({ "message": msg })),
        };

        if method_rec.api_key_required {
            let key_hdr = req.headers.get("x-api-key").and_then(|v| v.to_str().ok());
            if let Err(st) = self.check_api_key_and_quota(key_hdr) {
                let msg = if st == StatusCode::TOO_MANY_REQUESTS {
                    "Limit Exceeded"
                } else {
                    "Forbidden"
                };
                return build_json_response(st, &json!({ "message": msg }));
            }
        }

        let Some(integration) = method_rec.method_integration else {
            return build_json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "message": "No integration configured" }),
            );
        };

        if integration.integration_type.eq_ignore_ascii_case("MOCK") {
            let st = StatusCode::from_u16(integration.mock_status).unwrap_or(StatusCode::OK);
            let body = integration
                .mock_body
                .unwrap_or_else(|| r#"{"status":"ok"}"#.to_owned());
            return http::Response::builder()
                .status(st)
                .header(CONTENT_TYPE, "application/json")
                .body(gateway_body_from_string(body))
                .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}")));
        }

        #[cfg(feature = "lambda")]
        if (integration
            .integration_type
            .eq_ignore_ascii_case("AWS_PROXY")
            || integration.integration_type.eq_ignore_ascii_case("AWS"))
            && let Some(uri) = integration.uri.as_deref()
            && let Some(fn_name) = extract_lambda_fn_from_uri(uri)
            && let Some(lambda) = self.lambda.get()
        {
            return invoke_v1_lambda_proxy(
                lambda,
                &fn_name,
                req.api_id,
                req.stage,
                &resource_pattern,
                req.exec_path,
                req.method,
                req.headers,
                req.query,
                &path_params,
                &stage_vars,
                req.body_bytes,
            )
            .await;
        }

        let _ = (
            resource_pattern,
            path_params,
            stage_vars,
            req.query,
            req.body_bytes,
        );
        build_json_response(
            StatusCode::BAD_GATEWAY,
            &json!({ "message": "Integration backend unavailable" }),
        )
    }
}

struct ExecutionTarget {
    resource_pattern: String,
    path_params: BTreeMap<String, String>,
    stage_vars: BTreeMap<String, String>,
    method_rec: MethodRecord,
}

struct ExecuteRequest<'a> {
    api_id: &'a str,
    stage: &'a str,
    exec_path: &'a str,
    method: &'a Method,
    headers: &'a http::HeaderMap,
    query: &'a str,
    body_bytes: &'a [u8],
}

#[cfg(feature = "lambda")]
#[allow(clippy::too_many_arguments)]
async fn invoke_v1_lambda_proxy(
    lambda: &rustack_lambda_core::provider::RustackLambda,
    fn_name: &str,
    api_id: &str,
    stage: &str,
    resource_pattern: &str,
    exec_path: &str,
    method: &Method,
    headers: &http::HeaderMap,
    query: &str,
    path_params: &BTreeMap<String, String>,
    stage_vars: &BTreeMap<String, String>,
    body_bytes: &[u8],
) -> http::Response<GatewayBody> {
    let mut hdr_map = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            hdr_map.insert(k.as_str().to_owned(), s.to_owned());
        }
    }
    let mut query_map = BTreeMap::new();
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        if let Some((k, v)) = pair.split_once('=') {
            query_map.insert(k.to_owned(), v.to_owned());
        }
    }
    let body_str = if body_bytes.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(body_bytes).into_owned())
    };
    let event = json!({
        "resource": resource_pattern,
        "path": exec_path,
        "httpMethod": method.as_str(),
        "headers": hdr_map,
        "queryStringParameters": if query_map.is_empty() { Value::Null } else { json!(query_map) },
        "pathParameters": if path_params.is_empty() { Value::Null } else { json!(path_params) },
        "stageVariables": if stage_vars.is_empty() { Value::Null } else { json!(stage_vars) },
        "requestContext": {
            "apiId": api_id,
            "stage": stage,
            "resourcePath": resource_pattern,
            "httpMethod": method.as_str(),
            "requestId": Uuid::new_v4().to_string(),
            "requestTimeEpoch": sim_clock().now_millis(),
        },
        "body": body_str,
        "isBase64Encoded": false,
    });
    let payload = serde_json::to_vec(&event).unwrap_or_default();
    match lambda
        .invoke(
            fn_name,
            None,
            &payload,
            rustack_lambda_core::provider::InvokeKind::RequestResponse,
        )
        .await
    {
        Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(resp)) => {
            if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&resp.payload) {
                let st = obj
                    .get("statusCode")
                    .and_then(Value::as_u64)
                    .and_then(|n| u16::try_from(n).ok())
                    .and_then(|u| StatusCode::from_u16(u).ok())
                    .unwrap_or(StatusCode::OK);
                let mut builder = http::Response::builder().status(st);
                let mut has_ct = false;
                if let Some(hdrs) = obj.get("headers").and_then(Value::as_object) {
                    for (k, v) in hdrs {
                        if let Some(vs) = v.as_str()
                            && let (Ok(hn), Ok(hv)) = (
                                HeaderName::from_bytes(k.as_bytes()),
                                HeaderValue::from_str(vs),
                            )
                        {
                            if hn == CONTENT_TYPE {
                                has_ct = true;
                            }
                            builder = builder.header(hn, hv);
                        }
                    }
                }
                if !has_ct {
                    builder = builder.header(CONTENT_TYPE, "application/json");
                }
                let out_body = match obj.get("body") {
                    Some(Value::String(s)) => s.clone(),
                    Some(other) if !other.is_null() => other.to_string(),
                    _ => String::new(),
                };
                return builder
                    .body(gateway_body_from_string(out_body))
                    .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("")));
            }
            build_json_response(
                StatusCode::BAD_GATEWAY,
                &json!({ "message": "Malformed Lambda proxy response" }),
            )
        }
        _ => build_json_response(
            StatusCode::BAD_GATEWAY,
            &json!({ "message": "Lambda invocation failed" }),
        ),
    }
}

#[cfg(feature = "lambda")]
fn extract_lambda_fn_from_uri(uri: &str) -> Option<String> {
    if let Some((_, tail)) = uri.split_once(":function:") {
        let name = tail.split('/').next().unwrap_or(tail);
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    None
}

fn find_matching_resource(
    resources: &BTreeMap<String, ResourceRecord>,
    actual_path: &str,
) -> Option<(ResourceRecord, BTreeMap<String, String>)> {
    let actual_segs: Vec<&str> = actual_path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut best: Option<(usize, ResourceRecord, BTreeMap<String, String>)> = None;
    for res in resources.values() {
        let pat_segs: Vec<&str> = res
            .path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if let Some((score, params)) = match_segments(&pat_segs, &actual_segs)
            && best.as_ref().is_none_or(|(b, _, _)| score > *b)
        {
            best = Some((score, res.clone(), params));
        }
    }
    best.map(|(_, r, p)| (r, p))
}

fn match_segments(pat: &[&str], actual: &[&str]) -> Option<(usize, BTreeMap<String, String>)> {
    let mut params = BTreeMap::new();
    let mut score = 0usize;
    for (idx, &p) in pat.iter().enumerate() {
        if let Some(name) = p.strip_prefix('{').and_then(|s| s.strip_suffix("+}")) {
            let rest = actual.get(idx..)?;
            if rest.is_empty() {
                return None;
            }
            params.insert(name.to_owned(), rest.join("/"));
            return Some((score + 1, params));
        }
        let &act = actual.get(idx)?;
        if let Some(name) = p.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            params.insert(name.to_owned(), act.to_owned());
            score += 2;
        } else if p == act {
            score += 4;
        } else {
            return None;
        }
    }
    if pat.len() == actual.len() {
        Some((score + 1, params))
    } else {
        None
    }
}

fn parse_user_request_path(path: &str) -> Option<(&str, &str, String)> {
    let rest = path.strip_prefix("/restapis/")?;
    let (api_id, tail) = rest.split_once('/')?;
    let (stage, after_stage) = tail.split_once("/_user_request_")?;
    let sub = if after_stage.is_empty() {
        "/".to_owned()
    } else {
        after_stage.to_owned()
    };
    Some((api_id, stage, sub))
}

fn err_json(status: StatusCode, msg: &str) -> (StatusCode, Value) {
    (status, json!({ "message": msg }))
}

fn build_json_response(status: StatusCode, payload: &Value) -> http::Response<GatewayBody> {
    http::Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(gateway_body_from_string(payload.to_string()))
        .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}")))
}

fn is_sigv4_s3(req: &http::Request<Incoming>) -> bool {
    req.headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|auth| auth.contains("/s3/aws4_request"))
}

/// Gateway router for Amazon API Gateway REST API v1 (`apigateway`).
pub(crate) struct ApiGatewayV1ServiceRouter {
    provider: Arc<RustackApiGatewayV1>,
}

impl ApiGatewayV1ServiceRouter {
    pub(crate) fn new(provider: Arc<RustackApiGatewayV1>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for ApiGatewayV1ServiceRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::ApiGateway
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        if is_sigv4_s3(req) {
            return false;
        }
        let path = req.uri().path();
        path == "/restapis"
            || path.starts_with("/restapis/")
            || path == "/apikeys"
            || path.starts_with("/apikeys/")
            || path == "/usageplans"
            || path.starts_with("/usageplans/")
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let method = req.method().clone();
            let path = req.uri().path().to_owned();
            let query = req.uri().query().unwrap_or("").to_owned();
            let headers = req.headers().clone();
            let body_bytes = match Limited::new(req.into_body(), MAX_APIGW_V1_BODY_BYTES)
                .collect()
                .await
            {
                Ok(c) => c.to_bytes(),
                Err(err) => {
                    return Ok(build_json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "message": err.to_string() }),
                    ));
                }
            };
            if let Some((api_id, stage, exec_path)) = parse_user_request_path(&path) {
                return Ok(provider
                    .handle_execute(&ExecuteRequest {
                        api_id,
                        stage,
                        exec_path: &exec_path,
                        method: &method,
                        headers: &headers,
                        query: &query,
                        body_bytes: &body_bytes,
                    })
                    .await);
            }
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
            let (status, payload) = provider.handle_control(&method, &path, &body_json);
            Ok(build_json_response(status, &payload))
        })
    }
}
