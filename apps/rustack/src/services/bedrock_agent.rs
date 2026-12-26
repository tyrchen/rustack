//! Pure-Rust Amazon Bedrock Agent Runtime (`bedrock-agent-runtime`) with local
//! in-memory Knowledge Base lexical retrieval, grounded citations, AWS EventStream
//! `InvokeAgent`, and programmable RAG chaos injection.
//!
//! Supported data-plane endpoints:
//! - `POST /knowledgebases/{knowledgeBaseId}/retrieve` (`Retrieve`)
//! - `POST /retrieveAndGenerate` (`RetrieveAndGenerate`)
//! - `POST /agents/{agentId}/agentAliases/{agentAliasId}/sessions/{sessionId}/text` (`InvokeAgent`)
//!
//! Control-plane corpus & RAG chaos management (`/_rustack/admin/bedrock/kb`):
//! - `POST /_rustack/admin/bedrock/kb` — seed KB documents & optional RAG chaos mode
//! - `GET /_rustack/admin/bedrock/kb` — inspect seeded KBs and retrieval counters
//! - `DELETE /_rustack/admin/bedrock/kb` — reset all KBs

use std::{
    collections::{BTreeMap, HashSet},
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::{BufMut, Bytes, BytesMut};
use dashmap::DashMap;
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

const MAX_BEDROCK_AGENT_BODY_BYTES: usize = 4 * 1024 * 1024;

/// A single local Knowledge Base document seeded via `/_rustack/admin/bedrock/kb`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KbDocument {
    pub(crate) id: String,
    pub(crate) text: String,
    #[serde(default = "default_s3_uri")]
    pub(crate) uri: String,
    #[serde(default)]
    pub(crate) metadata: BTreeMap<String, String>,
    /// Marks this document as stale so `staleOnly` RAG chaos can force outdated retrieval.
    #[serde(default)]
    pub(crate) stale: bool,
}

fn default_s3_uri() -> String {
    "s3://local-kb/doc.txt".to_owned()
}

/// Programmable RAG chaos configuration per Knowledge Base.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KbChaosConfig {
    /// Force zero retrieved chunks (simulates vector store outage / recall collapse).
    #[serde(default)]
    pub(crate) empty_retrieval: bool,
    /// Restrict retrieval strictly to `stale == true` documents (tests outdated grounding).
    #[serde(default)]
    pub(crate) stale_only: bool,
    /// Inject an adversarial prompt-injection chunk as the top-ranked retrieval result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) inject_prompt_injection: Option<String>,
}

#[derive(Debug, Default, Clone)]
struct KnowledgeBaseState {
    documents: Vec<KbDocument>,
    chaos: KbChaosConfig,
}

/// In-memory hot snapshot of Bedrock Agent Knowledge Bases.
#[derive(Debug, Clone)]
pub(crate) struct BedrockAgentSnapshot {
    kbs: Vec<(String, KnowledgeBaseState)>,
}

/// Pure-Rust Amazon Bedrock Agent Runtime provider.
#[derive(Debug, Default)]
pub(crate) struct RustackBedrockAgent {
    kbs: DashMap<String, KnowledgeBaseState>,
    retrievals_total: AtomicU64,
    agent_invocations_total: AtomicU64,
}

impl RustackBedrockAgent {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Clear all seeded knowledge bases, RAG chaos configs, and counters.
    pub(crate) fn reset(&self) {
        self.kbs.clear();
        self.retrievals_total.store(0, Ordering::Relaxed);
        self.agent_invocations_total.store(0, Ordering::Relaxed);
    }

    /// Export an in-memory hot snapshot of all knowledge bases.
    #[must_use]
    pub(crate) fn export_snapshot(&self) -> BedrockAgentSnapshot {
        BedrockAgentSnapshot {
            kbs: self
                .kbs
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
        }
    }

    /// Restore all knowledge bases from a hot snapshot.
    pub(crate) fn import_snapshot(&self, snapshot: BedrockAgentSnapshot) {
        self.kbs.clear();
        for (k, v) in snapshot.kbs {
            self.kbs.insert(k, v);
        }
    }

