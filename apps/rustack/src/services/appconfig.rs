//! AWS `AppConfig` (`appconfig` + `appconfigdata`) pure-Rust REST-JSON implementation.
//!
//! Supported control-plane operations:
//! - Applications: `POST/GET /applications`, `GET/DELETE /applications/{appId}`
//! - Environments: `POST/GET /applications/{appId}/environments`, `GET/DELETE
//!   .../environments/{envId}`
//! - Configuration Profiles: `POST/GET /applications/{appId}/configurationprofiles`
//! - Hosted Configuration Versions: `POST/GET .../hostedconfigurationversions`, `GET .../{ver}`
//! - Deployment Strategies: `POST/GET /deploymentstrategies`, `GET/DELETE
//!   /deploymentstrategies/{id}`
//! - Deployments: `POST/GET .../deployments`, `GET/DELETE .../deployments/{num}`
//!
//! Supported `appconfigdata` data-plane operations:
//! - `POST /sessions` (`StartConfigurationSession`)
//! - `GET /configuration?configuration_token=...` (`GetLatestConfiguration`)
//!
//! Progressive deployments advance deterministically against [`rustack_core::clock::SimClock`].
//! If any `CloudWatch` alarm configured in the Environment's `Monitors` enters `ALARM`
//! state during `DEPLOYING` or `BAKING`, the deployment automatically rolls back to
//! `ROLLED_BACK` and restores the previous stable configuration version!

#[cfg(feature = "cloudwatch")]
use std::sync::OnceLock;
use std::{
    collections::BTreeMap,
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use dashmap::DashMap;
use http::{HeaderName, HeaderValue, Method, StatusCode};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use rustack_core::{ServiceId, clock::global as sim_clock};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::service::{GatewayBody, ServiceRouter, gateway_body_from_string};

const MAX_APPCONFIG_BODY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone)]
struct AppRecord {
    id: String,
    name: String,
    description: String,
}

#[derive(Debug, Clone)]
struct EnvRecord {
    id: String,
    application_id: String,
    name: String,
    description: String,
    monitor_alarm_arns: Vec<String>,
}

#[derive(Debug, Clone)]
struct ProfileRecord {
    id: String,
    application_id: String,
    name: String,
    location_uri: String,
    profile_type: String,
}

#[derive(Debug, Clone)]
struct HostedVersion {
    version_number: u32,
    content_type: String,
    content: Vec<u8>,
}

#[derive(Debug, Clone)]
struct StrategyRecord {
    id: String,
    name: String,
    duration_minutes: u32,
    final_bake_minutes: u32,
    growth_factor: f64,
}

#[derive(Debug, Clone)]
struct DeploymentRecord {
    application_id: String,
    environment_id: String,
    profile_id: String,
    strategy_id: String,
    deployment_number: u32,
    configuration_version: u32,
    previous_version: Option<u32>,
    state: String,
    percentage_complete: f64,
    started_at_ms: i64,
    completed_at_ms: Option<i64>,
    duration_minutes: u32,
    final_bake_minutes: u32,
}

#[derive(Debug, Clone)]
struct ConfigSession {
    application_id: String,
    environment_id: String,
    profile_id: String,
    last_served_version: Option<u32>,
}

/// Summary view exposed to Inspector / Chaos Studio UI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AppConfigSummary {
    pub(crate) applications: usize,
    pub(crate) environments: usize,
    pub(crate) profiles: usize,
    pub(crate) deployments: usize,
    pub(crate) rolled_back_deployments: usize,
}

/// Pure-Rust AWS `AppConfig` & `AppConfigData` runtime provider.
/// In-memory hot snapshot of AWS AppConfig state.
#[derive(Debug, Clone)]
pub(crate) struct AppConfigSnapshot {
    apps: Vec<(String, AppRecord)>,
    envs: Vec<((String, String), EnvRecord)>,
    profiles: Vec<((String, String), ProfileRecord)>,
    versions: Vec<((String, String, u32), HostedVersion)>,
    version_seqs: Vec<((String, String), u32)>,
    strategies: Vec<(String, StrategyRecord)>,
    deployments: Vec<((String, String, u32), DeploymentRecord)>,
    deployment_seqs: Vec<((String, String), u32)>,
    active_config: Vec<((String, String, String), u32)>,
    sessions: Vec<(String, ConfigSession)>,
    id_seq: u32,
}

