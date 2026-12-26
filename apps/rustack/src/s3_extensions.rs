//! Deep S3 (`PutBucketReplication`/`GetBucketReplication`/`DeleteBucketReplication`,
//! `SelectObjectContent`), Lambda (`InvokeWithResponseStream`), and DynamoDB-to-S3
//! `ExportTableToPointInTime`/`ImportTable` bridges.
//!
//! Reuses standard AWS `application/vnd.amazon.eventstream` binary framing with
//! IEEE CRC32 prelude and message checksums so AWS SDKs parse streaming S3 Select
//! and Lambda Response Streaming payloads natively.

#[cfg(all(feature = "dynamodb", feature = "s3"))]
use std::sync::OnceLock;
#[cfg(any(feature = "s3", feature = "lambda"))]
use std::{convert::Infallible, future::Future, pin::Pin, sync::Arc};

#[cfg(any(feature = "s3", feature = "lambda"))]
use http::{HeaderName, HeaderValue, Method, StatusCode};
#[cfg(any(feature = "s3", feature = "lambda"))]
use http_body_util::{BodyExt, Limited};
#[cfg(any(feature = "s3", feature = "lambda"))]
use hyper::body::Incoming;
#[cfg(any(feature = "s3", feature = "lambda"))]
use rustack_core::ServiceId;
#[cfg(feature = "s3")]
use serde_json::{Value, json};

#[cfg(any(feature = "s3", feature = "lambda"))]
use crate::service::{GatewayBody, ServiceRouter, gateway_body_from_string};

#[cfg(any(feature = "s3", feature = "lambda"))]
const MAX_EXT_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Encode a single AWS `application/vnd.amazon.eventstream` binary message with
/// IEEE CRC32 prelude and message checksums.
#[cfg(any(feature = "s3", feature = "lambda"))]
pub(crate) fn encode_eventstream_frame(
    event_type: &str,
    content_type: &str,
    payload: &[u8],
) -> Vec<u8> {
    let mut headers = Vec::new();
    for (k, v) in [
        (":message-type", "event"),
        (":event-type", event_type),
        (":content-type", content_type),
    ] {
        let kb = k.as_bytes();
        let vb = v.as_bytes();
        headers.push(u8::try_from(kb.len()).unwrap_or(u8::MAX));
        headers.extend_from_slice(kb);
        // Header value type 7 = UTF-8 string
        headers.push(7u8);
        headers.extend_from_slice(&u16::try_from(vb.len()).unwrap_or(u16::MAX).to_be_bytes());
        headers.extend_from_slice(vb);
    }
    let headers_len = u32::try_from(headers.len()).unwrap_or(u32::MAX);
    let total_len = 16u32
        .saturating_add(headers_len)
        .saturating_add(u32::try_from(payload.len()).unwrap_or(u32::MAX));

    let mut frame = Vec::with_capacity(usize::try_from(total_len).unwrap_or(64));
    frame.extend_from_slice(&total_len.to_be_bytes());
    frame.extend_from_slice(&headers_len.to_be_bytes());
    let prelude_crc = crc32fast::hash(&frame[0..8]);
    frame.extend_from_slice(&prelude_crc.to_be_bytes());
    frame.extend_from_slice(&headers);
    frame.extend_from_slice(payload);
    let msg_crc = crc32fast::hash(&frame);
    frame.extend_from_slice(&msg_crc.to_be_bytes());
    frame
}

#[cfg(any(feature = "s3", feature = "lambda"))]
fn bytes_response(
    status: StatusCode,
    content_type: &str,
    body: Vec<u8>,
) -> http::Response<GatewayBody> {
    use http_body_util::{BodyExt as _, Full};
    let boxed = Full::new(bytes::Bytes::from(body))
        .map_err(|never| match never {})
        .boxed();
    let mut resp = http::Response::new(boxed);
    *resp.status_mut() = status;
    if let Ok(v) = HeaderValue::from_str(content_type) {
        resp.headers_mut().insert(http::header::CONTENT_TYPE, v);
    }
    resp
}

// ============================================================================
// DynamoDB ExportTableToPointInTime / ImportTable -> Local S3 Bridge
// ============================================================================

/// Bridges `rustack-dynamodb-core` table export/import directly to local `RustackS3`.
#[cfg(all(feature = "dynamodb", feature = "s3"))]
pub(crate) struct LocalDdbS3ExportBridge {
    pub(crate) s3: OnceLock<Arc<rustack_s3_core::RustackS3>>,
}

