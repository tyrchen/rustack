//! Live AWS Lambda Function URL HTTP data plane (`/lambda-url/{function}[/{alias}]/...`).
//!
//! Executes the configured Lambda function (supporting `RUSTACK_DEV_ENDPOINT`
//! hot-reload bridge, Docker, and native executors) with AWS Lambda Function URL
//! HTTP Payload Format v2.0, CORS preflight & response headers, `AuthType=AWS_IAM`
//! `SigV4` enforcement, and structured `{ statusCode, headers, cookies, body, isBase64Encoded }`
//! response decoding.

use std::collections::BTreeMap;

use base64::Engine as _;
use bytes::Bytes;
use http::{
    Method, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue},
};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use rustack_core::clock::global as sim_clock;
use rustack_lambda_core::provider::{InvokeKind, InvokeOutcome, RustackLambda};
use rustack_lambda_model::types::Cors;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::service::{GatewayBody, gateway_body_from_bytes, gateway_body_from_string};

const MAX_FN_URL_BODY_BYTES: usize = 6 * 1024 * 1024;

struct ResolvedUrlTarget {
    function_name: String,
    qualifier: Option<String>,
    url_config: rustack_lambda_model::types::FunctionUrlConfig,
    raw_path: String,
}

fn resolve_url_target(provider: &RustackLambda, path: &str) -> Result<ResolvedUrlTarget, String> {
    let Some(trimmed_path) = path.strip_prefix("/lambda-url/") else {
        return Err("Invalid Lambda Function URL path".to_owned());
    };
    let mut parts_iter = trimmed_path.splitn(3, '/');
    let Some(function_name) = parts_iter.next().filter(|s| !s.is_empty()) else {
        return Err("Missing function name in Function URL".to_owned());
    };
    let second = parts_iter.next().unwrap_or("");
    let third = parts_iter.next();

    if !second.is_empty()
        && let Ok(alias_cfg) = provider.get_function_url_config(function_name, Some(second))
    {
        let raw_path = match third {
            Some(tail) if !tail.is_empty() => format!("/{tail}"),
            _ => "/".to_owned(),
        };
        return Ok(ResolvedUrlTarget {
            function_name: function_name.to_owned(),
            qualifier: Some(second.to_owned()),
            url_config: alias_cfg,
            raw_path,
        });
    }
    if let Ok(latest_cfg) = provider.get_function_url_config(function_name, None) {
        let raw_path = match (second, third) {
            ("", _) => "/".to_owned(),
            (s, Some(t)) if !t.is_empty() => format!("/{s}/{t}"),
            (s, _) => format!("/{s}"),
        };
        return Ok(ResolvedUrlTarget {
            function_name: function_name.to_owned(),
            qualifier: None,
            url_config: latest_cfg,
            raw_path,
        });
    }
    Err(format!(
        "Function URL config not found for '{function_name}'"
    ))
}

fn has_iam_sigv4(req: &http::Request<Incoming>) -> bool {
    let has_header = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("AWS4-HMAC-SHA256 "));
    let has_query = req
        .uri()
        .query()
        .is_some_and(|q| q.contains("X-Amz-Signature="));
    has_header || has_query
}

