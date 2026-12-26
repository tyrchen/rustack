//! Amazon `EventBridge` Pipes (`pipes`) pure-Rust REST-JSON implementation.
//!
//! Supported operations (`/v1/pipes`, `/v1/pipes/{Name}`, `/v1/pipes/{Name}/start`, `/stop`):
//! - `CreatePipe`
//! - `DescribePipe`
//! - `ListPipes`
//! - `UpdatePipe`
//! - `DeletePipe`
//! - `StartPipe`
//! - `StopPipe`
//!
//! Connects real local SQS sources -> `FilterCriteria` JSON pattern matching ->
//! optional Lambda `Enrichment` -> real local SQS / SNS / EventBridge / Firehose targets.
//! Partial batch failures leave failed messages un-deleted in SQS so DLQ/retry semantics
//! are preserved end-to-end.

use std::{
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
};

use dashmap::DashMap;
use http::{Method, StatusCode};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use rustack_core::{ServiceId, clock::global as sim_clock};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    service::{GatewayBody, ServiceRouter, gateway_body_from_string},
    services::firehose::RustackFirehose,
};

const MAX_PIPES_BODY_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone)]
struct PipeRecord {
    name: String,
    arn: String,
    source: String,
    target: String,
    enrichment: Option<String>,
    role_arn: String,
    desired_state: String,
    current_state: String,
    filter_patterns: Vec<Value>,
    #[cfg_attr(not(feature = "sqs"), allow(dead_code))]
    batch_size: i32,
    created_at_secs: i64,
    last_modified_secs: i64,
    delivered_count: u64,
    filtered_out_count: u64,
    enrichment_errors: u64,
}

/// Summary view exposed to control-plane & Chaos Studio UI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PipeSummary {
    pub(crate) name: String,
    pub(crate) state: String,
    pub(crate) source: String,
    pub(crate) target: String,
    pub(crate) enrichment: Option<String>,
    pub(crate) delivered_count: u64,
    pub(crate) filtered_out_count: u64,
    pub(crate) enrichment_errors: u64,
}

/// Pure-Rust Amazon `EventBridge` Pipes runtime provider.
/// In-memory hot snapshot of EventBridge Pipes definitions.
#[derive(Debug, Clone)]
pub(crate) struct PipesSnapshot {
    pipes: Vec<(String, PipeRecord)>,
}

pub(crate) struct RustackPipes {
    region: String,
    account_id: String,
    pipes: DashMap<String, PipeRecord>,
    #[cfg(feature = "sqs")]
    sqs: OnceLock<Arc<rustack_sqs_core::provider::RustackSqs>>,
    #[cfg(feature = "sns")]
    sns: OnceLock<Arc<rustack_sns_core::provider::RustackSns>>,
    #[cfg(feature = "events")]
    events: OnceLock<Arc<rustack_events_core::provider::RustackEvents>>,
    #[cfg(feature = "lambda")]
    lambda: OnceLock<Arc<rustack_lambda_core::provider::RustackLambda>>,
    firehose: OnceLock<Arc<RustackFirehose>>,
}

impl std::fmt::Debug for RustackPipes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustackPipes")
            .field("pipe_count", &self.pipes.len())
            .finish_non_exhaustive()
    }
}

impl RustackPipes {
    pub(crate) fn new(region: String, account_id: String) -> Self {
        Self {
            region,
            account_id,
            pipes: DashMap::new(),
            #[cfg(feature = "sqs")]
            sqs: OnceLock::new(),
            #[cfg(feature = "sns")]
            sns: OnceLock::new(),
            #[cfg(feature = "events")]
            events: OnceLock::new(),
            #[cfg(feature = "lambda")]
            lambda: OnceLock::new(),
            firehose: OnceLock::new(),
        }
    }

    #[cfg(feature = "sqs")]
    pub(crate) fn attach_sqs(&self, sqs: Arc<rustack_sqs_core::provider::RustackSqs>) {
        let _ = self.sqs.set(sqs);
    }

    #[cfg(feature = "sns")]
    pub(crate) fn attach_sns(&self, sns: Arc<rustack_sns_core::provider::RustackSns>) {
        let _ = self.sns.set(sns);
    }

    #[cfg(feature = "events")]
    pub(crate) fn attach_events(&self, events: Arc<rustack_events_core::provider::RustackEvents>) {
        let _ = self.events.set(events);
    }

    #[cfg(feature = "lambda")]
    pub(crate) fn attach_lambda(&self, lambda: Arc<rustack_lambda_core::provider::RustackLambda>) {
        let _ = self.lambda.set(lambda);
    }

