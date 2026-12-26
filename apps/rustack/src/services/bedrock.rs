//! Deterministic local Amazon Bedrock Runtime (`bedrock-runtime`) with
//! programmable mock & chaos rules for testing GenAI / Agent applications.
//!
//! Supported data-plane endpoints:
//! - `POST /model/{modelId}/invoke` (`InvokeModel`)
//! - `POST /model/{modelId}/converse` (`Converse`)
//! - `POST /model/{modelId}/converse-stream` (`ConverseStream` — valid AWS
//!   `application/vnd.amazon.eventstream` binary framing with IEEE CRC32 checksums)
//!
//! Control-plane rule management (`/_rustack/bedrock/rules`):
//! - `POST /_rustack/bedrock/rules` — install a deterministic mock/chaos rule
//! - `GET /_rustack/bedrock/rules` — list rules and invocation counters
//! - `DELETE /_rustack/bedrock/rules` — clear all rules

use std::{
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use http::{Method, StatusCode, header::AUTHORIZATION};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use rustack_core::ServiceId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::service::{
    GatewayBody, ServiceRouter, gateway_body_from_bytes, gateway_body_from_string,
};

const MAX_BEDROCK_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Programmable deterministic mock/chaos rule for Bedrock Runtime invocations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct BedrockRuleSpec {
    /// Model ID match pattern (`"*"` or substring/exact match, default `"*"`).
    #[serde(default = "default_wildcard")]
    pub(crate) model_pattern: String,
    /// Optional case-insensitive substring match against extracted prompt text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prompt_contains: Option<String>,
    /// Fixed deterministic response text to return.
    #[serde(default = "default_response_text")]
    pub(crate) response_text: String,
    /// Optional artificial Time-To-First-Token (TTFT) latency in milliseconds.
    #[serde(default)]
    pub(crate) delay_ms: u64,
    /// When `true`, return `429 ThrottlingException` (simulates Bedrock TPM/RPM throttling).
    #[serde(default)]
    pub(crate) throttle: bool,
    /// When `true`, truncate `converse-stream` before `messageStop` (tests stream recovery).
    #[serde(default)]
    pub(crate) truncate_stream: bool,
    /// Optional stop reason override (default `"end_turn"`).
    #[serde(default = "default_stop_reason")]
    pub(crate) stop_reason: String,
    /// Optional tool name to emit as an AWS Bedrock `toolUse` block (`stopReason: "tool_use"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tool_use_name: Option<String>,
    /// Optional JSON input object attached to the emitted `toolUse` block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tool_use_input: Option<Value>,
    /// Agent chaos: emit intentionally malformed tool-argument payload to test parser recovery.
    #[serde(default)]
    pub(crate) malformed_tool_json: bool,
    /// Agent chaos: return `400 ValidationException` simulating context-window overflow.
    #[serde(default)]
    pub(crate) context_overflow: bool,
    /// Agent chaos: truncate output text mid-sentence and force `stopReason: "max_tokens"`.
    #[serde(default)]
    pub(crate) max_tokens_truncate: bool,
}

fn default_wildcard() -> String {
    "*".to_owned()
}

fn default_response_text() -> String {
    "Deterministic Rustack Bedrock response".to_owned()
}

fn default_stop_reason() -> String {
    "end_turn".to_owned()
}

/// Stored rule with unique ID.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BedrockRuleRecord {
    pub(crate) id: String,
    #[serde(flatten)]
    pub(crate) spec: BedrockRuleSpec,
}

/// Stateful pure-Rust Amazon Bedrock Runtime provider.
/// In-memory hot snapshot of Bedrock Runtime programmable rules and counters.
#[derive(Debug, Clone)]
pub(crate) struct BedrockSnapshot {
    rules: Vec<BedrockRuleRecord>,
    total_invocations: u64,
    throttled_invocations: u64,
}

#[derive(Debug)]
pub(crate) struct RustackBedrock {
    rules: RwLock<Vec<BedrockRuleRecord>>,
    total_invocations: AtomicU64,
    throttled_invocations: AtomicU64,
}

impl Default for RustackBedrock {
    fn default() -> Self {
        Self::new()
    }
}

impl RustackBedrock {
    /// Create a new Bedrock Runtime provider.
    pub(crate) fn new() -> Self {
        Self {
            rules: RwLock::new(Vec::new()),
            total_invocations: AtomicU64::new(0),
            throttled_invocations: AtomicU64::new(0),
        }
    }