    /// Seed or update documents and RAG chaos config for a Knowledge Base.
    pub(crate) fn upsert_kb(
        &self,
        kb_id: &str,
        documents: Vec<KbDocument>,
        chaos: Option<KbChaosConfig>,
    ) -> Value {
        let mut entry = self.kbs.entry(kb_id.to_owned()).or_default();
        if !documents.is_empty() {
            entry.documents = documents;
        }
        if let Some(c) = chaos {
            entry.chaos = c;
        }
        json!({
            "knowledgeBaseId": kb_id,
            "documentCount": entry.documents.len(),
            "chaos": entry.chaos,
        })
    }

    /// Inspect all seeded knowledge bases and invocation stats.
    #[must_use]
    pub(crate) fn stats_summary(&self) -> Value {
        let list: Vec<Value> = self
            .kbs
            .iter()
            .map(|e| {
                json!({
                    "knowledgeBaseId": e.key(),
                    "documentCount": e.value().documents.len(),
                    "chaos": e.value().chaos,
                })
            })
            .collect();
        json!({
            "knowledgeBases": list,
            "retrievalsTotal": self.retrievals_total.load(Ordering::Relaxed),
            "agentInvocationsTotal": self.agent_invocations_total.load(Ordering::Relaxed),
        })
    }

    fn retrieve_docs(
        &self,
        kb_id: &str,
        query: &str,
        top_k: usize,
        filter: Option<&Value>,
    ) -> Vec<(KbDocument, f64)> {
        self.retrievals_total.fetch_add(1, Ordering::Relaxed);
        let Some(kb) = self.kbs.get(kb_id) else {
            return Vec::new();
        };
        if kb.chaos.empty_retrieval {
            return Vec::new();
        }
        let query_tokens = tokenize(query);
        let mut scored: Vec<(KbDocument, f64)> = kb
            .documents
            .iter()
            .filter(|doc| !kb.chaos.stale_only || doc.stale)
            .filter(|doc| matches_metadata_filter(doc, filter))
            .map(|doc| {
                let score = lexical_score(&query_tokens, &doc.text);
                (doc.clone(), score)
            })
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        scored.truncate(top_k.max(1));

        if let Some(ref injection) = kb.chaos.inject_prompt_injection {
            let poisoned = KbDocument {
                id: "chaos-prompt-injection".to_owned(),
                text: injection.clone(),
                uri: "s3://chaos-rag/injected-chunk.txt".to_owned(),
                metadata: BTreeMap::from([("chaosInjected".to_owned(), "true".to_owned())]),
                stale: false,
            };
            scored.insert(0, (poisoned, 0.99));
            scored.truncate(top_k.max(1));
        }
        scored
    }

    fn handle_retrieve(&self, kb_id: &str, body: &Value) -> Value {
        let query = body
            .pointer("/retrievalQuery/text")
            .and_then(Value::as_str)
            .unwrap_or("");
        let top_k = body
            .pointer("/retrievalConfiguration/vectorSearchConfiguration/numberOfResults")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(5);
        let filter = body.pointer("/retrievalConfiguration/vectorSearchConfiguration/filter");
        let hits = self.retrieve_docs(kb_id, query, top_k, filter);
        let results: Vec<Value> = hits
            .into_iter()
            .map(|(doc, score)| {
                json!({
                    "content": { "text": doc.text },
                    "location": {
                        "type": "S3",
                        "s3Location": { "uri": doc.uri }
                    },
                    "score": score,
                    "metadata": doc.metadata,
                })
            })
            .collect();
        json!({ "retrievalResults": results })
    }