pub(crate) struct RustackAppConfig {
    apps: DashMap<String, AppRecord>,
    envs: DashMap<(String, String), EnvRecord>,
    profiles: DashMap<(String, String), ProfileRecord>,
    versions: DashMap<(String, String, u32), HostedVersion>,
    version_seqs: DashMap<(String, String), u32>,
    strategies: DashMap<String, StrategyRecord>,
    deployments: DashMap<(String, String, u32), DeploymentRecord>,
    deployment_seqs: DashMap<(String, String), u32>,
    active_config: DashMap<(String, String, String), u32>,
    sessions: DashMap<String, ConfigSession>,
    id_seq: AtomicU32,
    #[cfg(feature = "cloudwatch")]
    cloudwatch: OnceLock<Arc<rustack_cloudwatch_core::provider::RustackCloudWatch>>,
}

impl std::fmt::Debug for RustackAppConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustackAppConfig")
            .field("apps", &self.apps.len())
            .field("deployments", &self.deployments.len())
            .finish_non_exhaustive()
    }
}

impl Default for RustackAppConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl RustackAppConfig {
    pub(crate) fn new() -> Self {
        Self {
            apps: DashMap::new(),
            envs: DashMap::new(),
            profiles: DashMap::new(),
            versions: DashMap::new(),
            version_seqs: DashMap::new(),
            strategies: DashMap::new(),
            deployments: DashMap::new(),
            deployment_seqs: DashMap::new(),
            active_config: DashMap::new(),
            sessions: DashMap::new(),
            id_seq: AtomicU32::new(1),
            #[cfg(feature = "cloudwatch")]
            cloudwatch: OnceLock::new(),
        }
    }

    #[cfg(feature = "cloudwatch")]
    pub(crate) fn attach_cloudwatch(
        &self,
        cw: Arc<rustack_cloudwatch_core::provider::RustackCloudWatch>,
    ) {
        let _ = self.cloudwatch.set(cw);
    }

    /// Clear all `AppConfig` resources and sessions (`POST /_rustack/admin/reset`).
    pub(crate) fn reset(&self) {
        self.apps.clear();
        self.envs.clear();
        self.profiles.clear();
        self.versions.clear();
        self.version_seqs.clear();
        self.strategies.clear();
        self.deployments.clear();
        self.deployment_seqs.clear();
        self.active_config.clear();
        self.sessions.clear();
        self.id_seq.store(1, Ordering::Relaxed);
    }