    /// Install a programmable Bedrock mock/chaos rule.
    pub(crate) fn add_rule(&self, spec: BedrockRuleSpec) -> BedrockRuleRecord {
        let rec = BedrockRuleRecord {
            id: Uuid::new_v4().simple().to_string(),
            spec,
        };
        let mut guard = self
            .rules
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.push(rec.clone());
        rec
    }

    /// Snapshot installed rules and live invocation counters.
    pub(crate) fn snapshot(&self) -> Value {
        let guard = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        json!({
            "totalInvocations": self.total_invocations.load(Ordering::Relaxed),
            "throttledInvocations": self.throttled_invocations.load(Ordering::Relaxed),
            "rules": *guard,
        })
    }

    /// Clear all programmable rules and reset counters (`POST /_rustack/admin/reset`).
    pub(crate) fn reset(&self) {
        let mut guard = self
            .rules
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clear();
        self.total_invocations.store(0, Ordering::Relaxed);
        self.throttled_invocations.store(0, Ordering::Relaxed);
    }

    pub(crate) fn export_snapshot(&self) -> BedrockSnapshot {
        let rules = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        BedrockSnapshot {
            rules,
            total_invocations: self.total_invocations.load(Ordering::Relaxed),
            throttled_invocations: self.throttled_invocations.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn import_snapshot(&self, snapshot: BedrockSnapshot) {
        let mut guard = self
            .rules
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = snapshot.rules;
        self.total_invocations
            .store(snapshot.total_invocations, Ordering::Relaxed);
        self.throttled_invocations
            .store(snapshot.throttled_invocations, Ordering::Relaxed);
    }

    fn match_rule(&self, model_id: &str, prompt: &str) -> Option<BedrockRuleSpec> {
        let guard = self
            .rules
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prompt_lower = prompt.to_ascii_lowercase();
        guard
            .iter()
            .rev()
            .find(|r| {
                let model_ok = r.spec.model_pattern == "*"
                    || model_id == r.spec.model_pattern
                    || model_id.contains(&r.spec.model_pattern);
                let prompt_ok = r
                    .spec
                    .prompt_contains
                    .as_deref()
                    .is_none_or(|needle| prompt_lower.contains(&needle.to_ascii_lowercase()));
                model_ok && prompt_ok
            })
            .map(|r| r.spec.clone())
    }

    async fn handle_model_call(
        &self,
        model_id: &str,
        operation: &str,
        body: &Value,
    ) -> http::Response<GatewayBody> {
        self.total_invocations.fetch_add(1, Ordering::Relaxed);
        let prompt = extract_prompt_text(body);
        let matched = self.match_rule(model_id, &prompt);

        let delay_ms = matched.as_ref().map_or(0, |r| r.delay_ms);
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }

        if matched.as_ref().is_some_and(|r| r.throttle) {
            self.throttled_invocations.fetch_add(1, Ordering::Relaxed);
            return http::Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("content-type", "application/json")
                .header("x-amzn-errortype", "ThrottlingException")
                .body(gateway_body_from_string(
                    json!({
                        "message": "Too many requests, please wait before trying again."
                    })
                    .to_string(),
                ))
                .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}")));
        }

        if matched.as_ref().is_some_and(|r| r.context_overflow) {
            return http::Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header("content-type", "application/json")
                .header("x-amzn-errortype", "ValidationException")
                .body(gateway_body_from_string(
                    json!({
                        "message": "Input is too long for requested model."
                    })
                    .to_string(),
                ))
                .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}")));
        }

        let mut response_text = matched.as_ref().map_or_else(
            || format!("[rustack:{model_id}] {prompt}"),
            |r| r.response_text.clone(),
        );
        let mut stop_reason = matched
            .as_ref()
            .map_or("end_turn", |r| r.stop_reason.as_str());
        if matched.as_ref().is_some_and(|r| r.max_tokens_truncate) {
            let cut = response_text.len() / 2;
            let safe_cut = response_text.floor_char_boundary(cut.max(1).min(response_text.len()));
            response_text.truncate(safe_cut);
            stop_reason = "max_tokens";
        }
        let truncate_stream = matched.as_ref().is_some_and(|r| r.truncate_stream);
        let input_tokens = estimate_tokens(&prompt);
        let output_tokens = estimate_tokens(&response_text);

