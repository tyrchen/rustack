//! DynamoDB HTTP service implementing the hyper `Service` trait.

use std::{convert::Infallible, future::Future, pin::Pin, sync::Arc};

use bytes::Bytes;
use hyper::body::Incoming;
use rustack_dynamodb_model::error::DynamoDBError;

use crate::{
    body::DynamoDBResponseBody,
    dispatch::{DynamoDBHandler, dispatch_operation},
    response::{CONTENT_TYPE, error_to_response},
    router::resolve_operation,
};

/// Configuration for the DynamoDB HTTP service.
#[derive(Clone)]
pub struct DynamoDBHttpConfig {
    /// Whether to skip AWS signature validation.
    pub skip_signature_validation: bool,
    /// The AWS region this service is running in.
    pub region: String,
    /// Credential provider for signature validation.
    pub credential_provider: Option<Arc<dyn rustack_auth::CredentialProvider>>,
}

impl std::fmt::Debug for DynamoDBHttpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamoDBHttpConfig")
            .field("skip_signature_validation", &self.skip_signature_validation)
            .field("region", &self.region)
            .field(
                "credential_provider",
                &self.credential_provider.as_ref().map(|_| "..."),
            )
            .finish()
    }
}

impl Default for DynamoDBHttpConfig {
    fn default() -> Self {
        Self {
            skip_signature_validation: true,
            region: "us-east-1".to_owned(),
            credential_provider: None,
        }
    }
}

/// Hyper `Service` implementation for DynamoDB.
///
/// Wraps a [`DynamoDBHandler`] implementation and routes incoming HTTP
/// requests to the appropriate DynamoDB operation handler.
#[derive(Debug)]
pub struct DynamoDBHttpService<H: DynamoDBHandler> {
    handler: Arc<H>,
    config: Arc<DynamoDBHttpConfig>,
}

impl<H: DynamoDBHandler> DynamoDBHttpService<H> {
    /// Create a new `DynamoDBHttpService`.
    pub fn new(handler: Arc<H>, config: DynamoDBHttpConfig) -> Self {
        Self {
            handler,
            config: Arc::new(config),
        }
    }
}

impl<H: DynamoDBHandler> Clone for DynamoDBHttpService<H> {
    fn clone(&self) -> Self {
        Self {
            handler: Arc::clone(&self.handler),
            config: Arc::clone(&self.config),
        }
    }
}

impl<H: DynamoDBHandler> hyper::service::Service<http::Request<Incoming>>
    for DynamoDBHttpService<H>
{
    type Response = http::Response<DynamoDBResponseBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn call(&self, req: http::Request<Incoming>) -> Self::Future {
        let handler = Arc::clone(&self.handler);
        let config = Arc::clone(&self.config);
        let request_id = rustack_core::rng::global().next_uuid_v4();

        Box::pin(async move {
            let response = process_request(req, handler.as_ref(), &config, &request_id).await;
            let response = add_common_headers(response, &request_id);
            Ok(response)
        })
    }
}

/// Process a single DynamoDB HTTP request through the full pipeline.
async fn process_request<H: DynamoDBHandler>(
    req: http::Request<Incoming>,
    handler: &H,
    config: &DynamoDBHttpConfig,
    request_id: &str,
) -> http::Response<DynamoDBResponseBody> {
    let (parts, incoming) = req.into_parts();

    // 1. Verify POST method (DynamoDB only accepts POST).
    if parts.method != http::Method::POST {
        let err = DynamoDBError::validation(format!(
            "DynamoDB requires POST method, got {}",
            parts.method,
        ));
        return error_to_response(&err, request_id);
    }

    // 2. Route: extract operation from X-Amz-Target header.
    let op = match resolve_operation(&parts.headers) {
        Ok(op) => op,
        Err(err) => return error_to_response(&err, request_id),
    };

    // 3. Collect body.
    let body = match collect_body(incoming).await {
        Ok(body) => body,
        Err(err) => return error_to_response(&err, request_id),
    };

    // 4. Authenticate (if enabled).
    if let Err(auth_err) = rustack_auth::AuthMode::resolve(
        config.skip_signature_validation,
        config.credential_provider.as_deref(),
    )
    .and_then(|mode| mode.verify(&parts, &rustack_auth::hash_payload(&body)))
    {
        let err = DynamoDBError::with_message(
            rustack_dynamodb_model::error::DynamoDBErrorCode::AccessDeniedException,
            auth_err.to_string(),
        );
        return error_to_response(&err, request_id);
    }

    // Optional bounded redacted request capture (zero-cost single atomic check when off).
    let captured_body = if rustack_core::recorder::is_body_capture_enabled() {
        std::str::from_utf8(&body)
            .ok()
            .map(|s| rustack_core::recorder::redact_sensitive_body(s, 4096))
    } else {
        None
    };

    // Optional data-plane namespace isolation (`X-Rustack-Namespace: <ns>`).
    let isolated_ns_prefix = parts
        .headers
        .get("x-rustack-namespace")
        .and_then(|v| v.to_str().ok())
        .and_then(rustack_core::tenant::normalize_isolated_namespace)
        .map(rustack_core::tenant::dynamodb_namespace_prefix);

    let dispatch_body = if let Some(ref prefix) = isolated_ns_prefix {
        rewrite_dynamodb_namespace_body(&body, prefix).unwrap_or(body)
    } else {
        body
    };

    // 5. Dispatch to handler.
    let mut response = match dispatch_operation(handler, op, dispatch_body).await {
        Ok(response) => response,
        Err(err) => error_to_response(&err, request_id),
    };

    if op == rustack_dynamodb_model::operations::DynamoDBOperation::ListTables
        && response.status().is_success()
    {
        response =
            filter_list_tables_namespace_response(response, isolated_ns_prefix.as_deref()).await;
    }

    if let Some(redacted) = captured_body {
        if let Some(telemetry) = response
            .extensions_mut()
            .get_mut::<rustack_core::telemetry::RequestTelemetry>()
        {
            telemetry.request_body = Some(redacted);
        } else {
            response
                .extensions_mut()
                .insert(rustack_core::telemetry::RequestTelemetry {
                    request_body: Some(redacted),
                    ..rustack_core::telemetry::RequestTelemetry::default()
                });
        }
    }
    response
}

