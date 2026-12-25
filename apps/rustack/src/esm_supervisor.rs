//! Background Lambda Event Source Mapping (ESM) supervisor.
//!
//! Polls enabled [`EventSourceMappingRecord`]s for SQS queues and DynamoDB
//! Streams, delivers AWS-formatted batch events to target Lambda functions,
//! honors `ReportBatchItemFailures` and `BisectBatchOnFunctionError`, and stops
//! cleanly during server quiescence and shutdown.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use rustack_core::faults::{FaultAction, FaultContext, FaultRegistry};
use rustack_lambda_core::{
    provider::{InvokeKind, RustackLambda},
    storage::EventSourceMappingRecord,
};
use serde::Deserialize;
use tokio::runtime::Handle;
use tracing::{debug, warn};

/// Owned handle to the background ESM polling task.
pub(crate) struct EsmSupervisorHandle {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchItemFailuresResponse {
    #[serde(default)]
    batch_item_failures: Vec<BatchItemFailure>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchItemFailure {
    item_identifier: String,
}

impl EsmSupervisorHandle {
    /// Start the background ESM polling supervisor if a Tokio runtime is active.
    pub(crate) fn start(
        lambda: Arc<RustackLambda>,
        faults: Arc<FaultRegistry>,
        #[cfg(feature = "sqs")] sqs: Option<Arc<rustack_sqs_core::provider::RustackSqs>>,
        #[cfg(feature = "dynamodbstreams")] streams: Option<
            Arc<rustack_dynamodbstreams_core::storage::StreamStore>,
        >,
        #[cfg(feature = "kinesis")] kinesis: Option<
            Arc<rustack_kinesis_core::provider::RustackKinesis>,
        >,
    ) -> Option<Self> {
        let handle = Handle::try_current().ok()?;
        let (stop, mut rx) = tokio::sync::watch::channel(false);
        let task = handle.spawn(async move {
            let mut stream_cursors: HashMap<String, u64> = HashMap::new();
            #[cfg(feature = "kinesis")]
            let mut kinesis_iterators: HashMap<(String, String), String> = HashMap::new();
            let mut ticker = tokio::time::interval(Duration::from_millis(100));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                tokio::select! {
                    biased;
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        let mappings = lambda.esm_store().list(None, None);
                        for esm in mappings {
                            if *rx.borrow() {
                                return;
                            }
                            if !esm.enabled {
                                continue;
                            }
                            #[cfg(feature = "sqs")]
                            if esm.event_source_arn.contains(":sqs:") {
                                if let Some(ref sqs) = sqs {
                                    poll_sqs_esm(&lambda, sqs, &esm, &faults).await;
                                }
                                continue;
                            }
                            #[cfg(feature = "dynamodbstreams")]
                            if esm.event_source_arn.contains(":dynamodb:") {
                                if let Some(ref store) = streams {
                                    poll_ddb_stream_esm(&lambda, store, &esm, &mut stream_cursors, &faults).await;
                                }
                                continue;
                            }
                            #[cfg(feature = "kinesis")]
                            if esm.event_source_arn.contains(":kinesis:") {
                                if let Some(ref kin) = kinesis {
                                    poll_kinesis_esm(&lambda, kin, &esm, &mut kinesis_iterators, &faults).await;
                                }
                            }
                        }
                    }
                }
            }
        });
        Some(Self {
            stop,
            task: tokio::sync::Mutex::new(Some(task)),
        })
    }

    /// Signal the supervisor to exit and await completion.
    pub(crate) async fn stop(&self) {
        let _ = self.stop.send(true);
        let handle = self.task.lock().await.take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }
}

fn parse_batch_failures(payload: &[u8]) -> Option<HashSet<String>> {
    let parsed: BatchItemFailuresResponse = serde_json::from_slice(payload).ok()?;
    Some(
        parsed
            .batch_item_failures
            .into_iter()
            .map(|f| f.item_identifier)
            .collect(),
    )
}