#[cfg(all(feature = "dynamodb", feature = "s3"))]
impl LocalDdbS3ExportBridge {
    pub(crate) fn new() -> Self {
        Self {
            s3: OnceLock::new(),
        }
    }
}

#[cfg(all(feature = "dynamodb", feature = "s3"))]
impl rustack_dynamodb_core::provider::DdbS3ExportBridge for LocalDdbS3ExportBridge {
    fn put_export_object(&self, bucket: &str, key: &str, data: Vec<u8>) -> Result<(), String> {
        let s3 = self
            .s3
            .get()
            .ok_or_else(|| "S3 service is not enabled for DynamoDB export".to_owned())?;
        let s3 = Arc::clone(s3);
        let input = rustack_s3_model::input::PutObjectInput {
            bucket: bucket.to_owned(),
            key: key.to_owned(),
            body: Some(rustack_s3_model::StreamingBlob::new(bytes::Bytes::from(
                data,
            ))),
            content_type: Some("application/json".to_owned()),
            ..Default::default()
        };
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current()
                .block_on(s3.handle_put_object(input))
                .map(|_| ())
                .map_err(|e| format!("S3 PutObject failed: {e}"))
        })
    }

    fn list_and_get_objects(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> Result<Vec<(String, Vec<u8>)>, String> {
        let s3 = self
            .s3
            .get()
            .ok_or_else(|| "S3 service is not enabled for DynamoDB import".to_owned())?;
        let s3 = Arc::clone(s3);
        let b = bucket.to_owned();
        let p = prefix.to_owned();
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move {
                let listed = s3
                    .handle_list_objects_v2(rustack_s3_model::input::ListObjectsV2Input {
                        bucket: b.clone(),
                        prefix: (!p.is_empty()).then_some(p),
                        ..Default::default()
                    })
                    .await
                    .map_err(|e| format!("S3 ListObjectsV2 failed: {e}"))?;
                let mut results = Vec::new();
                for obj in listed.contents {
                    let Some(key) = obj.key else { continue };
                    let got = s3
                        .handle_get_object(rustack_s3_model::input::GetObjectInput {
                            bucket: b.clone(),
                            key: key.clone(),
                            ..Default::default()
                        })
                        .await
                        .map_err(|e| format!("S3 GetObject failed: {e}"))?;
                    if let Some(blob) = got.body {
                        results.push((key, blob.data.to_vec()));
                    }
                }
                Ok(results)
            })
        })
    }
}

// ============================================================================
// S3 Bucket Replication + SelectObjectContent Router (registered before S3)
// ============================================================================

/// Pre-router handling S3 `?replication` and `?select&select-type=2` against
/// the shared [`rustack_s3_core::RustackS3`] store under `ServiceId::S3`.
#[cfg(feature = "s3")]
pub(crate) struct S3ExtensionRouter {
    s3: Arc<rustack_s3_core::RustackS3>,
}

#[cfg(feature = "s3")]
impl S3ExtensionRouter {
    pub(crate) fn new(s3: Arc<rustack_s3_core::RustackS3>) -> Self {
        Self { s3 }
    }
}

#[cfg(feature = "s3")]
impl ServiceRouter for S3ExtensionRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::S3
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        let Some(query) = req.uri().query() else {
            return false;
        };
        let segs: Vec<&str> = req
            .uri()
            .path()
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let is_replication = segs.len() == 1
            && matches!(*req.method(), Method::PUT | Method::GET | Method::DELETE)
            && query
                .split('&')
                .any(|p| p == "replication" || p.starts_with("replication="));
        let is_select = segs.len() >= 2
            && req.method() == Method::POST
            && query
                .split('&')
                .any(|p| p == "select" || p.starts_with("select="));
        is_replication || is_select
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let s3 = Arc::clone(&self.s3);
        let method = req.method().clone();
        let path = req.uri().path().to_owned();
        let query = req.uri().query().unwrap_or("").to_owned();
        Box::pin(async move {
            let Ok(collected) = Limited::new(req.into_body(), MAX_EXT_BODY_BYTES)
                .collect()
                .await
            else {
                return Ok(xml_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "EntityTooLarge",
                    "Request body too large",
                ));
            };
            let raw = collected.to_bytes();
            let trimmed = path.trim_matches('/');
            if query
                .split('&')
                .any(|p| p == "replication" || p.starts_with("replication="))
            {
                return Ok(handle_bucket_replication(&s3, &method, trimmed, &raw));
            }
            if let Some((bucket, key)) = trimmed.split_once('/') {
                return Ok(handle_select_object_content(&s3, bucket, key, &raw).await);
            }
            Ok(xml_err(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "Invalid S3 extension path",
            ))
        })
    }
}