/// Handle an incoming `/lambda-url/{function}[/{alias}][/{subpath...}]` data-plane request.
pub(crate) async fn handle_function_url(
    provider: &RustackLambda,
    req: http::Request<Incoming>,
) -> http::Response<GatewayBody> {
    let target = match resolve_url_target(provider, req.uri().path()) {
        Ok(t) => t,
        Err(msg) => return json_err(StatusCode::NOT_FOUND, &msg),
    };
    let function_name = target.function_name.as_str();
    let qualifier = target.qualifier;
    let url_config = target.url_config;
    let raw_path = target.raw_path;

    let method = req.method().clone();
    let origin = req
        .headers()
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);

    if method == Method::OPTIONS
        && let Some(ref cors) = url_config.cors
    {
        let mut resp = http::Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(gateway_body_from_string(""))
            .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("")));
        apply_cors_headers(&mut resp, cors, origin.as_deref(), true);
        return resp;
    }

    let auth_type = url_config.auth_type.as_deref().unwrap_or("NONE");
    if auth_type.eq_ignore_ascii_case("AWS_IAM") && !has_iam_sigv4(&req) {
        let mut resp = json_err(StatusCode::FORBIDDEN, "Forbidden");
        if let Some(ref cors) = url_config.cors {
            apply_cors_headers(&mut resp, cors, origin.as_deref(), false);
        }
        return resp;
    }

    let raw_query = req.uri().query().unwrap_or("").to_owned();
    let mut headers_map = BTreeMap::new();
    for (k, v) in req.headers() {
        if let Ok(val) = v.to_str() {
            headers_map.insert(k.as_str().to_ascii_lowercase(), val.to_owned());
        }
    }

    let body_bytes = match Limited::new(req.into_body(), MAX_FN_URL_BODY_BYTES)
        .collect()
        .await
    {
        Ok(collected) => collected.to_bytes(),
        Err(err) => return json_err(StatusCode::PAYLOAD_TOO_LARGE, &err.to_string()),
    };

    let request_id = Uuid::new_v4().to_string();
    let event_bytes = build_v2_event_bytes(
        function_name,
        &method,
        &raw_path,
        &raw_query,
        &headers_map,
        &body_bytes,
        &request_id,
    );

    let outcome = match provider
        .invoke(
            function_name,
            qualifier.as_deref(),
            &event_bytes,
            InvokeKind::RequestResponse,
        )
        .await
    {
        Ok(o) => o,
        Err(err) => {
            let mut resp = json_err(StatusCode::BAD_GATEWAY, &err.to_string());
            if let Some(ref cors) = url_config.cors {
                apply_cors_headers(&mut resp, cors, origin.as_deref(), false);
            }
            return resp;
        }
    };

    let mut response = match outcome {
        InvokeOutcome::Sync(invoke_resp) => {
            if let Some(func_err) = invoke_resp.function_error {
                json_err(
                    StatusCode::BAD_GATEWAY,
                    &format!("Lambda function error ({func_err})"),
                )
            } else {
                build_lambda_http_response(&invoke_resp.payload, &request_id)
            }
        }
        InvokeOutcome::DryRun | InvokeOutcome::Async { .. } => http::Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(gateway_body_from_string(""))
            .unwrap_or_else(|_| http::Response::new(gateway_body_from_string(""))),
    };

    if let Some(ref cors) = url_config.cors {
        apply_cors_headers(&mut response, cors, origin.as_deref(), false);
    }
    response
}

fn build_v2_event_bytes(
    function_name: &str,
    method: &Method,
    raw_path: &str,
    raw_query: &str,
    headers_map: &BTreeMap<String, String>,
    body_bytes: &Bytes,
    request_id: &str,
) -> Vec<u8> {
    let query_params = parse_query_params(raw_query);
    let user_agent = headers_map.get("user-agent").cloned().unwrap_or_default();
    let (body_str, is_base64_encoded) = if body_bytes.is_empty() {
        (None, false)
    } else if let Ok(text) = std::str::from_utf8(body_bytes) {
        (Some(text.to_owned()), false)
    } else {
        (
            Some(base64::engine::general_purpose::STANDARD.encode(body_bytes)),
            true,
        )
    };
    let now_ms = sim_clock().now_millis();
    let event = json!({
        "version": "2.0",
        "routeKey": "$default",
        "rawPath": raw_path,
        "rawQueryString": raw_query,
        "headers": headers_map,
        "queryStringParameters": query_params,
        "requestContext": {
            "accountId": "anonymous",
            "apiId": function_name,
            "domainName": format!("{function_name}.lambda-url.us-east-1.on.aws"),
            "domainPrefix": function_name,
            "http": {
                "method": method.as_str(),
                "path": raw_path,
                "protocol": "HTTP/1.1",
                "sourceIp": "127.0.0.1",
                "userAgent": user_agent,
            },
            "requestId": request_id,
            "routeKey": "$default",
            "stage": "$default",
            "timeEpoch": now_ms,
        },
        "body": body_str,
        "isBase64Encoded": is_base64_encoded,
    });
    serde_json::to_vec(&event).unwrap_or_default()
}