fn reports_batch_failures(esm: &EventSourceMappingRecord) -> bool {
    esm.function_response_types
        .iter()
        .any(|t| t == "ReportBatchItemFailures")
}

/// Evaluate AWS Lambda ESM `FilterCriteria` (OR across filters, AND across pattern fields).
pub(crate) fn matches_filter_criteria(
    esm: &EventSourceMappingRecord,
    event_record: &serde_json::Value,
) -> bool {
    let Some(ref criteria) = esm.filter_criteria else {
        return true;
    };
    if criteria.filters.is_empty() {
        return true;
    }
    criteria.filters.iter().any(|filter| {
        let Some(ref pattern_str) = filter.pattern else {
            return true;
        };
        let Ok(pattern_val) = serde_json::from_str::<serde_json::Value>(pattern_str) else {
            return false;
        };
        matches_filter_node(&pattern_val, event_record)
    })
}

fn matches_filter_node(pattern: &serde_json::Value, value: &serde_json::Value) -> bool {
    match pattern {
        serde_json::Value::Object(pat_map) => {
            // If `value` is a JSON string (e.g., SQS `body` or Kinesis `data`), parse on the fly
            // just like AWS Lambda Event Filtering does.
            let parsed_owned;
            let target_obj = match value {
                serde_json::Value::Object(map) => Some(map),
                serde_json::Value::String(s) => {
                    parsed_owned = serde_json::from_str::<serde_json::Value>(s).ok();
                    parsed_owned.as_ref().and_then(serde_json::Value::as_object)
                }
                _ => None,
            };
            let Some(val_map) = target_obj else {
                return false;
            };
            pat_map
                .iter()
                .all(|(key, pat_child)| match val_map.get(key) {
                    Some(val_child) => matches_filter_node(pat_child, val_child),
                    None => matches_missing_field(pat_child),
                })
        }
        serde_json::Value::Array(candidates) => candidates
            .iter()
            .any(|cand| matches_filter_leaf(cand, value)),
        other => other == value,
    }
}

fn matches_missing_field(pattern: &serde_json::Value) -> bool {
    let serde_json::Value::Array(candidates) = pattern else {
        return false;
    };
    candidates.iter().any(|cand| {
        cand.as_object()
            .and_then(|m| m.get("exists"))
            .and_then(serde_json::Value::as_bool)
            == Some(false)
    })
}

fn matches_filter_leaf(candidate: &serde_json::Value, value: &serde_json::Value) -> bool {
    if let Some(op_map) = candidate.as_object() {
        if let Some(prefix) = op_map.get("prefix").and_then(serde_json::Value::as_str) {
            return value.as_str().is_some_and(|s| s.starts_with(prefix));
        }
        if let Some(exists) = op_map.get("exists").and_then(serde_json::Value::as_bool) {
            return exists;
        }
        if let Some(anything_but) = op_map.get("anything-but") {
            return match anything_but {
                serde_json::Value::Array(arr) => !arr.iter().any(|v| v == value),
                other => other != value,
            };
        }
        if let Some(num_ops) = op_map.get("numeric").and_then(serde_json::Value::as_array) {
            let Some(v) = value.as_f64() else {
                return false;
            };
            let mut idx = 0;
            while idx + 1 < num_ops.len() {
                let Some(op) = num_ops[idx].as_str() else {
                    return false;
                };
                let Some(rhs) = num_ops[idx + 1].as_f64() else {
                    return false;
                };
                let ok = match op {
                    "=" => (v - rhs).abs() < f64::EPSILON,
                    ">" => v > rhs,
                    ">=" => v >= rhs,
                    "<" => v < rhs,
                    "<=" => v <= rhs,
                    _ => false,
                };
                if !ok {
                    return false;
                }
                idx += 2;
            }
            return idx > 0;
        }
        return false;
    }
    candidate == value
}

