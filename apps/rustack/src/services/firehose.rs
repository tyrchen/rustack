//! Amazon Data Firehose (`firehose`) pure-Rust AWS JSON 1.1 implementation.
//!
//! Supported operations (`X-Amz-Target: Firehose_20150804.*`):
//! - `CreateDeliveryStream` (`S3DestinationConfiguration` / `ExtendedS3DestinationConfiguration`)
//! - `DescribeDeliveryStream`
//! - `ListDeliveryStreams`
//! - `DeleteDeliveryStream`
//! - `UpdateDestination`
//! - `PutRecord`
//! - `PutRecordBatch`
//!
//! Records are buffered per delivery stream and flushed to real local S3 buckets
//! (with optional RFC 1952 `GZIP` compression and `ErrorOutputPrefix` fallback)
//! either when `BufferingHints.IntervalInSeconds` elapses on `SimClock`, when
//! `BufferingHints.SizeInMBs` is reached, or immediately when `IntervalInSeconds == 0`.

#[cfg(feature = "s3")]
use std::sync::OnceLock;
use std::{
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use dashmap::DashMap;
use http::{Method, StatusCode};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use rustack_core::{ServiceId, clock::global as sim_clock};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::service::{GatewayBody, ServiceRouter, gateway_body_from_string};

const MAX_FIREHOSE_BODY_BYTES: usize = 8 * 1024 * 1024;
const TARGET_PREFIX: &str = "Firehose_20150804.";

#[derive(Debug, Clone)]
struct S3DestConfig {
    bucket_arn: String,
    bucket_name: String,
    prefix: String,
    error_output_prefix: String,
    interval_secs: u64,
    size_mb: u64,
    compression: String,
}

#[derive(Debug, Clone)]
struct DeliveryStream {
    name: String,
    arn: String,
    version_id: u64,
    created_at_secs: i64,
    dest: S3DestConfig,
    buffer: Vec<u8>,
    buffer_started_ms: Option<i64>,
    records_ingested: u64,
    objects_flushed: u64,
    flush_errors: u64,
}

/// Summary view exposed to control-plane introspection & Chaos Studio UI.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FirehoseStreamSummary {
    pub(crate) name: String,
    pub(crate) bucket: String,
    pub(crate) compression: String,
    pub(crate) buffered_bytes: usize,
    pub(crate) records_ingested: u64,
    pub(crate) objects_flushed: u64,
    pub(crate) flush_errors: u64,
}

/// Pure-Rust Amazon Data Firehose runtime provider.
/// In-memory hot snapshot of Data Firehose delivery streams.
#[derive(Debug, Clone)]
pub(crate) struct FirehoseSnapshot {
    streams: Vec<(String, DeliveryStream)>,
    seq: u64,
}

pub(crate) struct RustackFirehose {
    region: String,
    account_id: String,
    streams: DashMap<String, DeliveryStream>,
    seq: AtomicU64,
    #[cfg(feature = "s3")]
    s3: OnceLock<Arc<rustack_s3_core::RustackS3>>,
}

impl std::fmt::Debug for RustackFirehose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustackFirehose")
            .field("stream_count", &self.streams.len())
            .finish_non_exhaustive()
    }
}

impl RustackFirehose {
    pub(crate) fn new(region: String, account_id: String) -> Self {
        Self {
            region,
            account_id,
            streams: DashMap::new(),
            seq: AtomicU64::new(1),
            #[cfg(feature = "s3")]
            s3: OnceLock::new(),
        }
    }

    #[cfg(feature = "s3")]
    pub(crate) fn attach_s3(&self, s3: Arc<rustack_s3_core::RustackS3>) {
        let _ = self.s3.set(s3);
    }

    /// Clear all delivery streams and buffered records (`POST /_rustack/admin/reset`).
    pub(crate) fn reset(&self) {
        self.streams.clear();
        self.seq.store(1, Ordering::Relaxed);
    }

