//! Pure-Rust Amazon Cognito Identity Pools (`cognito-identity`) AWS JSON 1.1
//! provider bridging `cognito-idp` RS256 JWTs to temporary AWS STS credentials.
//!
//! Supported operations (`X-Amz-Target: AWSCognitoIdentityService.*`):
//! - `CreateIdentityPool`
//! - `DescribeIdentityPool`
//! - `ListIdentityPools`
//! - `UpdateIdentityPool`
//! - `DeleteIdentityPool`
//! - `SetIdentityPoolRoles`
//! - `GetIdentityPoolRoles`
//! - `GetId`
//! - `GetOpenIdToken`
//! - `GetCredentialsForIdentity`

use std::{collections::HashMap, convert::Infallible, future::Future, pin::Pin, sync::Arc};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use dashmap::DashMap;
use http::{StatusCode, header::AUTHORIZATION};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use rustack_core::{ServiceId, clock::global as sim_clock};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    service::{GatewayBody, ServiceRouter, gateway_body_from_string},
    services::cognito::RustackCognito,
};

const MAX_COG_IDENTITY_BODY_BYTES: usize = 1024 * 1024;
const TARGET_PREFIX: &str = "AWSCognitoIdentityService.";

#[derive(Debug, Clone)]
struct IdentityPoolRecord {
    id: String,
    name: String,
    allow_unauthenticated: bool,
    developer_provider_name: Option<String>,
    cognito_providers: Vec<Value>,
    roles: HashMap<String, String>,
}

#[derive(Debug, Clone)]
struct IdentityRecord {
    pool_id: String,
    subject: Option<String>,
}

/// In-memory hot snapshot of Cognito Identity Pools and federated identities.
#[derive(Debug, Clone)]
pub(crate) struct CognitoIdentitySnapshot {
    pools: Vec<(String, IdentityPoolRecord)>,
    identities: Vec<(String, IdentityRecord)>,
    subject_to_identity: Vec<((String, String), String)>,
}

/// Pure-Rust Amazon Cognito Identity Pools provider.
#[derive(Debug)]
pub(crate) struct RustackCognitoIdentity {
    region: String,
    cognito_idp: Option<Arc<RustackCognito>>,
    pools: DashMap<String, IdentityPoolRecord>,
    identities: DashMap<String, IdentityRecord>,
    subject_to_identity: DashMap<(String, String), String>,
}

impl RustackCognitoIdentity {
    pub(crate) fn new(region: String, cognito_idp: Option<Arc<RustackCognito>>) -> Self {
        Self {
            region,
            cognito_idp,
            pools: DashMap::new(),
            identities: DashMap::new(),
            subject_to_identity: DashMap::new(),
        }
    }

    /// Clear all identity pools and federated identities.
    pub(crate) fn reset(&self) {
        self.pools.clear();
        self.identities.clear();
        self.subject_to_identity.clear();
    }

    /// Export an in-memory hot snapshot of all identity pools and identities.
    #[must_use]
    pub(crate) fn export_snapshot(&self) -> CognitoIdentitySnapshot {
        CognitoIdentitySnapshot {
            pools: self
                .pools
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            identities: self
                .identities
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            subject_to_identity: self
                .subject_to_identity
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
        }
    }

    /// Restore identity pools and identities from a hot snapshot.
    pub(crate) fn import_snapshot(&self, snapshot: CognitoIdentitySnapshot) {
        self.pools.clear();
        self.identities.clear();
        self.subject_to_identity.clear();
        for (k, v) in snapshot.pools {
            self.pools.insert(k, v);
        }
        for (k, v) in snapshot.identities {
            self.identities.insert(k, v);
        }
        for (k, v) in snapshot.subject_to_identity {
            self.subject_to_identity.insert(k, v);
        }
    }

    /// Telemetry summary for `/_rustack/admin/stats`.
    #[must_use]
    pub(crate) fn stats_summary(&self) -> Value {
        json!({
            "identityPools": self.pools.len(),
            "identities": self.identities.len(),
        })
    }