    pub(crate) fn export_snapshot(&self) -> AppConfigSnapshot {
        AppConfigSnapshot {
            apps: self
                .apps
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            envs: self
                .envs
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            profiles: self
                .profiles
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            versions: self
                .versions
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            version_seqs: self
                .version_seqs
                .iter()
                .map(|e| (e.key().clone(), *e.value()))
                .collect(),
            strategies: self
                .strategies
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            deployments: self
                .deployments
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            deployment_seqs: self
                .deployment_seqs
                .iter()
                .map(|e| (e.key().clone(), *e.value()))
                .collect(),
            active_config: self
                .active_config
                .iter()
                .map(|e| (e.key().clone(), *e.value()))
                .collect(),
            sessions: self
                .sessions
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            id_seq: self.id_seq.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn import_snapshot(&self, snapshot: AppConfigSnapshot) {
        self.reset();
        for (k, v) in snapshot.apps {
            self.apps.insert(k, v);
        }
        for (k, v) in snapshot.envs {
            self.envs.insert(k, v);
        }
        for (k, v) in snapshot.profiles {
            self.profiles.insert(k, v);
        }
        for (k, v) in snapshot.versions {
            self.versions.insert(k, v);
        }
        for (k, v) in snapshot.version_seqs {
            self.version_seqs.insert(k, v);
        }
        for (k, v) in snapshot.strategies {
            self.strategies.insert(k, v);
        }
        for (k, v) in snapshot.deployments {
            self.deployments.insert(k, v);
        }
        for (k, v) in snapshot.deployment_seqs {
            self.deployment_seqs.insert(k, v);
        }
        for (k, v) in snapshot.active_config {
            self.active_config.insert(k, v);
        }
        for (k, v) in snapshot.sessions {
            self.sessions.insert(k, v);
        }
        self.id_seq.store(snapshot.id_seq, Ordering::Relaxed);
    }

    /// Return high-level summary for Inspector / Chaos Studio.
    pub(crate) fn snapshot_summary(&self) -> AppConfigSummary {
        let rolled_back = self
            .deployments
            .iter()
            .filter(|e| e.value().state == "ROLLED_BACK")
            .count();
        AppConfigSummary {
            applications: self.apps.len(),
            environments: self.envs.len(),
            profiles: self.profiles.len(),
            deployments: self.deployments.len(),
            rolled_back_deployments: rolled_back,
        }
    }

    fn next_short_id(&self) -> String {
        let n = self.id_seq.fetch_add(1, Ordering::Relaxed);
        format!("cfg{n:04x}")
    }

    /// Advance active progressive deployments against `now_ms` and enforce
    /// automatic `CloudWatch` Alarm rollback.
    pub(crate) fn evaluate_deployments(&self, now_ms: i64) -> usize {
        let keys: Vec<(String, String, u32)> = self
            .deployments
            .iter()
            .filter(|e| matches!(e.value().state.as_str(), "DEPLOYING" | "BAKING"))
            .map(|e| e.key().clone())
            .collect();

        let mut transitions = 0usize;
        for key in keys {
            let Some(mut entry) = self.deployments.get_mut(&key) else {
                continue;
            };
            let dep = entry.value_mut();
            let alarm_firing = self.is_env_alarm_firing(&dep.application_id, &dep.environment_id);
            if alarm_firing {
                "ROLLED_BACK".clone_into(&mut dep.state);
                dep.completed_at_ms = Some(now_ms);
                let active_key = (
                    dep.application_id.clone(),
                    dep.environment_id.clone(),
                    dep.profile_id.clone(),
                );
                if let Some(prev) = dep.previous_version {
                    self.active_config.insert(active_key, prev);
                } else {
                    self.active_config.remove(&active_key);
                }
                transitions += 1;
                continue;
            }

            let elapsed_ms = now_ms.saturating_sub(dep.started_at_ms).max(0);
            let deploy_ms = i64::from(dep.duration_minutes).saturating_mul(60_000);
            let total_ms =
                deploy_ms.saturating_add(i64::from(dep.final_bake_minutes).saturating_mul(60_000));

            if elapsed_ms >= total_ms {
                dep.percentage_complete = 100.0;
                "COMPLETE".clone_into(&mut dep.state);
                dep.completed_at_ms = Some(now_ms);
                self.active_config.insert(
                    (
                        dep.application_id.clone(),
                        dep.environment_id.clone(),
                        dep.profile_id.clone(),
                    ),
                    dep.configuration_version,
                );
                transitions += 1;
            } else if deploy_ms > 0 && elapsed_ms < deploy_ms {
                #[allow(clippy::cast_precision_loss)]
                let pct = ((elapsed_ms as f64) / (deploy_ms as f64) * 100.0).clamp(1.0, 99.0);
                dep.percentage_complete = pct;
                "DEPLOYING".clone_into(&mut dep.state);
            } else {
                dep.percentage_complete = 100.0;
                "BAKING".clone_into(&mut dep.state);
            }
        }
        transitions
    }

    #[cfg_attr(not(feature = "cloudwatch"), allow(clippy::unused_self))]
    fn is_env_alarm_firing(&self, app_id: &str, env_id: &str) -> bool {
        #[cfg(feature = "cloudwatch")]
        {
            let Some(env) = self.envs.get(&(app_id.to_owned(), env_id.to_owned())) else {
                return false;
            };
            if env.monitor_alarm_arns.is_empty() {
                return false;
            }
            let Some(cw) = self.cloudwatch.get() else {
                return false;
            };
            env.monitor_alarm_arns
                .iter()
                .any(|arn| cw.is_alarm_in_alarm_state(arn))
        }
        #[cfg(not(feature = "cloudwatch"))]
        {
            let _ = (app_id, env_id);
            false
        }
    }

    fn handle_request(
        &self,
        method: &Method,
        path: &str,
        query: &BTreeMap<String, String>,
        content_type: &str,
        raw_body: &[u8],
    ) -> http::Response<GatewayBody> {
        let trimmed = path.trim_matches('/');
        let segs: Vec<&str> = trimmed.split('/').collect();

        // Data plane: POST /sessions and GET /configuration
        if segs == ["sessions"] && method == Method::POST {
            let body: Value = serde_json::from_slice(raw_body).unwrap_or_else(|_| json!({}));
            return json_resp(self.start_configuration_session(&body));
        }
        if segs == ["configuration"] && method == Method::GET {
            return self.get_latest_configuration(query);
        }

        // Hosted configuration version creation accepts raw bytes body (not necessarily JSON).
        if let (
            &Method::POST,
            [
                "applications",
                app_id,
                "configurationprofiles",
                prof_id,
                "hostedconfigurationversions",
            ],
        ) = (method, segs.as_slice())
        {
            return json_resp(self.create_hosted_version(app_id, prof_id, content_type, raw_body));
        }
        if let (
            &Method::GET,
            [
                "applications",
                app_id,
                "configurationprofiles",
                prof_id,
                "hostedconfigurationversions",
                ver,
            ],
        ) = (method, segs.as_slice())
        {
            return self.get_hosted_version(app_id, prof_id, ver);
        }

        let body: Value = if raw_body.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(raw_body).unwrap_or_else(|_| json!({}))
        };
        json_resp(self.handle_control_plane(method, &segs, &body))
    }

    fn handle_control_plane(
        &self,
        method: &Method,
        segs: &[&str],
        body: &Value,
    ) -> (StatusCode, Value) {
        match (method, segs) {
            (&Method::POST, ["applications"]) => self.create_application(body),
            (&Method::GET, ["applications"]) => self.list_applications(),
            (&Method::GET, ["applications", id]) => self.get_application(id),
            (&Method::DELETE, ["applications", id]) => self.delete_application(id),
            (&Method::POST, ["applications", app_id, "environments"]) => {
                self.create_environment(app_id, body)
            }
            (&Method::GET, ["applications", app_id, "environments"]) => {
                self.list_environments(app_id)
            }
            (&Method::GET, ["applications", app_id, "environments", env_id]) => {
                self.get_environment(app_id, env_id)
            }
            (&Method::DELETE, ["applications", app_id, "environments", env_id]) => {
                self.delete_environment(app_id, env_id)
            }
            (&Method::POST, ["applications", app_id, "configurationprofiles"]) => {
                self.create_profile(app_id, body)
            }
            (&Method::GET, ["applications", app_id, "configurationprofiles"]) => {
                self.list_profiles(app_id)
            }
            (&Method::POST, ["deploymentstrategies"]) => self.create_strategy(body),
            (&Method::GET, ["deploymentstrategies"]) => self.list_strategies(),
            (
                &Method::POST,
                [
                    "applications",
                    app_id,
                    "environments",
                    env_id,
                    "deployments",
                ],
            ) => self.start_deployment(app_id, env_id, body),
            (
                &Method::GET,
                [
                    "applications",
                    app_id,
                    "environments",
                    env_id,
                    "deployments",
                ],
            ) => self.list_deployments(app_id, env_id),
            (
                &Method::GET,
                [
                    "applications",
                    app_id,
                    "environments",
                    env_id,
                    "deployments",
                    num,
                ],
            ) => self.get_deployment(app_id, env_id, num),
            (
                &Method::DELETE,
                [
                    "applications",
                    app_id,
                    "environments",
                    env_id,
                    "deployments",
                    num,
                ],
            ) => self.stop_deployment(app_id, env_id, num),
            _ => err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Unknown AppConfig path",
            ),
        }
    }

