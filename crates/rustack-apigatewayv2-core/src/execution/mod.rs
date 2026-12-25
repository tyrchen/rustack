//! API Gateway v2 execution engine.
//!
//! Handles routing incoming API requests to the appropriate backend integration
//! (Lambda proxy, HTTP proxy, or mock) and constructing the response.

pub mod cors;
pub mod event;
pub mod http_proxy;
pub mod lambda_proxy;
pub mod mock_integration;
pub mod router;

use bytes::Bytes;
use rustack_apigatewayv2_model::types::{AuthorizerType, IntegrationType, ProtocolType};

use crate::{
    error::ApiGatewayV2ServiceError,
    provider::{RustackApiGatewayV2, WebSocketConnection},
    storage::{ApiRecord, AuthorizerRecord, RouteRecord},
};

/// Target for an API execution request.
#[derive(Debug)]
pub struct ExecutionTarget {
    /// The API ID.
    pub api_id: String,
    /// The stage name.
    pub stage_name: String,
    /// The remaining path after stage.
    pub path: String,
}

/// Parse an execution path into API ID, stage name, and remaining path.
///
/// Expected format: `/{api_id}/{stage_name}/{remaining_path}`
///
/// # Errors
///
/// Returns `BadRequest` if the path format is invalid.
pub fn parse_execution_path(path: &str) -> Result<ExecutionTarget, ApiGatewayV2ServiceError> {
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let mut parts = trimmed.splitn(3, '/');

    let api_id = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiGatewayV2ServiceError::BadRequest("Missing API ID in execution path".to_owned())
        })?
        .to_owned();

    let stage_name = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiGatewayV2ServiceError::BadRequest("Missing stage name in execution path".to_owned())
        })?
        .to_owned();

    let remaining_path = parts
        .next()
        .map_or_else(|| "/".to_owned(), |p| format!("/{p}"));

    Ok(ExecutionTarget {
        api_id,
        stage_name,
        path: remaining_path,
    })
}

/// Handle an API execution request (HTTP APIs with live JWT/Lambda Authorizers
/// and WebSocket APIs with `$connect`/`$disconnect`/`$default` + `@connections`).
#[allow(clippy::too_many_lines)]
pub async fn handle_execution(
    provider: &RustackApiGatewayV2,
    api_id: &str,
    stage_name: &str,
    method: &http::Method,
    path: &str,
    headers: &http::HeaderMap,
    body: &[u8],
) -> Result<http::Response<Bytes>, ApiGatewayV2ServiceError> {
    let (clean_path, raw_query) = match path.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path, None),
    };

    // WebSocket Management API: POST/GET/DELETE /{api_id}/{stage}/@connections/{connectionId}
    if let Some(conn_id) = clean_path.strip_prefix("/@connections/")
        && !conn_id.is_empty()
    {
        return Ok(handle_ws_management_api(provider, method, conn_id, body));
    }

    let (api_clone, stage_variables) = {
        let api = provider.store().apis.get(api_id).ok_or_else(|| {
            ApiGatewayV2ServiceError::NotFound(format!("Unable to find Api with id '{api_id}'"))
        })?;
        let stage = api.stages.get(stage_name).ok_or_else(|| {
            ApiGatewayV2ServiceError::NotFound(format!(
                "Unable to find Stage with name '{stage_name}'"
            ))
        })?;
        (api.clone(), stage.stage_variables.clone())
    };

    // Check for CORS preflight before authorization (AWS HTTP API spec).
    if method == http::Method::OPTIONS
        && let Some(cors_config) = &api_clone.cors_configuration
    {
        return Ok(cors::build_cors_preflight_response(cors_config));
    }

    // WebSocket API routing ($connect / $disconnect / $default / custom action)
    if api_clone.protocol_type == ProtocolType::Websocket {
        return handle_websocket_execution(
            provider,
            &api_clone,
            api_id,
            stage_name,
            &stage_variables,
            method,
            clean_path,
            headers,
            body,
        )
        .await;
    }

    // Route the HTTP request
    let route_key = format!("{method} {clean_path}");
    let (route, path_params) = router::match_route(&api_clone.routes, method, clean_path)
        .ok_or_else(|| {
            ApiGatewayV2ServiceError::NotFound(format!("No route matches '{route_key}'"))
        })?;

    // Evaluate configured JWT or Lambda Authorizer on the matched route.
    let authorizer_ctx = match evaluate_route_authorizer(
        provider, &api_clone, route, api_id, stage_name, method, clean_path, headers,
    )
    .await
    {
        Ok(ctx) => ctx,
        Err(resp) => return Ok(*resp),
    };

    let integration_id = route
        .target
        .as_ref()
        .and_then(|t| t.strip_prefix("integrations/"))
        .ok_or_else(|| {
            ApiGatewayV2ServiceError::Internal("Route has no integration target".to_owned())
        })?;

    let integration = api_clone.integrations.get(integration_id).ok_or_else(|| {
        ApiGatewayV2ServiceError::NotFound(format!(
            "Unable to find Integration with id '{integration_id}'"
        ))
    })?;

    let mut resp = match integration.integration_type {
        IntegrationType::AwsProxy => {
            lambda_proxy::handle_lambda_proxy(
                provider,
                api_id,
                stage_name,
                &route.route_key,
                method.as_str(),
                clean_path,
                raw_query,
                &path_params,
                &stage_variables,
                authorizer_ctx,
                None,
                None,
                integration,
                headers,
                body,
            )
            .await?
        }
        IntegrationType::HttpProxy | IntegrationType::Http => {
            http_proxy::handle_http_proxy(provider, integration, method, clean_path, headers, body)
                .await?
        }
        IntegrationType::Mock => mock_integration::handle_mock(integration)?,
        IntegrationType::Aws => {
            return Err(ApiGatewayV2ServiceError::Internal(
                "AWS integration type is not supported in local emulation".to_owned(),
            ));
        }
    };

    if let Some(cors_config) = &api_clone.cors_configuration {
        let origin = headers
            .get(http::header::ORIGIN)
            .and_then(|v| v.to_str().ok());
        cors::add_cors_headers_for_origin(&mut resp, cors_config, origin);
    }

    Ok(resp)
}