    fn verify_logins(
        &self,
        pool: &IdentityPoolRecord,
        logins: Option<&serde_json::Map<String, Value>>,
    ) -> Result<Option<String>, (StatusCode, &'static str, String)> {
        let Some(map) = logins.filter(|m| !m.is_empty()) else {
            if !pool.allow_unauthenticated {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "NotAuthorizedException",
                    "Unauthenticated access is not supported for this identity pool.".to_owned(),
                ));
            }
            return Ok(None);
        };
        for (provider, token_val) in map {
            let Some(token) = token_val.as_str() else {
                continue;
            };
            if provider.contains("cognito-idp") || token.split('.').count() == 3 {
                if let Some(ref idp) = self.cognito_idp {
                    let claims = idp.verify_rs256_jwt(token).map_err(|err| {
                        (
                            StatusCode::BAD_REQUEST,
                            "NotAuthorizedException",
                            format!("Invalid login token for provider '{provider}': {err}"),
                        )
                    })?;
                    let sub = claims
                        .get("sub")
                        .and_then(Value::as_str)
                        .unwrap_or("authenticated")
                        .to_owned();
                    return Ok(Some(format!("{provider}:{sub}")));
                }
            }
            return Ok(Some(format!("{provider}:{token}")));
        }
        Ok(None)
    }

    fn pool_to_json(pool: &IdentityPoolRecord) -> Value {
        let mut out = json!({
            "IdentityPoolId": pool.id,
            "IdentityPoolName": pool.name,
            "AllowUnauthenticatedIdentities": pool.allow_unauthenticated,
            "CognitoIdentityProviders": pool.cognito_providers,
        });
        if let Some(ref dev) = pool.developer_provider_name {
            out["DeveloperProviderName"] = Value::String(dev.clone());
        }
        out
    }

    #[allow(clippy::too_many_lines)]
    fn dispatch(
        &self,
        op: &str,
        body: &Value,
    ) -> Result<Value, (StatusCode, &'static str, String)> {
        match op {
            "CreateIdentityPool" => {
                let name = body
                    .get("IdentityPoolName")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        (
                            StatusCode::BAD_REQUEST,
                            "InvalidParameterException",
                            "IdentityPoolName is required".to_owned(),
                        )
                    })?;
                let allow_unauth = body
                    .get("AllowUnauthenticatedIdentities")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let dev_provider = body
                    .get("DeveloperProviderName")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let cognito_providers = body
                    .get("CognitoIdentityProviders")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let id = format!("{}:{}", self.region, Uuid::new_v4());
                let rec = IdentityPoolRecord {
                    id: id.clone(),
                    name: name.to_owned(),
                    allow_unauthenticated: allow_unauth,
                    developer_provider_name: dev_provider,
                    cognito_providers,
                    roles: HashMap::new(),
                };
                let out = Self::pool_to_json(&rec);
                self.pools.insert(id, rec);
                Ok(out)
            }
            "DescribeIdentityPool" => {
                let id = body
                    .get("IdentityPoolId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let pool = self.pools.get(id).ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "ResourceNotFoundException",
                        format!("IdentityPool '{id}' not found"),
                    )
                })?;
                Ok(Self::pool_to_json(&pool))
            }
            "ListIdentityPools" => {
                let max = body
                    .get("MaxResults")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(60);
                let list: Vec<Value> = self
                    .pools
                    .iter()
                    .take(max)
                    .map(|p| {
                        json!({
                            "IdentityPoolId": p.id,
                            "IdentityPoolName": p.name,
                        })
                    })
                    .collect();
                Ok(json!({ "IdentityPools": list }))
            }
            "UpdateIdentityPool" => {
                let id = body
                    .get("IdentityPoolId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut pool = self.pools.get_mut(id).ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "ResourceNotFoundException",
                        format!("IdentityPool '{id}' not found"),
                    )
                })?;
                if let Some(n) = body.get("IdentityPoolName").and_then(Value::as_str) {
                    n.clone_into(&mut pool.name);
                }
                if let Some(a) = body
                    .get("AllowUnauthenticatedIdentities")
                    .and_then(Value::as_bool)
                {
                    pool.allow_unauthenticated = a;
                }
                if let Some(arr) = body
                    .get("CognitoIdentityProviders")
                    .and_then(Value::as_array)
                {
                    pool.cognito_providers.clone_from(arr);
                }
                Ok(Self::pool_to_json(&pool))
            }
            "DeleteIdentityPool" => {
                let id = body
                    .get("IdentityPoolId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if self.pools.remove(id).is_none() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "ResourceNotFoundException",
                        format!("IdentityPool '{id}' not found"),
                    ));
                }
                Ok(json!({}))
            }
            "SetIdentityPoolRoles" => {
                let id = body
                    .get("IdentityPoolId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut pool = self.pools.get_mut(id).ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "ResourceNotFoundException",
                        format!("IdentityPool '{id}' not found"),
                    )
                })?;
                if let Some(obj) = body.get("Roles").and_then(Value::as_object) {
                    pool.roles.clear();
                    for (k, v) in obj {
                        if let Some(s) = v.as_str() {
                            pool.roles.insert(k.clone(), s.to_owned());
                        }
                    }
                }
                Ok(json!({}))
            }
            "GetIdentityPoolRoles" => {
                let id = body
                    .get("IdentityPoolId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let pool = self.pools.get(id).ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "ResourceNotFoundException",
                        format!("IdentityPool '{id}' not found"),
                    )
                })?;
                Ok(json!({
                    "IdentityPoolId": pool.id,
                    "Roles": pool.roles,
                }))
            }
            "GetId" => {
                let pool_id = body
                    .get("IdentityPoolId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let pool = self.pools.get(pool_id).ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "ResourceNotFoundException",
                        format!("IdentityPool '{pool_id}' not found"),
                    )
                })?;
                let subject =
                    self.verify_logins(&pool, body.get("Logins").and_then(Value::as_object))?;
                if let Some(ref subj) = subject
                    && let Some(existing) = self
                        .subject_to_identity
                        .get(&(pool_id.to_owned(), subj.clone()))
                {
                    return Ok(json!({ "IdentityId": existing.value() }));
                }
                let identity_id = format!("{}:{}", self.region, Uuid::new_v4());
                if let Some(ref subj) = subject {
                    self.subject_to_identity
                        .insert((pool_id.to_owned(), subj.clone()), identity_id.clone());
                }
                self.identities.insert(
                    identity_id.clone(),
                    IdentityRecord {
                        pool_id: pool_id.to_owned(),
                        subject,
                    },
                );
                Ok(json!({ "IdentityId": identity_id }))
            }
            "GetOpenIdToken" => {
                let identity_id = body.get("IdentityId").and_then(Value::as_str).unwrap_or("");
                let ident = self.identities.get(identity_id).ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "ResourceNotFoundException",
                        format!("Identity '{identity_id}' not found"),
                    )
                })?;
                let pool = self.pools.get(&ident.pool_id).ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "ResourceNotFoundException",
                        format!("IdentityPool '{}' not found", ident.pool_id),
                    )
                })?;
                let _ = self.verify_logins(&pool, body.get("Logins").and_then(Value::as_object))?;
                let now = sim_clock().now_secs();
                let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
                let payload = URL_SAFE_NO_PAD.encode(
                    json!({
                        "sub": identity_id,
                        "aud": ident.pool_id,
                        "iss": "https://cognito-identity.amazonaws.com",
                        "iat": now,
                        "exp": now + 3600,
                    })
                    .to_string(),
                );
                let sig = URL_SAFE_NO_PAD.encode(Uuid::new_v4().as_bytes());
                Ok(json!({
                    "IdentityId": identity_id,
                    "Token": format!("{header}.{payload}.{sig}"),
                }))
            }
            "GetCredentialsForIdentity" => {
                let identity_id = body.get("IdentityId").and_then(Value::as_str).unwrap_or("");
                let ident = self.identities.get(identity_id).ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "ResourceNotFoundException",
                        format!("Identity '{identity_id}' not found"),
                    )
                })?;
                let pool = self.pools.get(&ident.pool_id).ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "ResourceNotFoundException",
                        format!("IdentityPool '{}' not found", ident.pool_id),
                    )
                })?;
                let verified_sub =
                    self.verify_logins(&pool, body.get("Logins").and_then(Value::as_object))?;
                let is_auth = verified_sub.is_some() || ident.subject.is_some();
                let role_key = if is_auth {
                    "authenticated"
                } else {
                    "unauthenticated"
                };
                let role_arn = body
                    .get("CustomRoleArn")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| pool.roles.get(role_key).cloned())
                    .unwrap_or_else(|| {
                        format!("arn:aws:iam::000000000000:role/Cognito_{role_key}_DefaultRole")
                    });
                let now = sim_clock().now_secs();
                let exp = now + 3600;
                let suffix = Uuid::new_v4().simple().to_string().to_uppercase();
                let access_key = format!("ASIA{}", &suffix[..16]);
                let secret_key = format!("rustack-secret-{}", Uuid::new_v4().simple());
                let session_token = URL_SAFE_NO_PAD.encode(
                    json!({
                        "identityId": identity_id,
                        "roleArn": role_arn,
                        "exp": exp,
                    })
                    .to_string(),
                );
                Ok(json!({
                    "IdentityId": identity_id,
                    "Credentials": {
                        "AccessKeyId": access_key,
                        "SecretKey": secret_key,
                        "SessionToken": session_token,
                        "Expiration": exp,
                    }
                }))
            }
            other => Err((
                StatusCode::BAD_REQUEST,
                "InvalidAction",
                format!("Unsupported Cognito Identity operation: {other}"),
            )),
        }
    }
}