#[cfg(feature = "s3")]
fn handle_bucket_replication(
    s3: &rustack_s3_core::RustackS3,
    method: &Method,
    bucket_name: &str,
    raw: &[u8],
) -> http::Response<GatewayBody> {
    let Ok(bucket) = s3.state().get_bucket(bucket_name) else {
        return xml_err(
            StatusCode::NOT_FOUND,
            "NoSuchBucket",
            "The specified bucket does not exist",
        );
    };
    match *method {
        Method::PUT => {
            let xml = String::from_utf8_lossy(raw).into_owned();
            let rules = parse_replication_rules_xml(&xml);
            *bucket.replication.write() = Some(json!({
                "xml": xml,
                "rules": rules,
            }));
            let mut r = http::Response::new(gateway_body_from_string(""));
            *r.status_mut() = StatusCode::OK;
            r
        }
        Method::GET => {
            let guard = bucket.replication.read();
            let Some(cfg) = guard.as_ref() else {
                return xml_err(
                    StatusCode::NOT_FOUND,
                    "ReplicationConfigurationNotFoundError",
                    "The replication configuration was not found",
                );
            };
            let xml = cfg
                .get("xml")
                .and_then(Value::as_str)
                .unwrap_or("<ReplicationConfiguration/>");
            let mut r = http::Response::new(gateway_body_from_string(xml.to_owned()));
            *r.status_mut() = StatusCode::OK;
            r.headers_mut().insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static("application/xml"),
            );
            r
        }
        Method::DELETE => {
            *bucket.replication.write() = None;
            let mut r = http::Response::new(gateway_body_from_string(""));
            *r.status_mut() = StatusCode::NO_CONTENT;
            r
        }
        _ => xml_err(
            StatusCode::METHOD_NOT_ALLOWED,
            "MethodNotAllowed",
            "Unsupported method on ?replication",
        ),
    }
}

#[cfg(feature = "s3")]
fn parse_replication_rules_xml(xml: &str) -> Vec<Value> {
    let mut rules = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Rule>") {
        let after_start = &rest[start + 6..];
        let Some(end) = after_start.find("</Rule>") else {
            break;
        };
        let block = &after_start[..end];
        let status = extract_xml_tag(block, "Status").unwrap_or("Enabled");
        let prefix = extract_xml_tag(block, "Prefix").unwrap_or("");
        let dest_arn = extract_xml_tag(block, "Bucket").unwrap_or("");
        let dest_bucket = dest_arn
            .strip_prefix("arn:aws:s3:::")
            .unwrap_or(dest_arn)
            .trim();
        if !dest_bucket.is_empty() {
            rules.push(json!({
                "status": status.trim(),
                "prefix": prefix.trim(),
                "destinationBucket": dest_bucket,
            }));
        }
        rest = &after_start[end + 7..];
    }
    rules
}

#[cfg(feature = "s3")]
fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = xml.find(&open)? + open.len();
    let e = xml[s..].find(&close)?;
    Some(&xml[s..s + e])
}

#[cfg(feature = "s3")]
async fn handle_select_object_content(
    s3: &rustack_s3_core::RustackS3,
    bucket: &str,
    key: &str,
    req_xml: &[u8],
) -> http::Response<GatewayBody> {
    let xml_str = String::from_utf8_lossy(req_xml);
    let expr = extract_xml_tag(&xml_str, "Expression")
        .unwrap_or("SELECT * FROM s3object")
        .trim();
    let is_csv_in = xml_str.contains("<CSV>");
    let Ok(got) = s3
        .handle_get_object(rustack_s3_model::input::GetObjectInput {
            bucket: bucket.to_owned(),
            key: key.to_owned(),
            ..Default::default()
        })
        .await
    else {
        return xml_err(
            StatusCode::NOT_FOUND,
            "NoSuchKey",
            "The specified key does not exist",
        );
    };
    let raw_bytes = got.body.map(|b| b.data).unwrap_or_default();
    let scanned = raw_bytes.len();
    let text = String::from_utf8_lossy(&raw_bytes);
    let rows = parse_select_rows(&text, is_csv_in);
    let matched = evaluate_select_sql(expr, &rows);

    let mut out_buf = String::new();
    for row in &matched {
        if let Ok(line) = serde_json::to_string(row) {
            out_buf.push_str(&line);
            out_buf.push('\n');
        }
    }
    let stats_xml = format!(
        "<Stats><BytesScanned>{scanned}</BytesScanned><BytesProcessed>{scanned}</\
         BytesProcessed><BytesReturned>{}</BytesReturned></Stats>",
        out_buf.len()
    );
    let mut stream = Vec::new();
    if !out_buf.is_empty() {
        stream.extend_from_slice(&encode_eventstream_frame(
            "Records",
            "application/octet-stream",
            out_buf.as_bytes(),
        ));
    }
    stream.extend_from_slice(&encode_eventstream_frame(
        "Stats",
        "text/xml",
        stats_xml.as_bytes(),
    ));
    stream.extend_from_slice(&encode_eventstream_frame(
        "End",
        "application/octet-stream",
        &[],
    ));
    bytes_response(StatusCode::OK, "application/vnd.amazon.eventstream", stream)
}