    fn create_application(&self, body: &Value) -> (StatusCode, Value) {
        let Some(name) = body
            .get("Name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "BadRequestException",
                "Name is required",
            );
        };
        let id = self.next_short_id();
        let desc = body
            .get("Description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        self.apps.insert(
            id.clone(),
            AppRecord {
                id: id.clone(),
                name: name.to_owned(),
                description: desc.clone(),
            },
        );
        (
            StatusCode::CREATED,
            json!({ "Id": id, "Name": name, "Description": desc }),
        )
    }

    fn list_applications(&self) -> (StatusCode, Value) {
        let items: Vec<Value> = self
            .apps
            .iter()
            .map(|e| json!({ "Id": e.id, "Name": e.name, "Description": e.description }))
            .collect();
        (StatusCode::OK, json!({ "Items": items }))
    }

    fn get_application(&self, id: &str) -> (StatusCode, Value) {
        let Some(app) = self.apps.get(id) else {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Application not found",
            );
        };
        (
            StatusCode::OK,
            json!({ "Id": app.id, "Name": app.name, "Description": app.description }),
        )
    }

    fn delete_application(&self, id: &str) -> (StatusCode, Value) {
        if self.apps.remove(id).is_none() {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Application not found",
            );
        }
        (StatusCode::NO_CONTENT, json!({}))
    }

    fn create_environment(&self, app_id: &str, body: &Value) -> (StatusCode, Value) {
        if !self.apps.contains_key(app_id) {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Application not found",
            );
        }
        let Some(name) = body
            .get("Name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "BadRequestException",
                "Name is required",
            );
        };
        let id = self.next_short_id();
        let desc = body
            .get("Description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let monitors: Vec<String> = body
            .get("Monitors")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("AlarmArn").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        self.envs.insert(
            (app_id.to_owned(), id.clone()),
            EnvRecord {
                id: id.clone(),
                application_id: app_id.to_owned(),
                name: name.to_owned(),
                description: desc.clone(),
                monitor_alarm_arns: monitors.clone(),
            },
        );
        let mon_json: Vec<Value> = monitors.iter().map(|a| json!({ "AlarmArn": a })).collect();
        (
            StatusCode::CREATED,
            json!({
                "ApplicationId": app_id,
                "Id": id,
                "Name": name,
                "Description": desc,
                "State": "READY_FOR_DEPLOYMENT",
                "Monitors": mon_json,
            }),
        )
    }

    fn list_environments(&self, app_id: &str) -> (StatusCode, Value) {
        let items: Vec<Value> = self
            .envs
            .iter()
            .filter(|e| e.key().0 == app_id)
            .map(|e| {
                json!({
                    "ApplicationId": e.application_id,
                    "Id": e.id,
                    "Name": e.name,
                    "Description": e.description,
                    "State": "READY_FOR_DEPLOYMENT",
                })
            })
            .collect();
        (StatusCode::OK, json!({ "Items": items }))
    }

    fn get_environment(&self, app_id: &str, env_id: &str) -> (StatusCode, Value) {
        let Some(env) = self.envs.get(&(app_id.to_owned(), env_id.to_owned())) else {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Environment not found",
            );
        };
        let mon_json: Vec<Value> = env
            .monitor_alarm_arns
            .iter()
            .map(|a| json!({ "AlarmArn": a }))
            .collect();
        (
            StatusCode::OK,
            json!({
                "ApplicationId": env.application_id,
                "Id": env.id,
                "Name": env.name,
                "Description": env.description,
                "State": "READY_FOR_DEPLOYMENT",
                "Monitors": mon_json,
            }),
        )
    }

    fn delete_environment(&self, app_id: &str, env_id: &str) -> (StatusCode, Value) {
        if self
            .envs
            .remove(&(app_id.to_owned(), env_id.to_owned()))
            .is_none()
        {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Environment not found",
            );
        }
        (StatusCode::NO_CONTENT, json!({}))
    }

    fn create_profile(&self, app_id: &str, body: &Value) -> (StatusCode, Value) {
        if !self.apps.contains_key(app_id) {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Application not found",
            );
        }
        let Some(name) = body
            .get("Name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "BadRequestException",
                "Name is required",
            );
        };
        let id = self.next_short_id();
        let location_uri = body
            .get("LocationUri")
            .and_then(Value::as_str)
            .unwrap_or("hosted")
            .to_owned();
        let profile_type = body
            .get("Type")
            .and_then(Value::as_str)
            .unwrap_or("AWS.Freeform")
            .to_owned();
        self.profiles.insert(
            (app_id.to_owned(), id.clone()),
            ProfileRecord {
                id: id.clone(),
                application_id: app_id.to_owned(),
                name: name.to_owned(),
                location_uri: location_uri.clone(),
                profile_type: profile_type.clone(),
            },
        );
        (
            StatusCode::CREATED,
            json!({
                "ApplicationId": app_id,
                "Id": id,
                "Name": name,
                "LocationUri": location_uri,
                "Type": profile_type,
            }),
        )
    }

    fn list_profiles(&self, app_id: &str) -> (StatusCode, Value) {
        let items: Vec<Value> = self
            .profiles
            .iter()
            .filter(|e| e.key().0 == app_id)
            .map(|e| {
                json!({
                    "ApplicationId": e.application_id,
                    "Id": e.id,
                    "Name": e.name,
                    "LocationUri": e.location_uri,
                    "Type": e.profile_type,
                })
            })
            .collect();
        (StatusCode::OK, json!({ "Items": items }))
    }

    fn create_hosted_version(
        &self,
        app_id: &str,
        prof_id: &str,
        content_type: &str,
        raw_body: &[u8],
    ) -> (StatusCode, Value) {
        if !self
            .profiles
            .contains_key(&(app_id.to_owned(), prof_id.to_owned()))
        {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Configuration profile not found",
            );
        }
        let ver = {
            let mut seq = self
                .version_seqs
                .entry((app_id.to_owned(), prof_id.to_owned()))
                .or_insert(0);
            *seq += 1;
            *seq
        };
        let ct = if content_type.is_empty() {
            "application/json".to_owned()
        } else {
            content_type.to_owned()
        };
        self.versions.insert(
            (app_id.to_owned(), prof_id.to_owned(), ver),
            HostedVersion {
                version_number: ver,
                content_type: ct.clone(),
                content: raw_body.to_vec(),
            },
        );
        (
            StatusCode::CREATED,
            json!({
                "ApplicationId": app_id,
                "ConfigurationProfileId": prof_id,
                "VersionNumber": ver,
                "ContentType": ct,
            }),
        )
    }

    fn get_hosted_version(
        &self,
        app_id: &str,
        prof_id: &str,
        ver_str: &str,
    ) -> http::Response<GatewayBody> {
        let Ok(ver) = ver_str.parse::<u32>() else {
            return json_resp(err_json(
                StatusCode::BAD_REQUEST,
                "BadRequestException",
                "Invalid VersionNumber",
            ));
        };
        let Some(rec) = self
            .versions
            .get(&(app_id.to_owned(), prof_id.to_owned(), ver))
        else {
            return json_resp(err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Hosted configuration version not found",
            ));
        };
        let mut resp = http::Response::new(gateway_body_from_string(
            String::from_utf8_lossy(&rec.content).into_owned(),
        ));
        *resp.status_mut() = StatusCode::OK;
        if let Ok(v) = HeaderValue::from_str(&rec.content_type) {
            resp.headers_mut().insert(http::header::CONTENT_TYPE, v);
        }
        if let Ok(v) = HeaderValue::from_str(&rec.version_number.to_string()) {
            resp.headers_mut()
                .insert(HeaderName::from_static("version-number"), v);
        }
        resp
    }

    fn create_strategy(&self, body: &Value) -> (StatusCode, Value) {
        let Some(name) = body
            .get("Name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "BadRequestException",
                "Name is required",
            );
        };
        let id = self.next_short_id();
        let duration_minutes = body
            .get("DeploymentDurationInMinutes")
            .and_then(Value::as_u64)
            .map_or(0, |v| u32::try_from(v).unwrap_or(0));
        let final_bake_minutes = body
            .get("FinalBakeTimeInMinutes")
            .and_then(Value::as_u64)
            .map_or(0, |v| u32::try_from(v).unwrap_or(0));
        let growth_factor = body
            .get("GrowthFactor")
            .and_then(Value::as_f64)
            .unwrap_or(100.0);
        self.strategies.insert(
            id.clone(),
            StrategyRecord {
                id: id.clone(),
                name: name.to_owned(),
                duration_minutes,
                final_bake_minutes,
                growth_factor,
            },
        );
        (
            StatusCode::CREATED,
            json!({
                "Id": id,
                "Name": name,
                "DeploymentDurationInMinutes": duration_minutes,
                "FinalBakeTimeInMinutes": final_bake_minutes,
                "GrowthFactor": growth_factor,
            }),
        )
    }

    fn list_strategies(&self) -> (StatusCode, Value) {
        let items: Vec<Value> = self
            .strategies
            .iter()
            .map(|e| {
                json!({
                    "Id": e.id,
                    "Name": e.name,
                    "DeploymentDurationInMinutes": e.duration_minutes,
                    "FinalBakeTimeInMinutes": e.final_bake_minutes,
                    "GrowthFactor": e.growth_factor,
                })
            })
            .collect();
        (StatusCode::OK, json!({ "Items": items }))
    }

    fn start_deployment(&self, app_id: &str, env_id: &str, body: &Value) -> (StatusCode, Value) {
        if !self
            .envs
            .contains_key(&(app_id.to_owned(), env_id.to_owned()))
        {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Environment not found",
            );
        }
        let Some(prof_id) = body.get("ConfigurationProfileId").and_then(Value::as_str) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "BadRequestException",
                "ConfigurationProfileId is required",
            );
        };
        let Some(ver_num) = body
            .get("ConfigurationVersion")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<u32>().ok())
        else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "BadRequestException",
                "ConfigurationVersion is required",
            );
        };
        if !self
            .versions
            .contains_key(&(app_id.to_owned(), prof_id.to_owned(), ver_num))
        {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "ConfigurationVersion not found",
            );
        }
        let strategy_id = body
            .get("DeploymentStrategyId")
            .and_then(Value::as_str)
            .unwrap_or("AppConfig.AllAtOnce")
            .to_owned();
        let (duration_minutes, final_bake_minutes) = self
            .strategies
            .get(&strategy_id)
            .map_or((0, 0), |s| (s.duration_minutes, s.final_bake_minutes));
        let num = {
            let mut seq = self
                .deployment_seqs
                .entry((app_id.to_owned(), env_id.to_owned()))
                .or_insert(0);
            *seq += 1;
            *seq
        };
        let active_key = (app_id.to_owned(), env_id.to_owned(), prof_id.to_owned());
        let previous_version = self.active_config.get(&active_key).map(|v| *v.value());
        let now_ms = sim_clock().now_millis();
        let immediate = duration_minutes == 0 && final_bake_minutes == 0;
        let state = if immediate {
            "COMPLETE".to_owned()
        } else {
            "DEPLOYING".to_owned()
        };
        self.active_config.insert(active_key, ver_num);
        let rec = DeploymentRecord {
            application_id: app_id.to_owned(),
            environment_id: env_id.to_owned(),
            profile_id: prof_id.to_owned(),
            strategy_id,
            deployment_number: num,
            configuration_version: ver_num,
            previous_version,
            state,
            percentage_complete: if immediate { 100.0 } else { 10.0 },
            started_at_ms: now_ms,
            completed_at_ms: immediate.then_some(now_ms),
            duration_minutes,
            final_bake_minutes,
        };
        self.deployments
            .insert((app_id.to_owned(), env_id.to_owned(), num), rec.clone());
        (StatusCode::CREATED, deployment_to_json(&rec))
    }

    fn get_deployment(&self, app_id: &str, env_id: &str, num_str: &str) -> (StatusCode, Value) {
        self.evaluate_deployments(sim_clock().now_millis());
        let Ok(num) = num_str.parse::<u32>() else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "BadRequestException",
                "Invalid DeploymentNumber",
            );
        };
        let Some(rec) = self
            .deployments
            .get(&(app_id.to_owned(), env_id.to_owned(), num))
        else {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Deployment not found",
            );
        };
        (StatusCode::OK, deployment_to_json(&rec))
    }

    fn list_deployments(&self, app_id: &str, env_id: &str) -> (StatusCode, Value) {
        self.evaluate_deployments(sim_clock().now_millis());
        let items: Vec<Value> = self
            .deployments
            .iter()
            .filter(|e| e.key().0 == app_id && e.key().1 == env_id)
            .map(|e| deployment_to_json(e.value()))
            .collect();
        (StatusCode::OK, json!({ "Items": items }))
    }

    fn stop_deployment(&self, app_id: &str, env_id: &str, num_str: &str) -> (StatusCode, Value) {
        let Ok(num) = num_str.parse::<u32>() else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "BadRequestException",
                "Invalid DeploymentNumber",
            );
        };
        let Some(mut rec) = self
            .deployments
            .get_mut(&(app_id.to_owned(), env_id.to_owned(), num))
        else {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Deployment not found",
            );
        };
        "ROLLED_BACK".clone_into(&mut rec.state);
        rec.completed_at_ms = Some(sim_clock().now_millis());
        let active_key = (
            rec.application_id.clone(),
            rec.environment_id.clone(),
            rec.profile_id.clone(),
        );
        if let Some(prev) = rec.previous_version {
            self.active_config.insert(active_key, prev);
        } else {
            self.active_config.remove(&active_key);
        }
        (StatusCode::OK, deployment_to_json(&rec))
    }

    fn start_configuration_session(&self, body: &Value) -> (StatusCode, Value) {
        let app_ident = body
            .get("ApplicationIdentifier")
            .and_then(Value::as_str)
            .unwrap_or("");
        let env_ident = body
            .get("EnvironmentIdentifier")
            .and_then(Value::as_str)
            .unwrap_or("");
        let prof_ident = body
            .get("ConfigurationProfileIdentifier")
            .and_then(Value::as_str)
            .unwrap_or("");

        let app_id = self
            .apps
            .iter()
            .find(|e| e.id == app_ident || e.name == app_ident)
            .map(|e| e.id.clone());
        let Some(app_id) = app_id else {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Application not found",
            );
        };
        let env_id = self
            .envs
            .iter()
            .find(|e| e.application_id == app_id && (e.id == env_ident || e.name == env_ident))
            .map(|e| e.id.clone());
        let Some(env_id) = env_id else {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Environment not found",
            );
        };
        let prof_id = self
            .profiles
            .iter()
            .find(|e| e.application_id == app_id && (e.id == prof_ident || e.name == prof_ident))
            .map(|e| e.id.clone());
        let Some(prof_id) = prof_id else {
            return err_json(
                StatusCode::NOT_FOUND,
                "ResourceNotFoundException",
                "Configuration profile not found",
            );
        };

        let token = format!("tok-{}", Uuid::new_v4().simple());
        self.sessions.insert(
            token.clone(),
            ConfigSession {
                application_id: app_id,
                environment_id: env_id,
                profile_id: prof_id,
                last_served_version: None,
            },
        );
        (
            StatusCode::CREATED,
            json!({ "InitialConfigurationToken": token }),
        )
    }

    fn get_latest_configuration(
        &self,
        query: &BTreeMap<String, String>,
    ) -> http::Response<GatewayBody> {
        self.evaluate_deployments(sim_clock().now_millis());
        let Some(token) = query.get("configuration_token") else {
            return json_resp(err_json(
                StatusCode::BAD_REQUEST,
                "BadRequestException",
                "configuration_token query parameter is required",
            ));
        };
        let Some((_, mut session)) = self.sessions.remove(token) else {
            return json_resp(err_json(
                StatusCode::BAD_REQUEST,
                "BadRequestException",
                "Invalid or expired configuration_token",
            ));
        };
        let active_ver = self
            .active_config
            .get(&(
                session.application_id.clone(),
                session.environment_id.clone(),
                session.profile_id.clone(),
            ))
            .map(|v| *v.value());

        let (payload, ct, version_label) = match active_ver {
            Some(ver) if session.last_served_version != Some(ver) => {
                session.last_served_version = Some(ver);
                if let Some(rec) = self.versions.get(&(
                    session.application_id.clone(),
                    session.profile_id.clone(),
                    ver,
                )) {
                    (
                        String::from_utf8_lossy(&rec.content).into_owned(),
                        rec.content_type.clone(),
                        Some(ver.to_string()),
                    )
                } else {
                    (String::new(), "application/octet-stream".to_owned(), None)
                }
            }
            _ => (String::new(), "application/octet-stream".to_owned(), None),
        };

        let next_token = format!("tok-{}", Uuid::new_v4().simple());
        self.sessions.insert(next_token.clone(), session);

        let mut resp = http::Response::new(gateway_body_from_string(payload));
        *resp.status_mut() = StatusCode::OK;
        if let Ok(v) = HeaderValue::from_str(&ct) {
            resp.headers_mut().insert(http::header::CONTENT_TYPE, v);
        }
        if let Ok(v) = HeaderValue::from_str(&next_token) {
            resp.headers_mut()
                .insert(HeaderName::from_static("next-poll-configuration-token"), v);
        }
        resp.headers_mut().insert(
            HeaderName::from_static("next-poll-interval-in-seconds"),
            HeaderValue::from_static("15"),
        );
        if let Some(vl) = version_label
            && let Ok(v) = HeaderValue::from_str(&vl)
        {
            resp.headers_mut()
                .insert(HeaderName::from_static("version-label"), v);
        }
        resp
    }
}