fn json_http_response(status: StatusCode, body: &Value) -> http::Response<GatewayBody> {
    let mut resp = http::Response::new(gateway_body_from_string(body.to_string()));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/x-amz-json-1.1"),
    );
    resp
}

/// Gateway [`ServiceRouter`] adapter for Amazon Cognito Identity Pools.
pub(crate) struct CognitoIdentityServiceRouter {
    provider: Arc<RustackCognitoIdentity>,
}

impl CognitoIdentityServiceRouter {
    pub(crate) fn new(provider: Arc<RustackCognitoIdentity>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for CognitoIdentityServiceRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::CognitoIdentity
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        if let Some(target) = req
            .headers()
            .get("x-amz-target")
            .and_then(|v| v.to_str().ok())
            && target.starts_with(TARGET_PREFIX)
        {
            return true;
        }
        req.headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|auth| auth.contains("/cognito-identity/aws4_request"))
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let op = req
                .headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .and_then(|t| t.strip_prefix(TARGET_PREFIX))
                .unwrap_or("")
                .to_owned();
            let body_bytes = match Limited::new(req.into_body(), MAX_COG_IDENTITY_BODY_BYTES)
                .collect()
                .await
            {
                Ok(c) => c.to_bytes(),
                Err(_) => {
                    return Ok(json_http_response(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        &json!({
                            "__type": "InvalidParameterException",
                            "message": "Request body exceeds limit",
                        }),
                    ));
                }
            };
            let body: Value = if body_bytes.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(err) => {
                        return Ok(json_http_response(
                            StatusCode::BAD_REQUEST,
                            &json!({
                                "__type": "SerializationException",
                                "message": format!("Invalid JSON body: {err}"),
                            }),
                        ));
                    }
                }
            };
            match provider.dispatch(&op, &body) {
                Ok(out) => Ok(json_http_response(StatusCode::OK, &out)),
                Err((status, code, msg)) => Ok(json_http_response(
                    status,
                    &json!({ "__type": code, "message": msg }),
                )),
            }
        })
    }
}