async fn apply_lambda_chaos(faults: &FaultRegistry, function_arn: &str) -> bool {
    if !faults.has_active_rules() {
        return true;
    }
    match faults.evaluate_gateway(&FaultContext {
        service: "lambda",
        operation: Some("Invoke"),
        resource: Some(function_arn),
        key: None,
        region: None,
        az: None,
    }) {
        Some(FaultAction::LambdaColdStart { delay_ms }) => {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            true
        }
        Some(FaultAction::LambdaThrottle429) => false,
        _ => true,
    }
}

#[cfg(feature = "sqs")]
#[allow(clippy::too_many_lines)]
async fn poll_sqs_esm(
    lambda: &RustackLambda,
    sqs: &rustack_sqs_core::provider::RustackSqs,
    esm: &EventSourceMappingRecord,
    faults: &FaultRegistry,
) {
    let Ok(queue_url) = sqs.queue_url_for_arn(&esm.event_source_arn) else {
        return;
    };
    let batch_size = esm.batch_size.clamp(1, 10);
    let Ok(received) = sqs
        .receive_message(rustack_sqs_model::input::ReceiveMessageInput {
            queue_url: queue_url.clone(),
            max_number_of_messages: Some(batch_size),
            wait_time_seconds: Some(0),
            message_system_attribute_names: vec!["All".to_owned()],
            ..Default::default()
        })
        .await
    else {
        return;
    };
    if received.messages.is_empty() {
        return;
    }

    if !apply_lambda_chaos(faults, &esm.function_arn).await {
        let _ = lambda.esm_store().update(&esm.uuid, |rec| {
            "PROBLEM: TooManyRequestsException (simulated LambdaThrottle429)"
                .clone_into(&mut rec.last_processing_result);
        });
        return;
    }

    let mut matched_messages = Vec::with_capacity(received.messages.len());
    let mut records: Vec<serde_json::Value> = Vec::with_capacity(received.messages.len());
    for msg in &received.messages {
        let rec = serde_json::json!({
            "messageId": msg.message_id.as_deref().unwrap_or(""),
            "receiptHandle": msg.receipt_handle.as_deref().unwrap_or(""),
            "body": msg.body.as_deref().unwrap_or(""),
            "attributes": msg.attributes,
            "md5OfBody": msg.md5_of_body.as_deref().unwrap_or(""),
            "eventSource": "aws:sqs",
            "eventSourceARN": esm.event_source_arn,
            "awsRegion": "us-east-1",
        });
        if matches_filter_criteria(esm, &rec) {
            matched_messages.push(msg);
            records.push(rec);
        } else if let Some(ref handle) = msg.receipt_handle {
            // AWS deletes SQS messages dropped by FilterCriteria immediately.
            let _ = sqs
                .delete_message(rustack_sqs_model::input::DeleteMessageInput {
                    queue_url: queue_url.clone(),
                    receipt_handle: handle.clone(),
                })
                .await;
        }
    }
    if records.is_empty() {
        return;
    }
    let payload = serde_json::json!({ "Records": records }).to_string();

    match lambda
        .invoke(
            &esm.function_arn,
            None,
            payload.as_bytes(),
            InvokeKind::RequestResponse,
        )
        .await
    {
        Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(outcome))
            if outcome.function_error.is_none() =>
        {
            let failed_ids = if reports_batch_failures(esm) {
                parse_batch_failures(&outcome.payload).unwrap_or_default()
            } else {
                HashSet::new()
            };
            for msg in &matched_messages {
                let id = msg.message_id.as_deref().unwrap_or("");
                if failed_ids.contains(id) {
                    continue;
                }
                if let Some(ref handle) = msg.receipt_handle {
                    let _ = sqs
                        .delete_message(rustack_sqs_model::input::DeleteMessageInput {
                            queue_url: queue_url.clone(),
                            receipt_handle: handle.clone(),
                        })
                        .await;
                }
            }
            let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                "OK".clone_into(&mut rec.last_processing_result);
            });
            debug!(uuid = %esm.uuid, delivered = received.messages.len(), "SQS ESM batch processed");
        }
        Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(outcome)) => {
            let reason = outcome
                .function_error
                .unwrap_or_else(|| "FunctionError".to_owned());
            let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                rec.last_processing_result = format!("PROBLEM: {reason}");
            });
            warn!(uuid = %esm.uuid, %reason, "SQS ESM Lambda invocation returned function error");
        }
        Ok(_) => {}
        Err(err) => {
            let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                rec.last_processing_result = format!("PROBLEM: {err}");
            });
            warn!(uuid = %esm.uuid, error = %err, "SQS ESM Lambda invocation failed");
        }
    }
}