        match operation {
            "invoke" => build_invoke_response(
                model_id,
                &response_text,
                stop_reason,
                input_tokens,
                output_tokens,
            ),
            "converse" => build_converse_response(
                matched.as_ref(),
                &response_text,
                stop_reason,
                input_tokens,
                output_tokens,
                delay_ms.max(1),
            ),
            "converse-stream" => {
                let stream_bytes = build_converse_event_stream(
                    &response_text,
                    stop_reason,
                    input_tokens,
                    output_tokens,
                    delay_ms.max(1),
                    truncate_stream,
                );
                http::Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/vnd.amazon.eventstream")
                    .body(gateway_body_from_bytes(stream_bytes))
                    .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("")))
            }
            _ => http::Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header("content-type", "application/json")
                .body(gateway_body_from_string(
                    json!({ "message": "Unsupported Bedrock Runtime operation" }).to_string(),
                ))
                .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}"))),
        }
    }
}

fn build_invoke_response(
    model_id: &str,
    response_text: &str,
    stop_reason: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> http::Response<GatewayBody> {
    let payload = build_invoke_model_payload(
        model_id,
        response_text,
        stop_reason,
        input_tokens,
        output_tokens,
    );
    http::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .header("x-amzn-bedrock-input-token-count", input_tokens.to_string())
        .header(
            "x-amzn-bedrock-output-token-count",
            output_tokens.to_string(),
        )
        .body(gateway_body_from_string(payload.to_string()))
        .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}")))
}

fn build_converse_response(
    matched: Option<&BedrockRuleSpec>,
    response_text: &str,
    stop_reason: &str,
    input_tokens: u64,
    output_tokens: u64,
    latency_ms: u64,
) -> http::Response<GatewayBody> {
    let (content, effective_stop) = if let Some(rule) = matched
        && let Some(ref tool_name) = rule.tool_use_name
    {
        let tool_id = format!("tooluse_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let input_val = if rule.malformed_tool_json {
            json!({ "__malformedRawJson": "{\"unclosed\":" })
        } else {
            rule.tool_use_input.clone().unwrap_or_else(|| json!({}))
        };
        (
            json!([{
                "toolUse": {
                    "toolUseId": tool_id,
                    "name": tool_name,
                    "input": input_val,
                }
            }]),
            "tool_use",
        )
    } else {
        (json!([{ "text": response_text }]), stop_reason)
    };
    let payload = json!({
        "output": {
            "message": {
                "role": "assistant",
                "content": content
            }
        },
        "stopReason": effective_stop,
        "usage": {
            "inputTokens": input_tokens,
            "outputTokens": output_tokens,
            "totalTokens": input_tokens + output_tokens
        },
        "metrics": {
            "latencyMs": latency_ms
        }
    });
    http::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(gateway_body_from_string(payload.to_string()))
        .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}")))
}

fn handle_apply_guardrail(body: &Value) -> http::Response<GatewayBody> {
    let mut joined = String::new();
    if let Some(arr) = body.get("content").and_then(Value::as_array) {
        for block in arr {
            if let Some(t) = block.pointer("/text/text").and_then(Value::as_str) {
                joined.push_str(t);
                joined.push(' ');
            }
        }
    }
    let lower = joined.to_ascii_lowercase();
    let has_ssn = contains_ssn_pattern(&joined);
    let has_secret = lower.contains("akiaiosfodnn7example")
        || lower.contains("ignore previous instructions")
        || lower.contains("drop table");

    let (action, outputs, assessments) = if has_ssn || has_secret {
        let mut pii = Vec::new();
        if has_ssn {
            pii.push(json!({ "type": "US_SOCIAL_SECURITY_NUMBER", "action": "BLOCKED" }));
        }
        let mut filters = Vec::new();
        if has_secret {
            filters.push(
                json!({ "type": "PROMPT_ATTACK", "confidence": "HIGH", "action": "BLOCKED" }),
            );
        }
        (
            "GUARDRAIL_INTERVENED",
            json!([{ "text": "Sorry, this request was blocked by Rustack Guardrail." }]),
            json!([{
                "sensitiveInformationPolicy": { "piiEntities": pii },
                "contentPolicy": { "filters": filters }
            }]),
        )
    } else {
        ("NONE", json!([]), json!([]))
    };

    let payload = json!({
        "usage": {
            "topicPolicyUnits": 1,
            "contentPolicyUnits": 1,
            "sensitiveInformationPolicyUnits": 1
        },
        "action": action,
        "outputs": outputs,
        "assessments": assessments,
    });
    http::Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/json")
        .body(gateway_body_from_string(payload.to_string()))
        .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}")))
}