fn deployment_to_json(rec: &DeploymentRecord) -> Value {
    json!({
        "ApplicationId": rec.application_id,
        "EnvironmentId": rec.environment_id,
        "ConfigurationProfileId": rec.profile_id,
        "DeploymentStrategyId": rec.strategy_id,
        "DeploymentNumber": rec.deployment_number,
        "ConfigurationVersion": rec.configuration_version.to_string(),
        "State": rec.state,
        "PercentageComplete": rec.percentage_complete,
        "StartedAt": rec.started_at_ms / 1_000,
        "CompletedAt": rec.completed_at_ms.map(|ms| ms / 1_000),
    })
}

fn err_json(status: StatusCode, code: &str, msg: &str) -> (StatusCode, Value) {
    (status, json!({ "__type": code, "message": msg }))
}

fn json_resp((status, payload): (StatusCode, Value)) -> http::Response<GatewayBody> {
    let text = if status == StatusCode::NO_CONTENT {
        String::new()
    } else {
        serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned())
    };
    let mut resp = http::Response::new(gateway_body_from_string(text));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp
}

/// Gateway [`ServiceRouter`] adapter for AWS `AppConfig` & `AppConfigData` (`appconfig`).
pub(crate) struct AppConfigServiceRouter {
    provider: Arc<RustackAppConfig>,
}