fn build_lambda_http_response(payload: &Bytes, request_id: &str) -> http::Response<GatewayBody> {
    if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(payload)
        && let Some(status_u64) = obj.get("statusCode").and_then(Value::as_u64)
        && let Ok(status_u16) = u16::try_from(status_u64)
        && let Ok(status) = StatusCode::from_u16(status_u16)
    {
        let mut builder = http::Response::builder().status(status);
        let mut has_content_type = false;
        if let Some(hdrs) = obj.get("headers").and_then(Value::as_object) {
            for (k, v) in hdrs {
                if let Some(vs) = v.as_str()
                    && let (Ok(hn), Ok(hv)) = (
                        HeaderName::from_bytes(k.as_bytes()),
                        HeaderValue::from_str(vs),
                    )
                {
                    if hn == CONTENT_TYPE {
                        has_content_type = true;
                    }
                    builder = builder.header(hn, hv);
                }
            }
        }
        if let Some(cookies) = obj.get("cookies").and_then(Value::as_array) {
            for c in cookies {
                if let Some(cs) = c.as_str()
                    && let Ok(hv) = HeaderValue::from_str(cs)
                {
                    builder = builder.header("set-cookie", hv);
                }
            }
        }
        if !has_content_type {
            builder = builder.header(CONTENT_TYPE, "application/json");
        }
        if let Ok(hv) = HeaderValue::from_str(request_id) {
            builder = builder.header("x-amzn-requestid", hv);
        }
        let is_b64 = obj
            .get("isBase64Encoded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let body_bytes = match obj.get("body") {
            Some(Value::String(s)) if is_b64 => base64::engine::general_purpose::STANDARD
                .decode(s.as_bytes())
                .map_or_else(|_| Bytes::from(s.clone()), Bytes::from),
            Some(Value::String(s)) => Bytes::from(s.clone()),
            Some(other) if !other.is_null() => Bytes::from(other.to_string()),
            _ => Bytes::new(),
        };
        return builder
            .body(gateway_body_from_bytes(body_bytes))
            .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("")));
    }

    // Raw JSON/string return value (AWS Function URL inferred 200 OK).
    let mut builder = http::Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "application/json");
    if let Ok(hv) = HeaderValue::from_str(request_id) {
        builder = builder.header("x-amzn-requestid", hv);
    }
    builder
        .body(gateway_body_from_bytes(payload.clone()))
        .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("")))
}

fn apply_cors_headers(
    resp: &mut http::Response<GatewayBody>,
    cors: &Cors,
    origin: Option<&str>,
    is_preflight: bool,
) {
    let headers = resp.headers_mut();
    if let Some(ref origins) = cors.allow_origins {
        let allowed = if origins.iter().any(|o| o == "*") {
            Some("*")
        } else if let Some(req_origin) = origin {
            origins
                .iter()
                .find(|o| o.as_str() == req_origin)
                .map(String::as_str)
        } else {
            origins.first().map(String::as_str)
        };
        if let Some(val) = allowed
            && let Ok(hv) = HeaderValue::from_str(val)
        {
            headers.insert("access-control-allow-origin", hv);
        }
    }
    if cors.allow_credentials == Some(true) {
        headers.insert(
            "access-control-allow-credentials",
            HeaderValue::from_static("true"),
        );
    }
    if let Some(ref expose) = cors.expose_headers
        && !expose.is_empty()
        && let Ok(hv) = HeaderValue::from_str(&expose.join(", "))
    {
        headers.insert("access-control-expose-headers", hv);
    }
    if is_preflight {
        if let Some(ref methods) = cors.allow_methods
            && !methods.is_empty()
            && let Ok(hv) = HeaderValue::from_str(&methods.join(", "))
        {
            headers.insert("access-control-allow-methods", hv);
        }
        if let Some(ref allow_hdrs) = cors.allow_headers
            && !allow_hdrs.is_empty()
            && let Ok(hv) = HeaderValue::from_str(&allow_hdrs.join(", "))
        {
            headers.insert("access-control-allow-headers", hv);
        }
        if let Some(max_age) = cors.max_age
            && let Ok(hv) = HeaderValue::from_str(&max_age.to_string())
        {
            headers.insert("access-control-max-age", hv);
        }
    }
}

fn parse_query_params(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in raw.split('&').filter(|s| !s.is_empty()) {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(k.to_owned(), v.to_owned());
        } else {
            map.insert(pair.to_owned(), String::new());
        }
    }
    map
}

fn json_err(status: StatusCode, msg: &str) -> http::Response<GatewayBody> {
    http::Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(gateway_body_from_string(
            json!({ "Message": msg }).to_string(),
        ))
        .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}")))
}