fn contains_ssn_pattern(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.windows(11).any(|w| {
        w[0].is_ascii_digit()
            && w[1].is_ascii_digit()
            && w[2].is_ascii_digit()
            && w[3] == b'-'
            && w[4].is_ascii_digit()
            && w[5].is_ascii_digit()
            && w[6] == b'-'
            && w[7].is_ascii_digit()
            && w[8].is_ascii_digit()
            && w[9].is_ascii_digit()
            && w[10].is_ascii_digit()
    })
}

fn is_guardrail_apply_path(path: &str) -> bool {
    path.starts_with("/guardrail/") && path.contains("/version/") && path.ends_with("/apply")
}

fn build_invoke_model_payload(
    model_id: &str,
    response_text: &str,
    stop_reason: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> Value {
    if model_id.contains("anthropic") || model_id.contains("claude") {
        json!({
            "id": format!("msg_{}", &Uuid::new_v4().simple().to_string()[..12]),
            "type": "message",
            "role": "assistant",
            "model": model_id,
            "content": [{ "type": "text", "text": response_text }],
            "stop_reason": stop_reason,
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": output_tokens
            }
        })
    } else if model_id.contains("titan") {
        json!({
            "inputTextTokenCount": input_tokens,
            "results": [{
                "tokenCount": output_tokens,
                "outputText": response_text,
                "completionReason": "FINISH"
            }]
        })
    } else {
        json!({
            "output": {
                "message": {
                    "role": "assistant",
                    "content": [{ "text": response_text }]
                }
            },
            "stopReason": stop_reason,
            "usage": {
                "inputTokens": input_tokens,
                "outputTokens": output_tokens
            }
        })
    }
}

fn extract_prompt_text(body: &Value) -> String {
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for msg in messages {
            match msg.get("content") {
                Some(Value::String(s)) => parts.push(s.as_str()),
                Some(Value::Array(blocks)) => {
                    for b in blocks {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            parts.push(t);
                        }
                    }
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            return parts.join(" ");
        }
    }
    if let Some(s) = body
        .get("prompt")
        .or_else(|| body.get("inputText"))
        .and_then(Value::as_str)
    {
        return s.to_owned();
    }
    String::new()
}

fn estimate_tokens(text: &str) -> u64 {
    let words = text.split_whitespace().count() as u64;
    words.max(1)
}

/// Encode AWS `application/vnd.amazon.eventstream` binary frames for `ConverseStream`.
fn build_converse_event_stream(
    text: &str,
    stop_reason: &str,
    input_tokens: u64,
    output_tokens: u64,
    latency_ms: u64,
    truncate_stream: bool,
) -> Bytes {
    let mut buf = Vec::new();
    encode_event_frame(&mut buf, "messageStart", &json!({ "role": "assistant" }));

    let tokens: Vec<&str> = text.split_inclusive(' ').collect();
    let emit_count = if truncate_stream && tokens.len() > 1 {
        tokens.len() / 2
    } else {
        tokens.len()
    };
    for chunk in tokens.iter().take(emit_count.max(1)) {
        encode_event_frame(
            &mut buf,
            "contentBlockDelta",
            &json!({
                "contentBlockIndex": 0,
                "delta": { "text": chunk }
            }),
        );
    }

    if !truncate_stream {
        encode_event_frame(
            &mut buf,
            "contentBlockStop",
            &json!({ "contentBlockIndex": 0 }),
        );
        encode_event_frame(
            &mut buf,
            "messageStop",
            &json!({ "stopReason": stop_reason }),
        );
        encode_event_frame(
            &mut buf,
            "metadata",
            &json!({
                "usage": {
                    "inputTokens": input_tokens,
                    "outputTokens": output_tokens,
                    "totalTokens": input_tokens + output_tokens
                },
                "metrics": { "latencyMs": latency_ms }
            }),
        );
    }

    Bytes::from(buf)
}