#[cfg(feature = "dynamodbstreams")]
async fn poll_ddb_stream_esm(
    lambda: &RustackLambda,
    store: &rustack_dynamodbstreams_core::storage::StreamStore,
    esm: &EventSourceMappingRecord,
    cursors: &mut HashMap<String, u64>,
    faults: &FaultRegistry,
) {
    let start_seq = if let Some(&cursor) = cursors.get(&esm.uuid) {
        cursor
    } else {
        let init = if esm.starting_position.as_deref() == Some("LATEST") {
            store.latest_sequence(&esm.event_source_arn).unwrap_or(0)
        } else {
            0
        };
        cursors.insert(esm.uuid.clone(), init);
        init
    };

    let limit = usize::try_from(esm.batch_size.clamp(1, 1000)).unwrap_or(100);
    let Some((records, next_seq)) =
        store.read_records_from(&esm.event_source_arn, start_seq, limit)
    else {
        return;
    };
    if records.is_empty() {
        return;
    }

    if !apply_lambda_chaos(faults, &esm.function_arn).await {
        let _ = lambda.esm_store().update(&esm.uuid, |rec| {
            "PROBLEM: TooManyRequestsException (simulated LambdaThrottle429)"
                .clone_into(&mut rec.last_processing_result);
        });
        return;
    }

    let ok = deliver_stream_batch(lambda, esm, &records).await;
    if ok {
        cursors.insert(esm.uuid.clone(), next_seq);
        let _ = lambda.esm_store().update(&esm.uuid, |rec| {
            "OK".clone_into(&mut rec.last_processing_result);
        });
    } else if esm.bisect_batch_on_function_error == Some(true) && records.len() > 1 {
        let mid = records.len() / 2;
        let left_ok = deliver_stream_batch(lambda, esm, &records[..mid]).await;
        if left_ok {
            let right_ok = deliver_stream_batch(lambda, esm, &records[mid..]).await;
            if right_ok {
                cursors.insert(esm.uuid.clone(), next_seq);
            } else {
                cursors.insert(esm.uuid.clone(), start_seq + mid as u64);
            }
        }
    }
}

#[cfg(feature = "dynamodbstreams")]
async fn deliver_stream_batch(
    lambda: &RustackLambda,
    esm: &EventSourceMappingRecord,
    records: &[rustack_dynamodbstreams_core::storage::StreamChangeRecord],
) -> bool {
    let filtered: Vec<serde_json::Value> = records
        .iter()
        .filter_map(|rec| serde_json::to_value(rec).ok())
        .filter(|val| matches_filter_criteria(esm, val))
        .collect();
    if filtered.is_empty() {
        return true;
    }
    let payload = serde_json::json!({ "Records": filtered }).to_string();
    match lambda
        .invoke(
            &esm.function_arn,
            None,
            payload.as_bytes(),
            InvokeKind::RequestResponse,
        )
        .await
    {
        Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(outcome))
            if outcome.function_error.is_none() =>
        {
            if reports_batch_failures(esm)
                && parse_batch_failures(&outcome.payload).is_some_and(|f| !f.is_empty())
            {
                return false;
            }
            true
        }
        Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(outcome)) => {
            let reason = outcome
                .function_error
                .unwrap_or_else(|| "FunctionError".to_owned());
            let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                rec.last_processing_result = format!("PROBLEM: {reason}");
            });
            false
        }
        Ok(_) => true,
        Err(err) => {
            let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                rec.last_processing_result = format!("PROBLEM: {err}");
            });
            false
        }
    }
}