#[cfg(feature = "s3")]
fn parse_select_rows(text: &str, is_csv: bool) -> Vec<serde_json::Map<String, Value>> {
    let mut rows = Vec::new();
    if is_csv {
        let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
        let Some(header_line) = lines.next() else {
            return rows;
        };
        let headers: Vec<&str> = header_line.split(',').map(str::trim).collect();
        for line in lines {
            let mut map = serde_json::Map::new();
            for (h, v) in headers.iter().zip(line.split(',')) {
                let trimmed = v.trim();
                let val = trimmed
                    .parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .map_or_else(|| Value::String(trimmed.to_owned()), Value::Number);
                map.insert((*h).to_owned(), val);
            }
            rows.push(map);
        }
        return rows;
    }
    // JSON Lines or single JSON array/object
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(text) {
        for v in arr {
            if let Value::Object(obj) = v {
                rows.push(obj);
            }
        }
        return rows;
    }
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) {
            rows.push(obj);
        }
    }
    rows
}

#[cfg(feature = "s3")]
fn evaluate_select_sql(
    expr: &str,
    rows: &[serde_json::Map<String, Value>],
) -> Vec<serde_json::Map<String, Value>> {
    let upper = expr.to_ascii_uppercase();
    // Extract projection columns between SELECT and FROM.
    let cols: Option<Vec<String>> = upper
        .find("SELECT ")
        .and_then(|s| upper.find(" FROM ").map(|f| (s + 7, f)))
        .and_then(|(s, f)| {
            let proj = expr[s..f].trim();
            if proj == "*" {
                None
            } else {
                Some(
                    proj.split(',')
                        .map(|c| {
                            let c = c.trim();
                            c.rsplit_once('.').map_or(c, |(_, tail)| tail).to_owned()
                        })
                        .collect(),
                )
            }
        });
    // Extract optional LIMIT N.
    let limit: Option<usize> = upper.find(" LIMIT ").and_then(|pos| {
        expr[pos + 7..]
            .split_whitespace()
            .next()
            .and_then(|n| n.parse::<usize>().ok())
    });
    // Extract optional simple WHERE predicate (`col = 'v'`, `col > N`, `col < N`, `col >= N`, `col
    // <= N`).
    let where_clause: Option<&str> = upper.find(" WHERE ").map(|pos| {
        let after = &expr[pos + 7..];
        let end = after
            .to_ascii_uppercase()
            .find(" LIMIT ")
            .unwrap_or(after.len());
        after[..end].trim()
    });

    let mut out = Vec::new();
    for row in rows {
        if let Some(cond) = where_clause
            && !matches_where_clause(cond, row)
        {
            continue;
        }
        let projected = if let Some(ref wanted) = cols {
            let mut m = serde_json::Map::new();
            for c in wanted {
                if let Some(v) = row.get(c) {
                    m.insert(c.clone(), v.clone());
                }
            }
            m
        } else {
            row.clone()
        };
        out.push(projected);
        if let Some(lim) = limit
            && out.len() >= lim
        {
            break;
        }
    }
    out
}

#[cfg(feature = "s3")]
fn matches_where_clause(cond: &str, row: &serde_json::Map<String, Value>) -> bool {
    for op in [">=", "<=", "!=", "=", ">", "<"] {
        if let Some((lhs_raw, rhs_raw)) = cond.split_once(op) {
            let col = lhs_raw.trim();
            let col = col.rsplit_once('.').map_or(col, |(_, tail)| tail);
            let rhs = rhs_raw.trim().trim_matches('\'').trim_matches('"');
            let Some(actual) = row.get(col) else {
                return false;
            };
            return match op {
                "=" => value_as_str(actual) == rhs,
                "!=" => value_as_str(actual) != rhs,
                ">" | "<" | ">=" | "<=" => {
                    let (Some(a), Some(b)) = (value_as_f64(actual), rhs.parse::<f64>().ok()) else {
                        return false;
                    };
                    match op {
                        ">" => a > b,
                        "<" => a < b,
                        ">=" => a >= b,
                        "<=" => a <= b,
                        _ => false,
                    }
                }
                _ => false,
            };
        }
    }
    true
}