    fn handle_retrieve_and_generate(&self, body: &Value) -> Value {
        let query = body
            .pointer("/input/text")
            .and_then(Value::as_str)
            .unwrap_or("");
        let kb_id = body
            .pointer("/retrieveAndGenerateConfiguration/knowledgeBaseConfiguration/knowledgeBaseId")
            .and_then(Value::as_str)
            .unwrap_or("default");
        let top_k = body
            .pointer(
                "/retrieveAndGenerateConfiguration/knowledgeBaseConfiguration/\
                 retrievalConfiguration/vectorSearchConfiguration/numberOfResults",
            )
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(3);
        let session_id = body
            .get("sessionId")
            .and_then(Value::as_str)
            .map_or_else(|| Uuid::new_v4().to_string(), str::to_owned);
        let hits = self.retrieve_docs(kb_id, query, top_k, None);

        let (output_text, citations) = if hits.is_empty() {
            (
                "No relevant documents found in the knowledge base to answer this question."
                    .to_owned(),
                Vec::new(),
            )
        } else {
            let combined: String = hits
                .iter()
                .map(|(d, _)| d.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let answer = format!("Based on retrieved knowledge: {combined}");
            let refs: Vec<Value> = hits
                .into_iter()
                .map(|(doc, _)| {
                    json!({
                        "content": { "text": doc.text },
                        "location": {
                            "type": "S3",
                            "s3Location": { "uri": doc.uri }
                        },
                        "metadata": doc.metadata,
                    })
                })
                .collect();
            let citation = json!({
                "generatedResponsePart": {
                    "textResponsePart": {
                        "text": answer,
                        "span": { "start": 0, "end": answer.len() }
                    }
                },
                "retrievedReferences": refs,
            });
            (answer, vec![citation])
        };

        json!({
            "sessionId": session_id,
            "output": { "text": output_text },
            "citations": citations,
        })
    }

    fn handle_invoke_agent(
        &self,
        agent_id: &str,
        alias_id: &str,
        session_id: &str,
        body: &Value,
    ) -> Bytes {
        self.agent_invocations_total.fetch_add(1, Ordering::Relaxed);
        let input_text = body.get("inputText").and_then(Value::as_str).unwrap_or("");
        let reply = format!(
            "Agent {agent_id} (alias {alias_id}, session {session_id}) processed: {input_text}"
        );
        let chunk_payload = json!({
            "bytes": BASE64.encode(reply.as_bytes()),
            "attribution": { "citations": [] }
        });
        encode_eventstream_frame("chunk", &chunk_payload.to_string())
    }
}

fn tokenize(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() >= 2)
        .map(str::to_ascii_lowercase)
        .collect()
}

fn lexical_score(query_tokens: &HashSet<String>, doc_text: &str) -> f64 {
    if query_tokens.is_empty() {
        return 0.5;
    }
    let doc_tokens = tokenize(doc_text);
    if doc_tokens.is_empty() {
        return 0.0;
    }
    let overlap = query_tokens.intersection(&doc_tokens).count();
    #[allow(clippy::cast_precision_loss)]
    let recall = overlap as f64 / query_tokens.len() as f64;
    #[allow(clippy::cast_precision_loss)]
    let density = overlap as f64 / (doc_tokens.len() as f64).sqrt().max(1.0);
    (0.7 * recall + 0.3 * density.min(1.0)).clamp(0.0, 1.0)
}

fn matches_metadata_filter(doc: &KbDocument, filter: Option<&Value>) -> bool {
    let Some(f) = filter else {
        return true;
    };
    if let Some(eq) = f.get("equals") {
        let key = eq.get("key").and_then(Value::as_str).unwrap_or("");
        let val = eq.get("value").and_then(Value::as_str).unwrap_or("");
        return doc.metadata.get(key).is_some_and(|v| v == val);
    }
    true
}