fn json_status(status: http::StatusCode, body: &serde_json::Value) -> http::Response<Bytes> {
    http::Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Bytes::from(body.to_string()))
        .unwrap_or_else(|_| http::Response::new(Bytes::new()))
}

fn handle_ws_management_api(
    provider: &RustackApiGatewayV2,
    method: &http::Method,
    connection_id: &str,
    body: &[u8],
) -> http::Response<Bytes> {
    let now = rustack_core::clock::global()
        .now_utc()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    match *method {
        http::Method::POST => {
            let Some(mut conn) = provider.ws_connections().get_mut(connection_id) else {
                return json_status(
                    http::StatusCode::GONE,
                    &serde_json::json!({"message": "GoneException: connection does not exist"}),
                );
            };
            conn.last_active_at = now;
            conn.messages
                .push(String::from_utf8_lossy(body).into_owned());
            http::Response::builder()
                .status(http::StatusCode::OK)
                .body(Bytes::new())
                .unwrap_or_else(|_| http::Response::new(Bytes::new()))
        }
        http::Method::GET => {
            let Some(conn) = provider.ws_connections().get(connection_id) else {
                return json_status(
                    http::StatusCode::GONE,
                    &serde_json::json!({"message": "GoneException: connection does not exist"}),
                );
            };
            json_status(
                http::StatusCode::OK,
                &serde_json::json!({
                    "connectedAt": conn.connected_at,
                    "lastActiveAt": conn.last_active_at,
                    "identity": {"sourceIp": "127.0.0.1"},
                    "messages": conn.messages,
                }),
            )
        }
        http::Method::DELETE => {
            if provider.ws_connections().remove(connection_id).is_none() {
                return json_status(
                    http::StatusCode::GONE,
                    &serde_json::json!({"message": "GoneException: connection does not exist"}),
                );
            }
            http::Response::builder()
                .status(http::StatusCode::NO_CONTENT)
                .body(Bytes::new())
                .unwrap_or_else(|_| http::Response::new(Bytes::new()))
        }
        _ => json_status(
            http::StatusCode::METHOD_NOT_ALLOWED,
            &serde_json::json!({"message": "Unsupported method on @connections"}),
        ),
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn handle_websocket_execution(
    provider: &RustackApiGatewayV2,
    api: &ApiRecord,
    api_id: &str,
    stage_name: &str,
    stage_variables: &std::collections::HashMap<String, String>,
    method: &http::Method,
    path: &str,
    headers: &http::HeaderMap,
    body: &[u8],
) -> Result<http::Response<Bytes>, ApiGatewayV2ServiceError> {
    let ws_event = headers
        .get("x-rustack-ws-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("message");
    let now = rustack_core::clock::global()
        .now_utc()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();

    let (conn_id, event_type, route_key) = match ws_event {
        "connect" => {
            let cid = headers
                .get("x-rustack-connection-id")
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty())
                .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
            provider.ws_connections().insert(
                cid.clone(),
                WebSocketConnection {
                    connection_id: cid.clone(),
                    api_id: api_id.to_owned(),
                    stage_name: stage_name.to_owned(),
                    connected_at: now.clone(),
                    last_active_at: now,
                    messages: Vec::new(),
                },
            );
            (cid, "CONNECT", "$connect".to_owned())
        }
        "disconnect" => {
            let cid = headers
                .get("x-rustack-connection-id")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            provider.ws_connections().remove(&cid);
            (cid, "DISCONNECT", "$disconnect".to_owned())
        }
        _ => {
            let cid = headers
                .get("x-rustack-connection-id")
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty())
                .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
            let selected = serde_json::from_slice::<serde_json::Value>(body)
                .ok()
                .and_then(|v| {
                    v.get("action")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "$default".to_owned());
            (cid, "MESSAGE", selected)
        }
    };

    let route = api
        .routes
        .values()
        .find(|r| r.route_key == route_key)
        .or_else(|| api.routes.values().find(|r| r.route_key == "$default"));

    let Some(route) = route else {
        return Ok(json_status(
            http::StatusCode::OK,
            &serde_json::json!({
                "connectionId": conn_id,
                "eventType": event_type,
                "routeKey": route_key,
            }),
        ));
    };

    let Some(integration_id) = route
        .target
        .as_ref()
        .and_then(|t| t.strip_prefix("integrations/"))
    else {
        return Ok(json_status(
            http::StatusCode::OK,
            &serde_json::json!({"connectionId": conn_id}),
        ));
    };
    let Some(integration) = api.integrations.get(integration_id) else {
        return Ok(json_status(
            http::StatusCode::OK,
            &serde_json::json!({"connectionId": conn_id}),
        ));
    };

    let mut resp = match integration.integration_type {
        IntegrationType::AwsProxy => {
            lambda_proxy::handle_lambda_proxy(
                provider,
                api_id,
                stage_name,
                &route.route_key,
                method.as_str(),
                path,
                None,
                &std::collections::HashMap::new(),
                stage_variables,
                None,
                Some(&conn_id),
                Some(event_type),
                integration,
                headers,
                body,
            )
            .await?
        }
        IntegrationType::HttpProxy | IntegrationType::Http => {
            http_proxy::handle_http_proxy(provider, integration, method, path, headers, body)
                .await?
        }
        IntegrationType::Mock => mock_integration::handle_mock(integration)?,
        IntegrationType::Aws => json_status(
            http::StatusCode::OK,
            &serde_json::json!({"connectionId": conn_id}),
        ),
    };
    if let Ok(val) = http::HeaderValue::from_str(&conn_id) {
        resp.headers_mut().insert("x-rustack-connection-id", val);
    }
    Ok(resp)
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_route_authorizer(
    provider: &RustackApiGatewayV2,
    api: &ApiRecord,
    route: &RouteRecord,
    api_id: &str,
    stage_name: &str,
    method: &http::Method,
    path: &str,
    headers: &http::HeaderMap,
) -> Result<Option<serde_json::Value>, Box<http::Response<Bytes>>> {
    let Some(ref auth_id) = route.authorizer_id else {
        return Ok(None);
    };
    let Some(authorizer) = api.authorizers.get(auth_id) else {
        return Err(Box::new(json_status(
            http::StatusCode::UNAUTHORIZED,
            &serde_json::json!({"message": "Authorizer not found"}),
        )));
    };
    match authorizer.authorizer_type {
        AuthorizerType::Jwt => evaluate_jwt_authorizer(provider, authorizer, route, headers),
        AuthorizerType::Request => {
            evaluate_lambda_authorizer(
                provider, authorizer, route, api_id, stage_name, method, path, headers,
            )
            .await
        }
    }
}

fn extract_identity_token(
    authorizer: &AuthorizerRecord,
    headers: &http::HeaderMap,
) -> Option<String> {
    let source = authorizer
        .identity_source
        .first()
        .map_or("$request.header.Authorization", String::as_str);
    let header_name = source
        .strip_prefix("$request.header.")
        .unwrap_or("Authorization")
        .to_ascii_lowercase();
    let raw = headers.get(&header_name)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    Some(
        raw.strip_prefix("Bearer ")
            .or_else(|| raw.strip_prefix("bearer "))
            .unwrap_or(raw)
            .trim()
            .to_owned(),
    )
}

fn decode_jwt_payload_unverified(token: &str) -> Result<serde_json::Value, String> {
    use base64::Engine;
    let mut parts = token.split('.');
    let _header = parts.next().ok_or("missing JWT header")?;
    let payload_b64 = parts.next().ok_or("missing JWT payload")?;
    let _sig = parts.next().ok_or("missing JWT signature")?;
    if parts.next().is_some() {
        return Err("JWT has more than 3 segments".to_owned());
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .map_err(|e| format!("invalid base64url JWT payload: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("invalid JWT JSON claims: {e}"))
}

fn evaluate_jwt_authorizer(
    provider: &RustackApiGatewayV2,
    authorizer: &AuthorizerRecord,
    route: &RouteRecord,
    headers: &http::HeaderMap,
) -> Result<Option<serde_json::Value>, Box<http::Response<Bytes>>> {
    let Some(token) = extract_identity_token(authorizer, headers) else {
        return Err(Box::new(json_status(
            http::StatusCode::UNAUTHORIZED,
            &serde_json::json!({"message": "Unauthorized"}),
        )));
    };

    // If a cryptographic verifier (e.g., Cognito RS256) is attached, verify signature first.
    let claims = if let Some(verifier) = provider.jwt_verifier() {
        match verifier.verify_jwt(&token) {
            Ok(c) => c,
            Err(reason) => {
                return Err(Box::new(json_status(
                    http::StatusCode::UNAUTHORIZED,
                    &serde_json::json!({"message": format!("Unauthorized: {reason}")}),
                )));
            }
        }
    } else {
        match decode_jwt_payload_unverified(&token) {
            Ok(c) => c,
            Err(reason) => {
                return Err(Box::new(json_status(
                    http::StatusCode::UNAUTHORIZED,
                    &serde_json::json!({"message": format!("Unauthorized: {reason}")}),
                )));
            }
        }
    };

    // Validate exp against SimClock.
    let now_secs = rustack_core::clock::global().now_secs();
    if let Some(exp) = claims.get("exp").and_then(serde_json::Value::as_i64)
        && exp <= now_secs
    {
        return Err(Box::new(json_status(
            http::StatusCode::UNAUTHORIZED,
            &serde_json::json!({"message": "Unauthorized: token expired"}),
        )));
    }

    if let Some(ref jwt_cfg) = authorizer.jwt_configuration {
        if let Some(ref expected_iss) = jwt_cfg.issuer {
            let actual_iss = claims.get("iss").and_then(serde_json::Value::as_str);
            if actual_iss != Some(expected_iss.as_str()) {
                return Err(Box::new(json_status(
                    http::StatusCode::UNAUTHORIZED,
                    &serde_json::json!({"message": "Unauthorized: issuer mismatch"}),
                )));
            }
        }
        if !jwt_cfg.audience.is_empty() {
            let aud_matches = match claims.get("aud").or_else(|| claims.get("client_id")) {
                Some(serde_json::Value::String(s)) => jwt_cfg.audience.iter().any(|a| a == s),
                Some(serde_json::Value::Array(arr)) => arr
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|s| jwt_cfg.audience.iter().any(|a| a == s)),
                _ => false,
            };
            if !aud_matches {
                return Err(Box::new(json_status(
                    http::StatusCode::UNAUTHORIZED,
                    &serde_json::json!({"message": "Unauthorized: audience mismatch"}),
                )));
            }
        }
    }

    let scopes: Vec<String> = claims
        .get("scope")
        .and_then(serde_json::Value::as_str)
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();
    if !route.authorization_scopes.is_empty()
        && !route
            .authorization_scopes
            .iter()
            .any(|req| scopes.iter().any(|have| have == req))
    {
        return Err(Box::new(json_status(
            http::StatusCode::FORBIDDEN,
            &serde_json::json!({"message": "Forbidden: insufficient scope"}),
        )));
    }

    Ok(Some(serde_json::json!({
        "jwt": {
            "claims": claims,
            "scopes": scopes,
        }
    })))
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_lambda_authorizer(
    provider: &RustackApiGatewayV2,
    authorizer: &AuthorizerRecord,
    route: &RouteRecord,
    api_id: &str,
    stage_name: &str,
    method: &http::Method,
    path: &str,
    headers: &http::HeaderMap,
) -> Result<Option<serde_json::Value>, Box<http::Response<Bytes>>> {
    let Some(ref uri) = authorizer.authorizer_uri else {
        return Err(Box::new(json_status(
            http::StatusCode::INTERNAL_SERVER_ERROR,
            &serde_json::json!({"message": "Lambda authorizer missing authorizerUri"}),
        )));
    };
    let function_name = uri.find(":function:").map_or(uri.as_str(), |idx| {
        let after = &uri[idx + ":function:".len()..];
        after
            .split('/')
            .next()
            .unwrap_or(after)
            .split(':')
            .next()
            .unwrap_or(after)
    });

    let identity_sources: Vec<String> = extract_identity_token(authorizer, headers)
        .into_iter()
        .collect();
    if identity_sources.is_empty() && !authorizer.identity_source.is_empty() {
        return Err(Box::new(json_status(
            http::StatusCode::UNAUTHORIZED,
            &serde_json::json!({"message": "Unauthorized"}),
        )));
    }
    let header_map: std::collections::HashMap<String, String> = headers
        .iter()
        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
        .collect();
    let payload = serde_json::json!({
        "version": authorizer.authorizer_payload_format_version.as_deref().unwrap_or("2.0"),
        "type": "REQUEST",
        "routeArn": format!("arn:aws:execute-api:{}:{}:{api_id}/{stage_name}/{method}{path}", provider.config().default_region, provider.config().account_id),
        "identitySource": identity_sources,
        "routeKey": route.route_key,
        "rawPath": path,
        "headers": header_map,
    });
    let invoke_url = format!(
        "http://{}:{}/2015-03-31/functions/{function_name}/invocations",
        provider.config().host,
        provider.config().port,
    );
    let resp = provider
        .http_client()
        .post(&invoke_url)
        .header("content-type", "application/json")
        .body(payload.to_string())
        .send()
        .await
        .map_err(|e| {
            Box::new(json_status(
                http::StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({"message": format!("Authorizer invocation failed: {e}")}),
            ))
        })?;
    let bytes = resp.bytes().await.unwrap_or_default();
    let val: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();

    // Support both v2.0 simple responses (`isAuthorized`) and v1.0 IAM policy documents.
    let is_allowed =
        if let Some(flag) = val.get("isAuthorized").and_then(serde_json::Value::as_bool) {
            flag
        } else if let Some(stmts) = val
            .get("policyDocument")
            .and_then(|d| d.get("Statement"))
            .and_then(serde_json::Value::as_array)
        {
            let has_deny = stmts.iter().any(|s| {
                s.get("Effect")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|e| e.eq_ignore_ascii_case("Deny"))
            });
            let has_allow = stmts.iter().any(|s| {
                s.get("Effect")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|e| e.eq_ignore_ascii_case("Allow"))
            });
            has_allow && !has_deny
        } else {
            false
        };

    if !is_allowed {
        return Err(Box::new(json_status(
            http::StatusCode::FORBIDDEN,
            &serde_json::json!({"message": "Forbidden"}),
        )));
    }

    let ctx = val
        .get("context")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    Ok(Some(serde_json::json!({ "lambda": ctx })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_parse_execution_path() {
        let target = parse_execution_path("/abc123/prod/items/42").expect("should parse");
        assert_eq!(target.api_id, "abc123");
        assert_eq!(target.stage_name, "prod");
        assert_eq!(target.path, "/items/42");
    }

    #[test]
    fn test_should_parse_execution_path_without_trailing_path() {
        let target = parse_execution_path("/abc123/prod").expect("should parse");
        assert_eq!(target.api_id, "abc123");
        assert_eq!(target.stage_name, "prod");
        assert_eq!(target.path, "/");
    }

    #[test]
    fn test_should_fail_on_missing_api_id() {
        let result = parse_execution_path("/");
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_should_manage_websocket_connections_via_at_connections_api() {
        let provider = RustackApiGatewayV2::new(crate::config::ApiGatewayV2Config::default())
            .expect("provider");
        let api_id = "ws12345678";
        let conn_id = "conn-abc";
        provider.ws_connections().insert(
            conn_id.to_owned(),
            WebSocketConnection {
                connection_id: conn_id.to_owned(),
                api_id: api_id.to_owned(),
                stage_name: "prod".to_owned(),
                connected_at: "2026-01-01T00:00:00Z".to_owned(),
                last_active_at: "2026-01-01T00:00:00Z".to_owned(),
                messages: Vec::new(),
            },
        );
        let post_resp = handle_execution(
            &provider,
            api_id,
            "prod",
            &http::Method::POST,
            "/@connections/conn-abc",
            &http::HeaderMap::new(),
            b"{\"hello\":\"ws\"}",
        )
        .await
        .unwrap();
        assert_eq!(post_resp.status(), http::StatusCode::OK);

        let get_resp = handle_execution(
            &provider,
            api_id,
            "prod",
            &http::Method::GET,
            "/@connections/conn-abc",
            &http::HeaderMap::new(),
            b"",
        )
        .await
        .unwrap();
        assert_eq!(get_resp.status(), http::StatusCode::OK);
        let info: serde_json::Value = serde_json::from_slice(get_resp.body()).unwrap();
        assert_eq!(info["messages"][0], "{\"hello\":\"ws\"}");

        let del_resp = handle_execution(
            &provider,
            api_id,
            "prod",
            &http::Method::DELETE,
            "/@connections/conn-abc",
            &http::HeaderMap::new(),
            b"",
        )
        .await
        .unwrap();
        assert_eq!(del_resp.status(), http::StatusCode::NO_CONTENT);

        let gone_resp = handle_execution(
            &provider,
            api_id,
            "prod",
            &http::Method::POST,
            "/@connections/conn-abc",
            &http::HeaderMap::new(),
            b"after-close",
        )
        .await
        .unwrap();
        assert_eq!(gone_resp.status(), http::StatusCode::GONE);
    }

    #[test]
    fn test_should_enforce_jwt_authorizer_claims_and_expiration() {
        use base64::Engine;
        let provider = RustackApiGatewayV2::new(crate::config::ApiGatewayV2Config::default())
            .expect("provider");
        let now = rustack_core::clock::global().now_secs();
        let make_jwt = |iss: &str, aud: &str, exp: i64| {
            let hdr = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(r#"{"alg":"RS256","typ":"JWT"}"#);
            let pay = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                serde_json::json!({"sub":"user-1","iss":iss,"aud":aud,"exp":exp,"scope":"orders:read"})
                    .to_string(),
            );
            format!("{hdr}.{pay}.sig")
        };
        let auth = AuthorizerRecord {
            authorizer_id: "auth-1".to_owned(),
            name: "cognito".to_owned(),
            authorizer_type: AuthorizerType::Jwt,
            jwt_configuration: Some(rustack_apigatewayv2_model::types::JWTConfiguration {
                issuer: Some("https://cognito.local/pool-1".to_owned()),
                audience: vec!["client-1".to_owned()],
            }),
            authorizer_credentials_arn: None,
            authorizer_uri: None,
            identity_source: vec!["$request.header.Authorization".to_owned()],
            identity_validation_expression: None,
            authorizer_payload_format_version: None,
            authorizer_result_ttl_in_seconds: None,
            enable_simple_responses: None,
        };
        let route = RouteRecord {
            route_id: "r1".to_owned(),
            route_key: "GET /orders".to_owned(),
            target: None,
            authorization_type: None,
            authorizer_id: Some("auth-1".to_owned()),
            authorization_scopes: vec!["orders:read".to_owned()],
            api_key_required: false,
            model_selection_expression: None,
            operation_name: None,
            request_models: std::collections::HashMap::new(),
            request_parameters: std::collections::HashMap::new(),
            route_response_selection_expression: None,
            route_responses: std::collections::HashMap::new(),
            api_gateway_managed: false,
        };

        // Valid token succeeds
        let mut hdrs = http::HeaderMap::new();
        hdrs.insert(
            "authorization",
            http::HeaderValue::from_str(&format!(
                "Bearer {}",
                make_jwt("https://cognito.local/pool-1", "client-1", now + 3600)
            ))
            .unwrap(),
        );
        let ok = evaluate_jwt_authorizer(&provider, &auth, &route, &hdrs).unwrap();
        assert_eq!(ok.unwrap()["jwt"]["claims"]["sub"], "user-1");

        // Expired token returns 401
        let mut exp_hdrs = http::HeaderMap::new();
        exp_hdrs.insert(
            "authorization",
            http::HeaderValue::from_str(&format!(
                "Bearer {}",
                make_jwt("https://cognito.local/pool-1", "client-1", now - 10)
            ))
            .unwrap(),
        );
        let err = evaluate_jwt_authorizer(&provider, &auth, &route, &exp_hdrs).unwrap_err();
        assert_eq!(err.status(), http::StatusCode::UNAUTHORIZED);
    }
}