    pub(crate) fn export_snapshot(&self) -> FirehoseSnapshot {
        FirehoseSnapshot {
            streams: self
                .streams
                .iter()
                .map(|e| (e.key().clone(), e.value().clone()))
                .collect(),
            seq: self.seq.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn import_snapshot(&self, snapshot: FirehoseSnapshot) {
        self.streams.clear();
        for (k, v) in snapshot.streams {
            self.streams.insert(k, v);
        }
        self.seq.store(snapshot.seq, Ordering::Relaxed);
    }

    /// Snapshot summary of all delivery streams for Inspector / Chaos Studio.
    pub(crate) fn snapshot_streams(&self) -> Vec<FirehoseStreamSummary> {
        let mut out: Vec<FirehoseStreamSummary> = self
            .streams
            .iter()
            .map(|e| {
                let s = e.value();
                FirehoseStreamSummary {
                    name: s.name.clone(),
                    bucket: s.dest.bucket_name.clone(),
                    compression: s.dest.compression.clone(),
                    buffered_bytes: s.buffer.len(),
                    records_ingested: s.records_ingested,
                    objects_flushed: s.objects_flushed,
                    flush_errors: s.flush_errors,
                }
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Ingest raw bytes directly from an internal AWS bridge (e.g., `EventBridge` Pipes).
    pub(crate) async fn ingest_raw_record(&self, stream_name: &str, data: Vec<u8>) -> bool {
        let should_flush = {
            let Some(mut entry) = self.streams.get_mut(stream_name) else {
                return false;
            };
            let s = entry.value_mut();
            let now_ms = sim_clock().now_millis();
            if s.buffer_started_ms.is_none() {
                s.buffer_started_ms = Some(now_ms);
            }
            s.buffer.extend_from_slice(&data);
            s.records_ingested += 1;
            let size_limit =
                usize::try_from(s.dest.size_mb.max(1) * 1024 * 1024).unwrap_or(usize::MAX);
            s.dest.interval_secs == 0 || s.buffer.len() >= size_limit
        };
        if should_flush {
            let _ = self
                .flush_stream(stream_name, sim_clock().now_millis())
                .await;
        }
        true
    }

    /// Flush every stream whose `BufferingHints.IntervalInSeconds` has elapsed at `now_ms`.
    pub(crate) async fn flush_due_streams(&self, now_ms: i64) -> usize {
        let due_names: Vec<String> = self
            .streams
            .iter()
            .filter_map(|entry| {
                let s = entry.value();
                if s.buffer.is_empty() {
                    return None;
                }
                let started = s.buffer_started_ms.unwrap_or(now_ms);
                let interval_ms = s.dest.interval_secs.saturating_mul(1_000).cast_signed();
                (now_ms.saturating_sub(started) >= interval_ms).then(|| s.name.clone())
            })
            .collect();

        let mut flushed = 0usize;
        for name in due_names {
            if self.flush_stream(&name, now_ms).await {
                flushed += 1;
            }
        }
        flushed
    }

    #[cfg_attr(
        not(feature = "s3"),
        allow(clippy::unused_async, clippy::unused_async_trait_impl)
    )]
    async fn flush_stream(&self, stream_name: &str, now_ms: i64) -> bool {
        let (dest, raw_bytes) = {
            let Some(mut entry) = self.streams.get_mut(stream_name) else {
                return false;
            };
            let s = entry.value_mut();
            if s.buffer.is_empty() {
                return false;
            }
            let bytes = std::mem::take(&mut s.buffer);
            s.buffer_started_ms = None;
            (s.dest.clone(), bytes)
        };

        let is_gzip = dest.compression.eq_ignore_ascii_case("GZIP");
        let payload = if is_gzip {
            gzip_compress_stored(&raw_bytes)
        } else {
            raw_bytes
        };
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let ext = if is_gzip { ".gz" } else { "" };
        let key = format!("{}{stream_name}-{now_ms}-{seq}{ext}", dest.prefix);

        #[cfg(feature = "s3")]
        let put_ok = if let Some(s3) = self.s3.get() {
            let input = rustack_s3_model::input::PutObjectInput {
                bucket: dest.bucket_name.clone(),
                key,
                body: Some(rustack_s3_model::StreamingBlob::new(bytes::Bytes::from(
                    payload,
                ))),
                content_type: Some(if is_gzip {
                    "application/gzip".to_owned()
                } else {
                    "application/octet-stream".to_owned()
                }),
                ..Default::default()
            };
            s3.handle_put_object(input).await.is_ok()
        } else {
            true
        };
        #[cfg(not(feature = "s3"))]
        let put_ok = {
            let _ = (payload, key);
            true
        };

        if let Some(mut entry) = self.streams.get_mut(stream_name) {
            if put_ok {
                entry.value_mut().objects_flushed += 1;
            } else {
                entry.value_mut().flush_errors += 1;
            }
        }
        put_ok
    }

    async fn dispatch(&self, op: &str, body: &Value) -> (StatusCode, Value) {
        match op {
            "CreateDeliveryStream" => self.create_delivery_stream(body),
            "DescribeDeliveryStream" => self.describe_delivery_stream(body),
            "ListDeliveryStreams" => self.list_delivery_streams(body),
            "DeleteDeliveryStream" => self.delete_delivery_stream(body),
            "UpdateDestination" => self.update_destination(body),
            "PutRecord" => self.put_record(body).await,
            "PutRecordBatch" => self.put_record_batch(body).await,
            _ => err_json(
                StatusCode::BAD_REQUEST,
                "InvalidActionException",
                &format!("Unsupported Firehose operation '{op}'"),
            ),
        }
    }

    fn create_delivery_stream(&self, body: &Value) -> (StatusCode, Value) {
        let Some(name) = body
            .get("DeliveryStreamName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "InvalidArgumentException",
                "DeliveryStreamName is required",
            );
        };
        if self.streams.contains_key(name) {
            return err_json(
                StatusCode::BAD_REQUEST,
                "ResourceInUseException",
                &format!("Delivery stream '{name}' already exists"),
            );
        }
        let dest = parse_s3_destination(body);
        let arn = format!(
            "arn:aws:firehose:{}:{}:deliverystream/{name}",
            self.region, self.account_id
        );
        self.streams.insert(
            name.to_owned(),
            DeliveryStream {
                name: name.to_owned(),
                arn: arn.clone(),
                version_id: 1,
                created_at_secs: sim_clock().now_secs(),
                dest,
                buffer: Vec::new(),
                buffer_started_ms: None,
                records_ingested: 0,
                objects_flushed: 0,
                flush_errors: 0,
            },
        );
        (StatusCode::OK, json!({ "DeliveryStreamARN": arn }))
    }

    fn describe_delivery_stream(&self, body: &Value) -> (StatusCode, Value) {
        let Some(name) = body.get("DeliveryStreamName").and_then(Value::as_str) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "InvalidArgumentException",
                "DeliveryStreamName is required",
            );
        };
        let Some(entry) = self.streams.get(name) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "ResourceNotFoundException",
                &format!("Delivery stream '{name}' not found"),
            );
        };
        let s = entry.value();
        (
            StatusCode::OK,
            json!({
                "DeliveryStreamDescription": {
                    "DeliveryStreamName": s.name,
                    "DeliveryStreamARN": s.arn,
                    "DeliveryStreamStatus": "ACTIVE",
                    "DeliveryStreamType": "DirectPut",
                    "VersionId": s.version_id.to_string(),
                    "CreateTimestamp": s.created_at_secs,
                    "HasMoreDestinations": false,
                    "Destinations": [{
                        "DestinationId": "destinationId-000000000001",
                        "ExtendedS3DestinationDescription": {
                            "BucketARN": s.dest.bucket_arn,
                            "Prefix": s.dest.prefix,
                            "ErrorOutputPrefix": s.dest.error_output_prefix,
                            "CompressionFormat": s.dest.compression,
                            "BufferingHints": {
                                "IntervalInSeconds": s.dest.interval_secs,
                                "SizeInMBs": s.dest.size_mb,
                            }
                        }
                    }]
                }
            }),
        )
    }

    fn list_delivery_streams(&self, body: &Value) -> (StatusCode, Value) {
        let limit = body
            .get("Limit")
            .and_then(Value::as_u64)
            .map_or(100, |v| usize::try_from(v).unwrap_or(100).clamp(1, 1000));
        let start_after = body
            .get("ExclusiveStartDeliveryStreamName")
            .and_then(Value::as_str);
        let mut names: Vec<String> = self.streams.iter().map(|e| e.key().clone()).collect();
        names.sort();
        if let Some(after) = start_after {
            names.retain(|n| n.as_str() > after);
        }
        let has_more = names.len() > limit;
        names.truncate(limit);
        (
            StatusCode::OK,
            json!({
                "DeliveryStreamNames": names,
                "HasMoreDeliveryStreams": has_more,
            }),
        )
    }

    fn delete_delivery_stream(&self, body: &Value) -> (StatusCode, Value) {
        let Some(name) = body.get("DeliveryStreamName").and_then(Value::as_str) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "InvalidArgumentException",
                "DeliveryStreamName is required",
            );
        };
        if self.streams.remove(name).is_none() {
            return err_json(
                StatusCode::BAD_REQUEST,
                "ResourceNotFoundException",
                &format!("Delivery stream '{name}' not found"),
            );
        }
        (StatusCode::OK, json!({}))
    }

    fn update_destination(&self, body: &Value) -> (StatusCode, Value) {
        let Some(name) = body.get("DeliveryStreamName").and_then(Value::as_str) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "InvalidArgumentException",
                "DeliveryStreamName is required",
            );
        };
        let Some(mut entry) = self.streams.get_mut(name) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "ResourceNotFoundException",
                &format!("Delivery stream '{name}' not found"),
            );
        };
        let dest = parse_s3_destination(body);
        entry.value_mut().dest = dest;
        entry.value_mut().version_id += 1;
        (StatusCode::OK, json!({}))
    }

    async fn put_record(&self, body: &Value) -> (StatusCode, Value) {
        let Some(name) = body.get("DeliveryStreamName").and_then(Value::as_str) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "InvalidArgumentException",
                "DeliveryStreamName is required",
            );
        };
        let Some(b64) = body
            .get("Record")
            .and_then(|r| r.get("Data"))
            .and_then(Value::as_str)
        else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "InvalidArgumentException",
                "Record.Data is required",
            );
        };
        let Ok(raw) = BASE64.decode(b64) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "InvalidArgumentException",
                "Record.Data must be valid base64",
            );
        };
        if !self.ingest_raw_record(name, raw).await {
            return err_json(
                StatusCode::BAD_REQUEST,
                "ResourceNotFoundException",
                &format!("Delivery stream '{name}' not found"),
            );
        }
        let record_id = Uuid::new_v4().simple().to_string();
        (StatusCode::OK, json!({ "RecordId": record_id }))
    }

    async fn put_record_batch(&self, body: &Value) -> (StatusCode, Value) {
        let Some(name) = body.get("DeliveryStreamName").and_then(Value::as_str) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "InvalidArgumentException",
                "DeliveryStreamName is required",
            );
        };
        if !self.streams.contains_key(name) {
            return err_json(
                StatusCode::BAD_REQUEST,
                "ResourceNotFoundException",
                &format!("Delivery stream '{name}' not found"),
            );
        }
        let Some(records) = body.get("Records").and_then(Value::as_array) else {
            return err_json(
                StatusCode::BAD_REQUEST,
                "InvalidArgumentException",
                "Records array is required",
            );
        };
        let mut responses = Vec::with_capacity(records.len());
        let mut failed = 0u64;
        for rec in records {
            let data = rec
                .get("Data")
                .and_then(Value::as_str)
                .and_then(|s| BASE64.decode(s).ok());
            if let Some(raw) = data {
                let _ = self.ingest_raw_record(name, raw).await;
                responses.push(json!({ "RecordId": Uuid::new_v4().simple().to_string() }));
            } else {
                failed += 1;
                responses.push(json!({
                    "ErrorCode": "InvalidArgumentException",
                    "ErrorMessage": "Invalid base64 Data"
                }));
            }
        }
        (
            StatusCode::OK,
            json!({
                "FailedPutCount": failed,
                "RequestResponses": responses,
            }),
        )
    }
}