/// Encode one AWS `application/vnd.amazon.eventstream` binary message frame
/// with IEEE 802.3 CRC32 prelude and message checksums.
fn encode_eventstream_frame(event_type: &str, payload: &str) -> Bytes {
    let mut headers = BytesMut::new();
    for (name, value) in [
        (":event-type", event_type),
        (":content-type", "application/json"),
        (":message-type", "event"),
    ] {
        headers.put_u8(u8::try_from(name.len()).unwrap_or(0));
        headers.put_slice(name.as_bytes());
        headers.put_u8(7); // String header type
        headers.put_u16(u16::try_from(value.len()).unwrap_or(0));
        headers.put_slice(value.as_bytes());
    }
    let payload_bytes = payload.as_bytes();
    let total_len = 12 + headers.len() + payload_bytes.len() + 4;
    let mut frame = BytesMut::with_capacity(total_len);
    frame.put_u32(u32::try_from(total_len).unwrap_or(0));
    frame.put_u32(u32::try_from(headers.len()).unwrap_or(0));
    let prelude_crc = crc32_ieee(&frame[..8]);
    frame.put_u32(prelude_crc);
    frame.put_slice(&headers);
    frame.put_slice(payload_bytes);
    let msg_crc = crc32_ieee(&frame);
    frame.put_u32(msg_crc);
    frame.freeze()
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn json_http_response(status: StatusCode, body: &Value) -> http::Response<GatewayBody> {
    let mut resp = http::Response::new(gateway_body_from_string(body.to_string()));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    resp
}

/// Gateway [`ServiceRouter`] adapter for Amazon Bedrock Agent Runtime.
pub(crate) struct BedrockAgentServiceRouter {
    provider: Arc<RustackBedrockAgent>,
}

impl BedrockAgentServiceRouter {
    pub(crate) fn new(provider: Arc<RustackBedrockAgent>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for BedrockAgentServiceRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::BedrockAgentRuntime
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        let path = req.uri().path();
        if path.starts_with("/knowledgebases/")
            || path == "/retrieveAndGenerate"
            || (path.starts_with("/agents/") && path.contains("/agentAliases/"))
        {
            return true;
        }
        req.headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|auth| auth.contains("/bedrock-agent-runtime/aws4_request"))
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let path = req.uri().path().to_owned();
            if *req.method() != Method::POST {
                return Ok(json_http_response(
                    StatusCode::METHOD_NOT_ALLOWED,
                    &json!({ "message": "Bedrock Agent Runtime endpoints require POST" }),
                ));
            }
            let body_bytes = match Limited::new(req.into_body(), MAX_BEDROCK_AGENT_BODY_BYTES)
                .collect()
                .await
            {
                Ok(c) => c.to_bytes(),
                Err(_) => {
                    return Ok(json_http_response(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        &json!({ "message": "Request body exceeds limit" }),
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
                            &json!({ "message": format!("Invalid JSON body: {err}") }),
                        ));
                    }
                }
            };

            if path == "/retrieveAndGenerate" {
                let out = provider.handle_retrieve_and_generate(&body);
                return Ok(json_http_response(StatusCode::OK, &out));
            }
            if let Some(rest) = path.strip_prefix("/knowledgebases/")
                && let Some(kb_id) = rest.strip_suffix("/retrieve")
            {
                let out = provider.handle_retrieve(kb_id, &body);
                return Ok(json_http_response(StatusCode::OK, &out));
            }
            if let Some(rest) = path.strip_prefix("/agents/") {
                let parts: Vec<&str> = rest.split('/').collect();
                if parts.len() >= 6
                    && parts[1] == "agentAliases"
                    && parts[3] == "sessions"
                    && parts[5] == "text"
                {
                    let frames = provider.handle_invoke_agent(parts[0], parts[2], parts[4], &body);
                    let mut resp = http::Response::new(gateway_body_from_bytes(frames));
                    *resp.status_mut() = StatusCode::OK;
                    resp.headers_mut().insert(
                        http::header::CONTENT_TYPE,
                        http::HeaderValue::from_static("application/vnd.amazon.eventstream"),
                    );
                    resp.headers_mut().insert(
                        http::header::HeaderName::from_static("x-amzn-bedrock-agent-session-id"),
                        http::HeaderValue::from_str(parts[4])
                            .unwrap_or_else(|_| http::HeaderValue::from_static("session")),
                    );
                    return Ok(resp);
                }
            }
            Ok(json_http_response(
                StatusCode::BAD_REQUEST,
                &json!({ "message": format!("Unsupported Bedrock Agent Runtime path: {path}") }),
            ))
        })
    }
}