fn rewrite_dynamodb_namespace_body(body: &Bytes, prefix: &str) -> Option<Bytes> {
    let mut val: serde_json::Value = serde_json::from_slice(body).ok()?;
    let obj = val.as_object_mut()?;
    let mut mutated = false;

    if let Some(serde_json::Value::String(name)) = obj.get_mut("TableName")
        && !name.starts_with(prefix)
    {
        *name = format!("{prefix}{name}");
        mutated = true;
    }
    if let Some(serde_json::Value::Object(req_items)) = obj.get_mut("RequestItems") {
        let old = std::mem::take(req_items);
        for (k, v) in old {
            let scoped = if k.starts_with(prefix) {
                k
            } else {
                format!("{prefix}{k}")
            };
            req_items.insert(scoped, v);
        }
        mutated = true;
    }
    if let Some(serde_json::Value::Array(transact)) = obj.get_mut("TransactItems") {
        for item in transact {
            if let Some(map) = item.as_object_mut() {
                for action in map.values_mut() {
                    if let Some(serde_json::Value::String(name)) = action.get_mut("TableName")
                        && !name.starts_with(prefix)
                    {
                        *name = format!("{prefix}{name}");
                        mutated = true;
                    }
                }
            }
        }
    }
    if !mutated {
        return None;
    }
    serde_json::to_vec(&val).ok().map(Bytes::from)
}

async fn filter_list_tables_namespace_response(
    response: http::Response<DynamoDBResponseBody>,
    ns_prefix: Option<&str>,
) -> http::Response<DynamoDBResponseBody> {
    use http_body_util::BodyExt;

    let (mut parts, body) = response.into_parts();
    let Ok(collected) = body.collect().await else {
        return http::Response::from_parts(parts, DynamoDBResponseBody::empty());
    };
    let bytes = collected.to_bytes();
    let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return http::Response::from_parts(parts, DynamoDBResponseBody::from_bytes(bytes));
    };
    if let Some(names) = val
        .get_mut("TableNames")
        .and_then(serde_json::Value::as_array_mut)
    {
        let filtered: Vec<serde_json::Value> = names
            .iter()
            .filter_map(|v| v.as_str())
            .filter_map(|name| match ns_prefix {
                Some(prefix) => name
                    .strip_prefix(prefix)
                    .map(|stripped| serde_json::Value::String(stripped.to_owned())),
                None => (!name.starts_with("__ns__"))
                    .then(|| serde_json::Value::String(name.to_owned())),
            })
            .collect();
        *names = filtered;
    }
    if let Some(last) = val
        .get("LastEvaluatedTableName")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    {
        if let Some(prefix) = ns_prefix {
            if let Some(stripped) = last.strip_prefix(prefix) {
                val["LastEvaluatedTableName"] = serde_json::Value::String(stripped.to_owned());
            } else if let Some(obj) = val.as_object_mut() {
                obj.remove("LastEvaluatedTableName");
            }
        }
    }
    let out = serde_json::to_vec(&val).unwrap_or_else(|_| bytes.to_vec());
    parts.headers.remove(http::header::CONTENT_LENGTH);
    http::Response::from_parts(parts, DynamoDBResponseBody::from_json(out))
}

/// Collect the incoming body into a single `Bytes` buffer.
async fn collect_body(incoming: Incoming) -> Result<Bytes, DynamoDBError> {
    rustack_core::http::collect_body(incoming, rustack_core::http::BodyBudget::control())
        .await
        .map_err(|e| {
            let mut err = DynamoDBError::internal_error(e.to_string());
            err.status_code = e.status_code();
            err
        })
}

/// Add common response headers to every DynamoDB response.
fn add_common_headers(
    mut response: http::Response<DynamoDBResponseBody>,
    request_id: &str,
) -> http::Response<DynamoDBResponseBody> {
    let headers = response.headers_mut();

    if let Ok(hv) = http::HeaderValue::from_str(request_id) {
        headers.entry("x-amzn-requestid").or_insert(hv);
    }

    headers
        .entry("content-type")
        .or_insert(http::HeaderValue::from_static(CONTENT_TYPE));

    headers.insert("server", http::HeaderValue::from_static("Rustack"));

    // CORS headers.
    headers.insert(
        "access-control-allow-origin",
        http::HeaderValue::from_static("*"),
    );

    response
}