#[cfg(feature = "s3")]
fn value_as_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

#[cfg(feature = "s3")]
fn value_as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

#[cfg(feature = "s3")]
fn xml_err(status: StatusCode, code: &str, msg: &str) -> http::Response<GatewayBody> {
    let body = format!("<Error><Code>{code}</Code><Message>{msg}</Message></Error>");
    let mut r = http::Response::new(gateway_body_from_string(body));
    *r.status_mut() = status;
    r.headers_mut().insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml"),
    );
    r
}

// ============================================================================
// Lambda InvokeWithResponseStream Router (registered before LambdaServiceRouter)
// ============================================================================

/// Pre-router handling `POST /2021-11-15/functions/{name}/response-streaming-invocations`
/// (`InvokeWithResponseStream`), returning valid `application/vnd.amazon.eventstream` frames.
#[cfg(feature = "lambda")]
pub(crate) struct LambdaResponseStreamRouter {
    lambda: Arc<rustack_lambda_core::provider::RustackLambda>,
}

#[cfg(feature = "lambda")]
impl LambdaResponseStreamRouter {
    pub(crate) fn new(lambda: Arc<rustack_lambda_core::provider::RustackLambda>) -> Self {
        Self { lambda }
    }
}

#[cfg(feature = "lambda")]
impl ServiceRouter for LambdaResponseStreamRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::Lambda
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        req.method() == Method::POST
            && req
                .uri()
                .path()
                .ends_with("/response-streaming-invocations")
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let lambda = Arc::clone(&self.lambda);
        let path = req.uri().path().to_owned();
        let qualifier = req.uri().query().and_then(|q| {
            form_urlencoded::parse(q.as_bytes())
                .find(|(k, _)| k == "Qualifier")
                .map(|(_, v)| v.into_owned())
        });
        Box::pin(async move {
            let Ok(collected) = Limited::new(req.into_body(), MAX_EXT_BODY_BYTES)
                .collect()
                .await
            else {
                return Ok(bytes_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "application/json",
                    br#"{"message":"payload too large"}"#.to_vec(),
                ));
            };
            let payload = collected.to_bytes();
            let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
            let fn_name = segs.get(2).copied().unwrap_or("");

            match lambda
                .invoke(
                    fn_name,
                    qualifier.as_deref(),
                    &payload,
                    rustack_lambda_core::provider::InvokeKind::RequestResponse,
                )
                .await
            {
                Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(resp)) => {
                    let mut stream = Vec::new();
                    for chunk in resp.payload.chunks(16 * 1024) {
                        stream.extend_from_slice(&encode_eventstream_frame(
                            "PayloadChunk",
                            "application/octet-stream",
                            chunk,
                        ));
                    }
                    let complete = serde_json::json!({
                        "ErrorCode": resp.function_error,
                    });
                    stream.extend_from_slice(&encode_eventstream_frame(
                        "InvokeComplete",
                        "application/json",
                        complete.to_string().as_bytes(),
                    ));
                    let mut http_resp = bytes_response(
                        StatusCode::OK,
                        "application/vnd.amazon.eventstream",
                        stream,
                    );
                    if let Ok(v) = HeaderValue::from_str(&resp.executed_version) {
                        http_resp
                            .headers_mut()
                            .insert(HeaderName::from_static("x-amz-executed-version"), v);
                    }
                    http_resp.headers_mut().insert(
                        HeaderName::from_static("x-amzn-remapped-content-type"),
                        HeaderValue::from_static("application/json"),
                    );
                    Ok(http_resp)
                }
                Ok(_) => Ok(bytes_response(
                    StatusCode::OK,
                    "application/vnd.amazon.eventstream",
                    encode_eventstream_frame("InvokeComplete", "application/json", b"{}"),
                )),
                Err(err) => {
                    let body = serde_json::json!({ "message": err.to_string() }).to_string();
                    Ok(bytes_response(
                        StatusCode::BAD_REQUEST,
                        "application/json",
                        body.into_bytes(),
                    ))
                }
            }
        })
    }
}