    pub(crate) fn attach_firehose(&self, firehose: Arc<RustackFirehose>) {
        let _ = self.firehose.set(firehose);
    }

    /// Clear all pipes (`POST /_rustack/admin/reset`).
    pub(crate) fn reset(&self) {
        self.pipes.clear();
    }

    pub(crate) fn export_snapshot(&self) -> PipesSnapshot {
        PipesSnapshot {
            pipes: self
                .pipes
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
        }
    }

    pub(crate) fn import_snapshot(&self, snapshot: PipesSnapshot) {
        self.pipes.clear();
        for (k, v) in snapshot.pipes {
            self.pipes.insert(k, v);
        }
    }

    /// Snapshot summary of all pipes for Inspector / Chaos Studio.
    pub(crate) fn snapshot_pipes(&self) -> Vec<PipeSummary> {
        let mut out: Vec<PipeSummary> = self
            .pipes
            .iter()
            .map(|e| {
                let p = e.value();
                PipeSummary {
                    name: p.name.clone(),
                    state: p.current_state.clone(),
                    source: p.source.clone(),
                    target: p.target.clone(),
                    enrichment: p.enrichment.clone(),
                    delivered_count: p.delivered_count,
                    filtered_out_count: p.filtered_out_count,
                    enrichment_errors: p.enrichment_errors,
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Poll all `RUNNING` pipes once: pull from SQS source -> filter -> enrich -> deliver to
    /// target.
    #[cfg_attr(
        not(feature = "sqs"),
        allow(clippy::unused_async, clippy::unused_async_trait_impl)
    )]
    pub(crate) async fn poll_running_pipes(&self) -> usize {
        let active: Vec<PipeRecord> = self
            .pipes
            .iter()
            .filter(|e| e.value().current_state == "RUNNING")
            .map(|e| e.value().clone())
            .collect();
        #[cfg_attr(not(feature = "sqs"), allow(unused_mut))]
        let mut total_delivered = 0usize;
        for pipe in active {
            #[cfg(feature = "sqs")]
            {
                total_delivered += self.poll_single_sqs_pipe(&pipe).await;
            }
            #[cfg(not(feature = "sqs"))]
            {
                let _ = pipe;
            }
        }
        total_delivered
    }

    #[cfg(feature = "sqs")]
    async fn poll_single_sqs_pipe(&self, pipe: &PipeRecord) -> usize {
        let Some(sqs) = self.sqs.get() else {
            return 0;
        };
        if !pipe.source.starts_with("arn:aws:sqs:") {
            return 0;
        }
        let Ok(queue_url) = sqs.queue_url_for_arn(&pipe.source) else {
            return 0;
        };
        let Ok(received) = sqs
            .receive_message(rustack_sqs_model::input::ReceiveMessageInput {
                queue_url: queue_url.clone(),
                max_number_of_messages: Some(pipe.batch_size.clamp(1, 10)),
                ..Default::default()
            })
            .await
        else {
            return 0;
        };

        let mut delivered = 0usize;
        for msg in received.messages {
            let body_str = msg.body.clone().unwrap_or_default();
            let receipt_handle = msg.receipt_handle.clone().unwrap_or_default();
            let envelope = json!({
                "messageId": msg.message_id,
                "body": body_str,
                "eventSource": "aws:sqs",
                "eventSourceARN": pipe.source,
            });
            if !matches_filter_criteria(&pipe.filter_patterns, &envelope, &body_str) {
                if let Some(mut entry) = self.pipes.get_mut(&pipe.name) {
                    entry.value_mut().filtered_out_count += 1;
                }
                if !receipt_handle.is_empty() {
                    let _ = sqs
                        .delete_message(rustack_sqs_model::input::DeleteMessageInput {
                            queue_url: queue_url.clone(),
                            receipt_handle,
                        })
                        .await;
                }
                continue;
            }

            let enriched = if let Some(ref enrich_arn) = pipe.enrichment {
                if let Ok(out) = self.invoke_enrichment(enrich_arn, &body_str).await {
                    out
                } else {
                    if let Some(mut entry) = self.pipes.get_mut(&pipe.name) {
                        entry.value_mut().enrichment_errors += 1;
                    }
                    // Leave message in SQS (partial batch failure semantics).
                    continue;
                }
            } else {
                body_str
            };

            if self.deliver_to_target(&pipe.target, &enriched).await {
                delivered += 1;
                if let Some(mut entry) = self.pipes.get_mut(&pipe.name) {
                    entry.value_mut().delivered_count += 1;
                }
                if !receipt_handle.is_empty() {
                    let _ = sqs
                        .delete_message(rustack_sqs_model::input::DeleteMessageInput {
                            queue_url: queue_url.clone(),
                            receipt_handle,
                        })
                        .await;
                }
            }
        }
        delivered
    }

    #[cfg(feature = "sqs")]
    #[cfg_attr(not(feature = "lambda"), allow(clippy::unused_async))]
    async fn invoke_enrichment(&self, enrich_arn: &str, payload: &str) -> Result<String, ()> {
        #[cfg(feature = "lambda")]
        if enrich_arn.starts_with("arn:aws:lambda:")
            && let Some(lambda) = self.lambda.get()
        {
            let fn_name = enrich_arn
                .rsplit_once(":function:")
                .map_or(enrich_arn, |(_, tail)| tail)
                .to_owned();
            return match lambda
                .invoke(
                    &fn_name,
                    None,
                    payload.as_bytes(),
                    rustack_lambda_core::provider::InvokeKind::RequestResponse,
                )
                .await
            {
                Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(resp))
                    if resp.function_error.is_none() =>
                {
                    Ok(String::from_utf8_lossy(&resp.payload).into_owned())
                }
                _ => Err(()),
            };
        }
        let _ = enrich_arn;
        Ok(payload.to_owned())
    }

    #[cfg(feature = "sqs")]
    async fn deliver_to_target(&self, target_arn: &str, payload: &str) -> bool {
        if target_arn.starts_with("arn:aws:sqs:")
            && let Some(sqs) = self.sqs.get()
            && let Ok(queue_url) = sqs.queue_url_for_arn(target_arn)
        {
            return sqs
                .send_message(rustack_sqs_model::input::SendMessageInput {
                    queue_url,
                    message_body: payload.to_owned(),
                    ..Default::default()
                })
                .await
                .is_ok();
        }
        #[cfg(feature = "sns")]
        if target_arn.starts_with("arn:aws:sns:")
            && let Some(sns) = self.sns.get()
        {
            return sns
                .publish(rustack_sns_model::input::PublishInput {
                    topic_arn: Some(target_arn.to_owned()),
                    message: payload.to_owned(),
                    ..Default::default()
                })
                .await
                .is_ok();
        }
        #[cfg(feature = "events")]
        if target_arn.starts_with("arn:aws:events:")
            && let Some(events) = self.events.get()
        {
            let bus_name = target_arn
                .rsplit_once('/')
                .map_or("default", |(_, tail)| tail)
                .to_owned();
            return events
                .handle_put_events(&rustack_events_model::input::PutEventsInput {
                    entries: vec![rustack_events_model::input::PutEventsRequestEntry {
                        event_bus_name: Some(bus_name),
                        source: Some("aws.pipes".to_owned()),
                        detail_type: Some("PipeEvent".to_owned()),
                        detail: Some(payload.to_owned()),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .is_ok();
        }
        if target_arn.starts_with("arn:aws:firehose:")
            && let Some(firehose) = self.firehose.get()
        {
            let stream_name = target_arn
                .rsplit_once('/')
                .map_or(target_arn, |(_, tail)| tail);
            return firehose
                .ingest_raw_record(stream_name, payload.as_bytes().to_vec())
                .await;
        }
        false
    }

    async fn handle_request(
        &self,
        method: &Method,
        path: &str,
        body: &Value,
    ) -> (StatusCode, Value) {
        let trimmed = path.trim_matches('/');
        let segs: Vec<&str> = trimmed.split('/').collect();
        match (method, segs.as_slice()) {
            (&Method::GET, ["v1", "pipes"]) => self.list_pipes(),
            (&Method::POST, ["v1", "pipes", name]) => self.create_pipe(name, body),
            (&Method::GET, ["v1", "pipes", name]) => self.describe_pipe(name),
            (&Method::PUT, ["v1", "pipes", name]) => self.update_pipe(name, body),
            (&Method::DELETE, ["v1", "pipes", name]) => self.delete_pipe(name),
            (&Method::POST, ["v1", "pipes", name, "start"]) => self.set_pipe_state(name, "RUNNING"),
            (&Method::POST, ["v1", "pipes", name, "stop"]) => self.set_pipe_state(name, "STOPPED"),
            (&Method::POST, ["v1", "pipes", name, "poll"]) => {
                if !self.pipes.contains_key(*name) {
                    return err_json(StatusCode::NOT_FOUND, "NotFoundException", "Pipe not found");
                }
                let delivered = self.poll_running_pipes().await;
                (
                    StatusCode::OK,
                    json!({ "Name": name, "Delivered": delivered }),
                )
            }
            _ => err_json(
                StatusCode::NOT_FOUND,
                "NotFoundException",
                "Unknown Pipes path",
            ),
        }
    }

    fn create_pipe(&self, name: &str, body: &Value) -> (StatusCode, Value) {
        if self.pipes.contains_key(name) {
            return err_json(
                StatusCode::CONFLICT,
                "ConflictException",
                &format!("Pipe '{name}' already exists"),
            );
        }
        let Some(source) = body.get("Source").and_then(Value::as_str) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "ValidationException",
                "Source is required",
            );
        };
        let Some(target) = body.get("Target").and_then(Value::as_str) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "ValidationException",
                "Target is required",
            );
        };
        let desired = body
            .get("DesiredState")
            .and_then(Value::as_str)
            .unwrap_or("RUNNING")
            .to_owned();
        let now = sim_clock().now_secs();
        let arn = format!(
            "arn:aws:pipes:{}:{}:pipe/{name}",
            self.region, self.account_id
        );
        let record = PipeRecord {
            name: name.to_owned(),
            arn: arn.clone(),
            source: source.to_owned(),
            target: target.to_owned(),
            enrichment: body
                .get("Enrichment")
                .and_then(Value::as_str)
                .map(str::to_owned),
            role_arn: body
                .get("RoleArn")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            desired_state: desired.clone(),
            current_state: desired.clone(),
            filter_patterns: extract_filter_patterns(body),
            batch_size: body
                .pointer("/SourceParameters/SqsQueueParameters/BatchSize")
                .and_then(Value::as_i64)
                .map_or(10, |v| i32::try_from(v).unwrap_or(10).clamp(1, 10)),
            created_at_secs: now,
            last_modified_secs: now,
            delivered_count: 0,
            filtered_out_count: 0,
            enrichment_errors: 0,
        };
        self.pipes.insert(name.to_owned(), record);
        (
            StatusCode::OK,
            json!({
                "Arn": arn,
                "Name": name,
                "DesiredState": desired,
                "CurrentState": desired,
                "CreationTime": now,
                "LastModifiedTime": now,
            }),
        )
    }

    fn describe_pipe(&self, name: &str) -> (StatusCode, Value) {
        let Some(entry) = self.pipes.get(name) else {
            return err_json(StatusCode::NOT_FOUND, "NotFoundException", "Pipe not found");
        };
        let p = entry.value();
        (
            StatusCode::OK,
            json!({
                "Arn": p.arn,
                "Name": p.name,
                "Source": p.source,
                "Target": p.target,
                "Enrichment": p.enrichment,
                "RoleArn": p.role_arn,
                "DesiredState": p.desired_state,
                "CurrentState": p.current_state,
                "CreationTime": p.created_at_secs,
                "LastModifiedTime": p.last_modified_secs,
            }),
        )
    }

    fn list_pipes(&self) -> (StatusCode, Value) {
        let mut items: Vec<Value> = self
            .pipes
            .iter()
            .map(|e| {
                let p = e.value();
                json!({
                    "Name": p.name,
                    "Arn": p.arn,
                    "DesiredState": p.desired_state,
                    "CurrentState": p.current_state,
                    "Source": p.source,
                    "Target": p.target,
                    "Enrichment": p.enrichment,
                    "CreationTime": p.created_at_secs,
                    "LastModifiedTime": p.last_modified_secs,
                })
            })
            .collect();
        items.sort_by(|a, b| a["Name"].as_str().cmp(&b["Name"].as_str()));
        (StatusCode::OK, json!({ "Pipes": items }))
    }

    fn update_pipe(&self, name: &str, body: &Value) -> (StatusCode, Value) {
        let Some(mut entry) = self.pipes.get_mut(name) else {
            return err_json(StatusCode::NOT_FOUND, "NotFoundException", "Pipe not found");
        };
        let p = entry.value_mut();
        if let Some(t) = body.get("Target").and_then(Value::as_str) {
            t.clone_into(&mut p.target);
        }
        if let Some(e) = body.get("Enrichment").and_then(Value::as_str) {
            p.enrichment = if e.is_empty() {
                None
            } else {
                Some(e.to_owned())
            };
        }
        if let Some(d) = body.get("DesiredState").and_then(Value::as_str) {
            d.clone_into(&mut p.desired_state);
            d.clone_into(&mut p.current_state);
        }
        if body.get("SourceParameters").is_some() {
            p.filter_patterns = extract_filter_patterns(body);
        }
        p.last_modified_secs = sim_clock().now_secs();
        (
            StatusCode::OK,
            json!({
                "Arn": p.arn,
                "Name": p.name,
                "DesiredState": p.desired_state,
                "CurrentState": p.current_state,
                "CreationTime": p.created_at_secs,
                "LastModifiedTime": p.last_modified_secs,
            }),
        )
    }

    fn delete_pipe(&self, name: &str) -> (StatusCode, Value) {
        let Some((_, p)) = self.pipes.remove(name) else {
            return err_json(StatusCode::NOT_FOUND, "NotFoundException", "Pipe not found");
        };
        (
            StatusCode::OK,
            json!({
                "Arn": p.arn,
                "Name": p.name,
                "DesiredState": "DELETED",
                "CurrentState": "DELETING",
                "CreationTime": p.created_at_secs,
                "LastModifiedTime": sim_clock().now_secs(),
            }),
        )
    }

    fn set_pipe_state(&self, name: &str, state: &str) -> (StatusCode, Value) {
        let Some(mut entry) = self.pipes.get_mut(name) else {
            return err_json(StatusCode::NOT_FOUND, "NotFoundException", "Pipe not found");
        };
        let p = entry.value_mut();
        state.clone_into(&mut p.desired_state);
        state.clone_into(&mut p.current_state);
        p.last_modified_secs = sim_clock().now_secs();
        (
            StatusCode::OK,
            json!({
                "Arn": p.arn,
                "Name": p.name,
                "DesiredState": p.desired_state,
                "CurrentState": p.current_state,
                "CreationTime": p.created_at_secs,
                "LastModifiedTime": p.last_modified_secs,
            }),
        )
    }
}

fn extract_filter_patterns(body: &Value) -> Vec<Value> {
    body.pointer("/SourceParameters/FilterCriteria/Filters")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    f.get("Pattern")
                        .and_then(Value::as_str)
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(feature = "sqs")]
fn matches_filter_criteria(patterns: &[Value], envelope: &Value, body_str: &str) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let parsed_body = serde_json::from_str::<Value>(body_str).ok();
    let mut candidate = envelope.clone();
    if let (Some(obj), Some(b)) = (candidate.as_object_mut(), parsed_body) {
        obj.insert("body".to_owned(), b);
    }
    patterns
        .iter()
        .any(|pat| json_pattern_matches(pat, &candidate))
}