impl AppConfigServiceRouter {
    pub(crate) fn new(provider: Arc<RustackAppConfig>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for AppConfigServiceRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::AppConfig
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        let p = req.uri().path();
        p == "/applications"
            || p.starts_with("/applications/")
            || p == "/deploymentstrategies"
            || p.starts_with("/deploymentstrategies/")
            || (p == "/sessions" && req.method() == Method::POST)
            || (p == "/configuration"
                && req.method() == Method::GET
                && req
                    .uri()
                    .query()
                    .is_some_and(|q| q.contains("configuration_token=")))
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        let method = req.method().clone();
        let path = req.uri().path().to_owned();
        let query: BTreeMap<String, String> = req
            .uri()
            .query()
            .map(|q| form_urlencoded::parse(q.as_bytes()).into_owned().collect())
            .unwrap_or_default();
        let content_type = req
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json")
            .to_owned();
        Box::pin(async move {
            let Ok(collected) = Limited::new(req.into_body(), MAX_APPCONFIG_BODY_BYTES)
                .collect()
                .await
            else {
                return Ok(json_resp(err_json(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "PayloadTooLargeException",
                    "request body too large",
                )));
            };
            let raw = collected.to_bytes();
            Ok(provider.handle_request(&method, &path, &query, &content_type, &raw))
        })
    }
}