#[cfg(feature = "kinesis")]
fn encode_base64_simple(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(feature = "kinesis")]
#[allow(clippy::too_many_lines)]
async fn poll_kinesis_esm(
    lambda: &RustackLambda,
    kinesis: &rustack_kinesis_core::provider::RustackKinesis,
    esm: &EventSourceMappingRecord,
    iterators: &mut HashMap<(String, String), String>,
    faults: &FaultRegistry,
) {
    let Ok(shards_out) = kinesis.list_shards(rustack_kinesis_model::input::ListShardsInput {
        stream_arn: Some(esm.event_source_arn.clone()),
        ..Default::default()
    }) else {
        return;
    };
    let iter_type = match esm.starting_position.as_deref() {
        Some("LATEST") => rustack_kinesis_model::types::ShardIteratorType::Latest,
        _ => rustack_kinesis_model::types::ShardIteratorType::TrimHorizon,
    };
    for shard in shards_out.shards {
        let key = (esm.uuid.clone(), shard.shard_id.clone());
        let iterator = if let Some(existing) = iterators.get(&key) {
            existing.clone()
        } else {
            let Ok(out) = kinesis
                .get_shard_iterator(rustack_kinesis_model::input::GetShardIteratorInput {
                    stream_arn: Some(esm.event_source_arn.clone()),
                    shard_id: shard.shard_id.clone(),
                    shard_iterator_type: iter_type.clone(),
                    ..Default::default()
                })
                .await
            else {
                continue;
            };
            let Some(it) = out.shard_iterator else {
                continue;
            };
            iterators.insert(key.clone(), it.clone());
            it
        };
        let Ok(records_out) = kinesis
            .get_records(rustack_kinesis_model::input::GetRecordsInput {
                shard_iterator: iterator,
                limit: Some(esm.batch_size.clamp(1, 1000)),
                stream_arn: Some(esm.event_source_arn.clone()),
                ..Default::default()
            })
            .await
        else {
            continue;
        };
        if let Some(next_it) = records_out.next_shard_iterator {
            iterators.insert(key, next_it);
        }
        if records_out.records.is_empty() {
            continue;
        }
        if !apply_lambda_chaos(faults, &esm.function_arn).await {
            let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                "PROBLEM: TooManyRequestsException (simulated LambdaThrottle429)"
                    .clone_into(&mut rec.last_processing_result);
            });
            continue;
        }
        let filtered: Vec<serde_json::Value> = records_out
            .records
            .iter()
            .filter_map(|rec| {
                let data_str = String::from_utf8_lossy(&rec.data);
                let data_val = serde_json::from_str::<serde_json::Value>(&data_str)
                    .unwrap_or_else(|_| serde_json::Value::String(data_str.into_owned()));
                let filter_view = serde_json::json!({
                    "partitionKey": rec.partition_key,
                    "data": data_val,
                    "eventSource": "aws:kinesis",
                    "eventSourceARN": esm.event_source_arn,
                });
                if !matches_filter_criteria(esm, &filter_view) {
                    return None;
                }
                let encoded = encode_base64_simple(&rec.data);
                Some(serde_json::json!({
                    "kinesis": {
                        "kinesisSchemaVersion": "1.0",
                        "partitionKey": rec.partition_key,
                        "sequenceNumber": rec.sequence_number,
                        "data": encoded,
                        "approximateArrivalTimestamp": rec.approximate_arrival_timestamp.map_or(0.0, |dt| {
                            #[allow(clippy::cast_precision_loss)]
                            let secs = dt.timestamp() as f64;
                            secs
                        }),
                    },
                    "eventSource": "aws:kinesis",
                    "eventVersion": "1.0",
                    "eventID": format!("{}:{}", shard.shard_id, rec.sequence_number),
                    "eventName": "aws:kinesis:record",
                    "invokeIdentityArn": "arn:aws:iam::000000000000:role/rustack-lambda",
                    "awsRegion": "us-east-1",
                    "eventSourceARN": esm.event_source_arn,
                }))
            })
            .collect();
        if filtered.is_empty() {
            continue;
        }
        let payload = serde_json::json!({ "Records": filtered }).to_string();
        match lambda
            .invoke(
                &esm.function_arn,
                None,
                payload.as_bytes(),
                InvokeKind::RequestResponse,
            )
            .await
        {
            Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(outcome))
                if outcome.function_error.is_none() =>
            {
                let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                    "OK".clone_into(&mut rec.last_processing_result);
                });
            }
            Ok(rustack_lambda_core::provider::InvokeOutcome::Sync(outcome)) => {
                let reason = outcome
                    .function_error
                    .unwrap_or_else(|| "FunctionError".to_owned());
                let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                    rec.last_processing_result = format!("PROBLEM: {reason}");
                });
            }
            Ok(_) => {}
            Err(err) => {
                let _ = lambda.esm_store().update(&esm.uuid, |rec| {
                    rec.last_processing_result = format!("PROBLEM: {err}");
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_parse_report_batch_item_failures_payload() {
        let raw =
            br#"{"batchItemFailures":[{"itemIdentifier":"msg-2"},{"itemIdentifier":"msg-5"}]}"#;
        let failed = parse_batch_failures(raw).unwrap();
        assert!(failed.contains("msg-2"));
        assert!(failed.contains("msg-5"));
        assert!(!failed.contains("msg-1"));
    }

    #[test]
    fn test_should_evaluate_esm_filter_criteria_patterns() {
        let mut esm = EventSourceMappingRecord {
            uuid: "u-1".to_owned(),
            event_source_arn: "arn:aws:sqs:us-east-1:000000000000:q".to_owned(),
            function_arn: "arn:aws:lambda:us-east-1:000000000000:function:f".to_owned(),
            enabled: true,
            batch_size: 10,
            maximum_batching_window_in_seconds: 0,
            starting_position: None,
            starting_position_timestamp: None,
            maximum_record_age_in_seconds: None,
            bisect_batch_on_function_error: None,
            maximum_retry_attempts: None,
            parallelization_factor: None,
            function_response_types: Vec::new(),
            filter_criteria: Some(rustack_lambda_model::types::FilterCriteria {
                filters: vec![rustack_lambda_model::types::Filter {
                    pattern: Some(
                        r#"{"body":{"type":["ORDER_CREATED"],"amount":[{"numeric":[">=",100]}],"region":[{"prefix":"us-"}]}}"#
                            .to_owned(),
                    ),
                }],
            }),
            state: "Enabled".to_owned(),
            state_transition_reason: "User action".to_owned(),
            last_modified: 0,
            last_processing_result: "No records processed".to_owned(),
        };
        let matching = serde_json::json!({
            "body": r#"{"type":"ORDER_CREATED","amount":250,"region":"us-east-1"}"#,
        });
        let non_matching_amt = serde_json::json!({
            "body": r#"{"type":"ORDER_CREATED","amount":50,"region":"us-east-1"}"#,
        });
        let non_matching_prefix = serde_json::json!({
            "body": r#"{"type":"ORDER_CREATED","amount":250,"region":"eu-west-1"}"#,
        });
        assert!(matches_filter_criteria(&esm, &matching));
        assert!(!matches_filter_criteria(&esm, &non_matching_amt));
        assert!(!matches_filter_criteria(&esm, &non_matching_prefix));
        esm.filter_criteria = None;
        assert!(matches_filter_criteria(&esm, &non_matching_amt));
    }
}