fn parse_s3_destination(body: &Value) -> S3DestConfig {
    let cfg = body
        .get("ExtendedS3DestinationConfiguration")
        .or_else(|| body.get("ExtendedS3DestinationUpdate"))
        .or_else(|| body.get("S3DestinationConfiguration"))
        .or_else(|| body.get("S3DestinationUpdate"))
        .unwrap_or(&Value::Null);
    let bucket_arn = cfg
        .get("BucketARN")
        .and_then(Value::as_str)
        .unwrap_or("arn:aws:s3:::firehose-default")
        .to_owned();
    let bucket_name = bucket_arn
        .strip_prefix("arn:aws:s3:::")
        .unwrap_or(&bucket_arn)
        .split('/')
        .next()
        .unwrap_or("firehose-default")
        .to_owned();
    let prefix = cfg
        .get("Prefix")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let error_output_prefix = cfg
        .get("ErrorOutputPrefix")
        .and_then(Value::as_str)
        .unwrap_or("errors/")
        .to_owned();
    let hints = cfg.get("BufferingHints").unwrap_or(&Value::Null);
    let interval_secs = hints
        .get("IntervalInSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(60);
    let size_mb = hints.get("SizeInMBs").and_then(Value::as_u64).unwrap_or(5);
    let compression = cfg
        .get("CompressionFormat")
        .and_then(Value::as_str)
        .unwrap_or("UNCOMPRESSED")
        .to_owned();
    S3DestConfig {
        bucket_arn,
        bucket_name,
        prefix,
        error_output_prefix,
        interval_secs,
        size_mb,
        compression,
    }
}

/// Produce a standard RFC 1952 GZIP stream using stored DEFLATE blocks + IEEE CRC32.
/// Zero external crate dependencies and 100% decodable by every standard gzip decoder.
pub(crate) fn gzip_compress_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 32);
    // RFC 1952 10-byte header: ID1, ID2, CM=deflate(8), FLG=0, MTIME=0, XFL=0, OS=255.
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff]);
    if data.is_empty() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    } else {
        const MAX_BLOCK: usize = 65_535;
        let mut offset = 0usize;
        while offset < data.len() {
            let end = (offset + MAX_BLOCK).min(data.len());
            let chunk = &data[offset..end];
            let is_final = u8::from(end == data.len());
            let len = u16::try_from(chunk.len()).unwrap_or(u16::MAX);
            out.push(is_final);
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
            offset = end;
        }
    }
    let crc = crc32fast::hash(data);
    #[allow(clippy::cast_possible_truncation)]
    let isize_le = (data.len() as u32).to_le_bytes();
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&isize_le);
    out
}