#[cfg(feature = "sqs")]
fn json_pattern_matches(pattern: &Value, actual: &Value) -> bool {
    match pattern {
        Value::Object(map) => {
            let Some(actual_obj) = actual.as_object() else {
                return false;
            };
            map.iter().all(|(k, expected)| {
                actual_obj
                    .get(k)
                    .is_some_and(|act| json_pattern_matches(expected, act))
            })
        }
        Value::Array(allowed) => allowed.iter().any(|item| {
            if let Some(obj) = item.as_object()
                && let Some(prefix) = obj.get("prefix").and_then(Value::as_str)
            {
                return actual.as_str().is_some_and(|s| s.starts_with(prefix));
            }
            item == actual
        }),
        other => other == actual,
    }
}

fn err_json(status: StatusCode, code: &str, msg: &str) -> (StatusCode, Value) {
    (status, json!({ "__type": code, "message": msg }))
}

/// Gateway [`ServiceRouter`] adapter for Amazon `EventBridge` Pipes (`pipes`).
pub(crate) struct PipesServiceRouter {
    provider: Arc<RustackPipes>,
}

impl PipesServiceRouter {
    pub(crate) fn new(provider: Arc<RustackPipes>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for PipesServiceRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::Pipes
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        let p = req.uri().path();
        p == "/v1/pipes" || p.starts_with("/v1/pipes/")
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        let method = req.method().clone();
        let path = req.uri().path().to_owned();
        Box::pin(async move {
            let Ok(collected) = Limited::new(req.into_body(), MAX_PIPES_BODY_BYTES)
                .collect()
                .await
            else {
                let mut r = http::Response::new(gateway_body_from_string(
                    r#"{"message":"request body too large"}"#,
                ));
                *r.status_mut() = StatusCode::PAYLOAD_TOO_LARGE;
                return Ok(r);
            };
            let raw = collected.to_bytes();
            let body: Value = if raw.is_empty() {
                json!({})
            } else {
                serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}))
            };
            let (status, payload) = provider.handle_request(&method, &path, &body).await;
            let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned());
            let mut resp = http::Response::new(gateway_body_from_string(text));
            *resp.status_mut() = status;
            resp.headers_mut().insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            );
            Ok(resp)
        })
    }
}