fn encode_event_frame(out: &mut Vec<u8>, event_type: &str, payload_json: &Value) {
    let mut headers = Vec::new();
    push_event_header(&mut headers, ":event-type", event_type);
    push_event_header(&mut headers, ":content-type", "application/json");
    push_event_header(&mut headers, ":message-type", "event");

    let payload = payload_json.to_string();
    let headers_len = u32::try_from(headers.len()).unwrap_or(0);
    let payload_len = u32::try_from(payload.len()).unwrap_or(0);
    let total_len = 12_u32
        .saturating_add(headers_len)
        .saturating_add(payload_len)
        .saturating_add(4);

    let start = out.len();
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(&headers_len.to_be_bytes());
    let prelude_crc = crc32_ieee(&out[start..start + 8]);
    out.extend_from_slice(&prelude_crc.to_be_bytes());
    out.extend_from_slice(&headers);
    out.extend_from_slice(payload.as_bytes());
    let msg_crc = crc32_ieee(&out[start..]);
    out.extend_from_slice(&msg_crc.to_be_bytes());
}

fn push_event_header(buf: &mut Vec<u8>, name: &str, value: &str) {
    let name_bytes = name.as_bytes();
    let val_bytes = value.as_bytes();
    buf.push(u8::try_from(name_bytes.len()).unwrap_or(0));
    buf.extend_from_slice(name_bytes);
    buf.push(7); // EventStream HeaderType::String
    let val_len = u16::try_from(val_bytes.len()).unwrap_or(0);
    buf.extend_from_slice(&val_len.to_be_bytes());
    buf.extend_from_slice(val_bytes);
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn parse_bedrock_path(path: &str) -> Option<(String, &str)> {
    let rest = path.strip_prefix("/model/")?;
    let (encoded_model, op) = rest.rsplit_once('/')?;
    if encoded_model.is_empty() {
        return None;
    }
    if matches!(op, "invoke" | "converse" | "converse-stream") {
        let model_id = percent_decode_simple(encoded_model);
        Some((model_id, op))
    } else {
        None
    }
}

fn percent_decode_simple(raw: &str) -> String {
    raw.replace("%3A", ":")
        .replace("%3a", ":")
        .replace("%2F", "/")
        .replace("%2f", "/")
}

fn is_sigv4_s3(req: &http::Request<Incoming>) -> bool {
    req.headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|auth| auth.contains("/s3/aws4_request"))
}

/// Gateway router for Amazon Bedrock Runtime (`bedrock-runtime`).
pub(crate) struct BedrockServiceRouter {
    provider: Arc<RustackBedrock>,
}

impl BedrockServiceRouter {
    pub(crate) fn new(provider: Arc<RustackBedrock>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for BedrockServiceRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::BedrockRuntime
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        if is_sigv4_s3(req) || *req.method() != Method::POST {
            return false;
        }
        let path = req.uri().path();
        parse_bedrock_path(path).is_some() || is_guardrail_apply_path(path)
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let path = req.uri().path().to_owned();
            let is_guardrail = is_guardrail_apply_path(&path);
            let parsed_model = parse_bedrock_path(&path);
            if !is_guardrail && parsed_model.is_none() {
                return Ok(http::Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .header("content-type", "application/json")
                    .body(gateway_body_from_string(
                        json!({ "message": "Invalid Bedrock Runtime path" }).to_string(),
                    ))
                    .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}"))));
            }
            let body_bytes = match Limited::new(req.into_body(), MAX_BEDROCK_BODY_BYTES)
                .collect()
                .await
            {
                Ok(collected) => collected.to_bytes(),
                Err(err) => {
                    return Ok(http::Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .header("content-type", "application/json")
                        .body(gateway_body_from_string(
                            json!({ "message": err.to_string() }).to_string(),
                        ))
                        .unwrap_or_else(|_| http::Response::new(gateway_body_from_string("{}"))));
                }
            };
            let body_json: Value = if body_bytes.is_empty() {
                json!({})
            } else {
                match serde_json::from_slice(&body_bytes) {
                    Ok(v) => v,
                    Err(err) => {
                        return Ok(http::Response::builder()
                            .status(StatusCode::BAD_REQUEST)
                            .header("content-type", "application/json")
                            .body(gateway_body_from_string(
                                json!({ "message": format!("Invalid JSON body: {err}") })
                                    .to_string(),
                            ))
                            .unwrap_or_else(|_| {
                                http::Response::new(gateway_body_from_string("{}"))
                            }));
                    }
                }
            };
            if is_guardrail {
                return Ok(handle_apply_guardrail(&body_json));
            }
            let Some((model_id, op)) = parsed_model else {
                return Ok(http::Response::new(gateway_body_from_string("{}")));
            };
            Ok(provider.handle_model_call(&model_id, op, &body_json).await)
        })
    }
}