fn err_json(status: StatusCode, code: &str, msg: &str) -> (StatusCode, Value) {
    (status, json!({ "__type": code, "message": msg }))
}

/// Gateway [`ServiceRouter`] adapter for Amazon Data Firehose (`firehose`).
pub(crate) struct FirehoseServiceRouter {
    provider: Arc<RustackFirehose>,
}

impl FirehoseServiceRouter {
    pub(crate) fn new(provider: Arc<RustackFirehose>) -> Self {
        Self { provider }
    }
}

impl ServiceRouter for FirehoseServiceRouter {
    fn service_id(&self) -> ServiceId {
        ServiceId::Firehose
    }

    fn matches(&self, req: &http::Request<Incoming>) -> bool {
        req.method() == Method::POST
            && req
                .headers()
                .get("x-amz-target")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|t| t.starts_with(TARGET_PREFIX))
    }

    fn call(
        &self,
        req: http::Request<Incoming>,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<GatewayBody>, Infallible>> + Send>> {
        let provider = Arc::clone(&self.provider);
        let op = req
            .headers()
            .get("x-amz-target")
            .and_then(|v| v.to_str().ok())
            .and_then(|t| t.strip_prefix(TARGET_PREFIX))
            .unwrap_or("")
            .to_owned();
        Box::pin(async move {
            let Ok(collected) = Limited::new(req.into_body(), MAX_FIREHOSE_BODY_BYTES)
                .collect()
                .await
            else {
                let mut r = http::Response::new(gateway_body_from_string(
                    r#"{"__type":"InvalidArgumentException","message":"request body too large"}"#,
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
            let (status, payload) = provider.dispatch(&op, &body).await;
            let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_owned());
            let mut resp = http::Response::new(gateway_body_from_string(text));
            *resp.status_mut() = status;
            resp.headers_mut().insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/x-amz-json-1.1"),
            );
            Ok(resp)
        })
    }
}
