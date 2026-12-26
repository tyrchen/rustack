//! Object CRUD operation handlers.
//!
//! Implements `put_object`, `get_object`, `head_object`, `delete_object`,
//! `delete_objects`, and `copy_object`.

use std::{collections::HashMap, str::FromStr};

use bytes::Bytes;
use rustack_s3_model::{
    error::{S3Error, S3ErrorCode},
    input::{
        CopyObjectInput, DeleteObjectInput, DeleteObjectsInput, GetObjectInput, HeadObjectInput,
        PutObjectInput,
    },
    output::{
        CopyObjectOutput, DeleteObjectOutput, DeleteObjectsOutput, GetObjectOutput,
        HeadObjectOutput, PutObjectOutput,
    },
    request::StreamingBlob,
    types::{
        ChecksumType, CopyObjectResult, DeletedObject, MetadataDirective, ObjectCannedACL,
        ObjectLockLegalHoldStatus, ObjectLockMode, ServerSideEncryption, StorageClass,
        TaggingDirective,
    },
};
use tracing::debug;

use crate::{
    checksums::{ChecksumAlgorithm, compute_checksum},
    error::S3ServiceError,
    provider::RustackS3,
    state::{
        keystore::ObjectStore,
        object::{CannedAcl, ChecksumData, ObjectMetadata, Owner as InternalOwner, S3Object},
    },
    storage::{PreparedObject, StagedUpload},
    utils::{is_valid_if_match, is_valid_if_none_match, parse_copy_source, parse_range_header},
    validation::{validate_content_md5, validate_metadata, validate_object_key},
};

/// Look up an object while preserving delete-marker metadata on GET and HEAD errors.
fn lookup_object<'a>(
    store: &'a ObjectStore,
    key: &str,
    version_id: Option<&str>,
) -> Result<&'a S3Object, S3Error> {
    let object = match version_id {
        Some(id) => store.get_version(key, id),
        None => store.get(key),
    };
    object.ok_or_else(|| {
        if let Some(marker) = store.delete_marker(key, version_id) {
            let code = if version_id.is_some() {
                S3ErrorCode::MethodNotAllowed
            } else {
                S3ErrorCode::NoSuchKey
            };
            let mut error = S3Error::new(code)
                .with_header("x-amz-delete-marker", "true")
                .with_header("x-amz-version-id", marker.version_id.clone());
            if version_id.is_some() {
                error = error.with_header(
                    "Last-Modified",
                    marker
                        .last_modified
                        .format("%a, %d %b %Y %H:%M:%S GMT")
                        .to_string(),
                );
            }
            error
        } else if let Some(id) = version_id {
            S3ServiceError::NoSuchVersion {
                key: key.to_owned(),
                version_id: id.to_owned(),
            }
            .into_s3_error()
        } else {
            S3ServiceError::NoSuchKey {
                key: key.to_owned(),
            }
            .into_s3_error()
        }
    })
}

/// Evaluate conditional read preconditions (`If-Match`, `If-Unmodified-Since`,
/// `If-None-Match`, `If-Modified-Since`) following RFC 9110 §13.2.2 and AWS S3
/// precedence rules.
fn check_read_preconditions(
    etag: &str,
    last_modified: chrono::DateTime<chrono::Utc>,
    if_match: Option<&str>,
    if_unmodified_since: Option<chrono::DateTime<chrono::Utc>>,
    if_none_match: Option<&str>,
    if_modified_since: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(), S3Error> {
    let obj_secs = last_modified.timestamp();

    if let Some(if_match) = if_match {
        if !is_valid_if_match(etag, if_match) {
            return Err(S3ServiceError::PreconditionFailed.into_s3_error());
        }
    } else if let Some(unmodified_since) = if_unmodified_since {
        if obj_secs > unmodified_since.timestamp() {
            return Err(S3ServiceError::PreconditionFailed.into_s3_error());
        }
    }

    if let Some(if_none_match) = if_none_match {
        if !is_valid_if_none_match(etag, if_none_match) {
            return Err(S3ServiceError::NotModified.into_s3_error());
        }
    } else if let Some(modified_since) = if_modified_since {
        if obj_secs <= modified_since.timestamp() {
            return Err(S3ServiceError::NotModified.into_s3_error());
        }
    }

    Ok(())
}

/// Evaluate `CopyObject` source preconditions (`x-amz-copy-source-if-*`).
///
/// Unlike `GetObject`/`HeadObject`, AWS S3 returns `412 PreconditionFailed`
/// whenever ANY copy-source precondition fails (including `CopySourceIfNoneMatch`
/// and `CopySourceIfModifiedSince`).
fn check_copy_source_preconditions(
    etag: &str,
    last_modified: chrono::DateTime<chrono::Utc>,
    if_match: Option<&str>,
    if_unmodified_since: Option<chrono::DateTime<chrono::Utc>>,
    if_none_match: Option<&str>,
    if_modified_since: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(), S3Error> {
    check_read_preconditions(
        etag,
        last_modified,
        if_match,
        if_unmodified_since,
        if_none_match,
        if_modified_since,
    )
    .map_err(|err| {
        if err.code == S3ErrorCode::NotModified {
            S3ServiceError::PreconditionFailed.into_s3_error()
        } else {
            err
        }
    })
}

/// Evaluate write preconditions against the current version while holding the object lock.
pub(crate) fn check_put_preconditions(
    store: &ObjectStore,
    key: &str,
    if_match: Option<&str>,
    if_none_match: Option<&str>,
) -> Result<(), S3Error> {
    let current = store.get(key);
    if let Some(if_match) = if_match {
        let object = current.ok_or_else(|| {
            S3ServiceError::NoSuchKey {
                key: key.to_owned(),
            }
            .into_s3_error()
        })?;
        if !is_valid_if_match(&object.etag, if_match) {
            return Err(S3ServiceError::PreconditionFailed.into_s3_error());
        }
    }
    if let Some(if_none_match) = if_none_match
        && current.is_some_and(|object| !is_valid_if_none_match(&object.etag, if_none_match))
    {
        return Err(S3ServiceError::PreconditionFailed.into_s3_error());
    }
    Ok(())
}

/// Evaluate S3 Conditional Delete preconditions (`If-Match`,
/// `x-amz-if-match-last-modified-time`, `x-amz-if-match-size`) while holding the
/// bucket object lock.
pub(crate) fn check_delete_preconditions(
    store: &ObjectStore,
    key: &str,
    version_id: Option<&str>,
    if_match: Option<&str>,
    if_match_last_modified_time: Option<chrono::DateTime<chrono::Utc>>,
    if_match_size: Option<i64>,
) -> Result<(), S3Error> {
    if if_match.is_none() && if_match_last_modified_time.is_none() && if_match_size.is_none() {
        return Ok(());
    }
    let current = match version_id {
        Some(vid) => store.get_version(key, vid),
        None => store.get(key),
    };
    let Some(object) = current else {
        return Err(S3ServiceError::PreconditionFailed.into_s3_error());
    };
    if let Some(im) = if_match
        && !is_valid_if_match(&object.etag, im)
    {
        return Err(S3ServiceError::PreconditionFailed.into_s3_error());
    }
    if let Some(expected_size) = if_match_size
        && i64::try_from(object.size).ok() != Some(expected_size)
    {
        return Err(S3ServiceError::PreconditionFailed.into_s3_error());
    }
    if let Some(expected_ts) = if_match_last_modified_time
        && object.last_modified.timestamp() != expected_ts.timestamp()
    {
        return Err(S3ServiceError::PreconditionFailed.into_s3_error());
    }
    Ok(())
}

/// Check whether Object Lock (legal hold or retention) prevents deletion of a
/// specific object version.
///
/// # Errors
///
/// Returns `AccessDenied` if the version has a legal hold enabled or an active
/// retention period that cannot be bypassed.
///
/// AWS S3 rules:
/// - DELETE *without* a version ID always succeeds (creates a delete marker).
/// - DELETE *with* a version ID must be rejected if the version has a legal hold enabled or a
///   retention period that has not yet expired.
/// - `BypassGovernanceRetention` allows skipping GOVERNANCE-mode retention checks, but never
///   COMPLIANCE-mode or legal holds.
///
/// Returns `Ok(())` when the deletion is allowed.
fn check_object_lock_for_delete(
    store: &ObjectStore,
    key: &str,
    version_id: &str,
    bypass_governance: bool,
) -> Result<(), S3Error> {
    let Some(obj) = store.get_version(key, version_id) else {
        // Version not found — nothing to protect.
        return Ok(());
    };

    if obj.metadata.object_lock_legal_hold == Some(true) {
        return Err(S3Error::with_message(
            S3ErrorCode::AccessDenied,
            "Object Lock legal hold is enabled on this object",
        ));
    }

    if let Some(retain_until) = obj.metadata.object_lock_retain_until {
        if retain_until > rustack_core::clock::global().now_utc() {
            let is_governance = obj.metadata.object_lock_mode.as_deref() == Some("GOVERNANCE");
            if is_governance && bypass_governance {
                // GOVERNANCE mode retention can be bypassed.
            } else {
                return Err(S3Error::with_message(
                    S3ErrorCode::AccessDenied,
                    "Object Lock retention period has not expired",
                ));
            }
        }
    }

    Ok(())
}

/// Resolve a 1-indexed `partNumber` query parameter into its exact `(start, end)`
/// inclusive byte range within the stored object.
fn resolve_part_byte_range(
    part_number: i32,
    part_sizes: &[u64],
    total_size: u64,
) -> Result<(u64, u64), S3Error> {
    if part_number < 1 {
        return Err(S3Error::with_message(
            S3ErrorCode::InvalidArgument,
            format!("partNumber must be >= 1, got {part_number}"),
        ));
    }
    let idx = usize::try_from(part_number - 1)
        .map_err(|_| S3Error::with_message(S3ErrorCode::InvalidArgument, "invalid partNumber"))?;
    if part_sizes.is_empty() {
        // Non-multipart single-part object: only partNumber=1 is valid.
        if part_number != 1 {
            return Err(S3Error::with_message(
                S3ErrorCode::InvalidRange,
                format!("The requested partnumber {part_number} is not satisfiable"),
            ));
        }
        if total_size == 0 {
            return Ok((0, 0));
        }
        return Ok((0, total_size - 1));
    }
    let Some(&part_len) = part_sizes.get(idx) else {
        return Err(S3Error::with_message(
            S3ErrorCode::InvalidRange,
            format!("The requested partnumber {part_number} is not satisfiable"),
        ));
    };
    let start: u64 = part_sizes.iter().take(idx).copied().sum();
    let end = start.saturating_add(part_len.saturating_sub(1));
    Ok((start, end))
}

/// Evaluate bucket Lifecycle rules against `SimClock` for object reads.
///
/// - If an enabled rule's `Expiration` (`days` or `date`) has elapsed, returns `NoSuchKey`.
/// - If an enabled rule's `Transition` (`days` or `date`) has elapsed and moves the object into
///   `GLACIER` or `DEEP_ARCHIVE`, `GetObject` returns `InvalidObjectState` while `HeadObject`
///   reports the effective transitioned storage class.
fn evaluate_lifecycle_for_read(
    bucket: &crate::state::bucket::S3Bucket,
    key: &str,
    obj: &S3Object,
    is_get_object: bool,
) -> Result<String, S3Error> {
    let now = rustack_core::clock::global().now_utc();
    let mut effective_class = obj.storage_class.clone();

    let lifecycle_guard = bucket.lifecycle.read();
    if let Some(ref cfg) = *lifecycle_guard {
        let age_secs = now.signed_duration_since(obj.last_modified).num_seconds();
        let mut best_transition_days: i64 = -1;

        for rule in &cfg.rules {
            if rule.status != rustack_s3_model::types::ExpirationStatus::Enabled {
                continue;
            }
            let prefix = rule
                .filter
                .as_ref()
                .and_then(|f| {
                    f.prefix
                        .as_deref()
                        .or_else(|| f.and.as_ref().and_then(|a| a.prefix.as_deref()))
                })
                .or(rule.prefix.as_deref())
                .unwrap_or("");
            if !prefix.is_empty() && !key.starts_with(prefix) {
                continue;
            }
            if let Some(ref exp) = rule.expiration {
                let expired_by_days = exp
                    .days
                    .is_some_and(|d| d >= 0 && age_secs >= i64::from(d).saturating_mul(86_400));
                let expired_by_date = exp.date.is_some_and(|dt| now >= dt);
                if expired_by_days || expired_by_date {
                    return Err(S3ServiceError::NoSuchKey {
                        key: key.to_owned(),
                    }
                    .into_s3_error());
                }
            }
            for tr in &rule.transitions {
                let triggered_days = tr
                    .days
                    .filter(|&d| d >= 0 && age_secs >= i64::from(d).saturating_mul(86_400))
                    .map(i64::from);
                let triggered_date = tr.date.filter(|&dt| now >= dt).map(|_| i64::MAX);
                if let Some(rank) = triggered_days.or(triggered_date)
                    && rank >= best_transition_days
                    && let Some(ref sc) = tr.storage_class
                {
                    best_transition_days = rank;
                    sc.as_str().clone_into(&mut effective_class);
                }
            }
        }
    }

    if is_get_object && matches!(effective_class.as_str(), "GLACIER" | "DEEP_ARCHIVE") {
        let restored = obj.metadata.restore_expiry.is_some_and(|exp| exp > now);
        if !restored {
            return Err(S3Error::with_message(
                S3ErrorCode::InvalidObjectState,
                "The operation is not valid for the object's storage class",
            ));
        }
    }
    Ok(effective_class)
}

fn format_restore_header(expiry: Option<chrono::DateTime<chrono::Utc>>) -> Option<String> {
    let now = rustack_core::clock::global().now_utc();
    expiry.filter(|&exp| exp > now).map(|exp| {
        format!(
            "ongoing-request=\"false\", expiry-date=\"{}\"",
            exp.format("%a, %d %b %Y %H:%M:%S GMT")
        )
    })
}

// AWS S3 DTOs use signed integers (i32/i64) for inherently non-negative values
// (sizes, part counts). Casting from u64/u32/usize is safe in practice.
// These handler methods must remain async because some operations involve
// storage I/O.
// Keep handlers lazy and uniformly awaitable at the dispatch boundary, including
// in-memory operations that currently complete without yielding.
#[allow(
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::unused_async,
    clippy::unused_async_trait_impl
)]
impl RustackS3 {
    /// Put (upload) a new object.
    pub async fn handle_put_object(
        &self,
        input: PutObjectInput,
    ) -> Result<PutObjectOutput, S3Error> {
        self.put_object_body(input, None).await
    }

    /// Publish an upload whose bytes were incrementally staged and authenticated by HTTP.
    pub async fn handle_put_object_staged(
        &self,
        input: PutObjectInput,
        upload: std::sync::Arc<crate::storage::StagedUpload>,
    ) -> Result<PutObjectOutput, S3Error> {
        self.put_object_body(input, Some(upload)).await
    }

    #[allow(clippy::too_many_lines)]
    async fn put_object_body(
        &self,
        mut input: PutObjectInput,
        upload: Option<std::sync::Arc<crate::storage::StagedUpload>>,
    ) -> Result<PutObjectOutput, S3Error> {
        let bucket_name = input.bucket.clone();
        let key = input.key.clone();

        validate_object_key(&key).map_err(S3ServiceError::into_s3_error)?;

        // Verify bucket exists.
        let bucket = self
            .state
            .get_bucket(&bucket_name)
            .map_err(S3ServiceError::into_s3_error)?;

        // Take the body out before borrowing other fields from input.
        let body_data = input.body.take().map_or_else(Bytes::new, |b| b.data);

        // Validate Content-MD5 if provided.
        if let Some(ref upload) = upload {
            upload
                .validate_md5(input.content_md5.as_deref())
                .map_err(S3ServiceError::into_s3_error)?;
        } else {
            validate_content_md5(input.content_md5.as_deref(), &body_data)
                .map_err(S3ServiceError::into_s3_error)?;
        }

        // Extract metadata from the request.
        let metadata = build_metadata(&input);
        validate_metadata(&metadata.user_metadata).map_err(S3ServiceError::into_s3_error)?;

        // Determine version ID based on versioning status.
        let version_id = if bucket.is_versioning_enabled() {
            crate::utils::generate_version_id()
        } else {
            "null".to_owned()
        };

        let checksum = resolve_put_checksum(&input, upload.as_deref(), &body_data)
            .map_err(S3ServiceError::into_s3_error)?;

        let prepared = if let Some(upload) = upload {
            PreparedObject::staged(upload)
        } else {
            self.storage
                .prepare_object(body_data)
                .await
                .map_err(S3ServiceError::into_s3_error)?
        };

        // Build the S3Object.
        let owner = InternalOwner::default();
        let obj = S3Object {
            key: key.clone(),
            version_id: version_id.clone(),
            etag: prepared.result.etag.clone(),
            size: prepared.result.size,
            last_modified: rustack_core::clock::global().now_utc(),
            storage_class: input
                .storage_class
                .as_ref()
                .map_or_else(|| "STANDARD".to_owned(), StorageClass::as_str_owned),
            metadata,
            owner,
            checksum: Some(checksum.clone()),
            parts_count: None,
            part_etags: Vec::new(),
            part_sizes: Vec::new(),
        };

        // Check preconditions and publish the prepared body and metadata under one lock.
        let write_result = {
            let mut store = bucket.objects.write();
            check_put_preconditions(
                &store,
                &key,
                input.if_match.as_deref(),
                input.if_none_match.as_deref(),
            )?;
            let result = self
                .storage
                .publish_object(&bucket_name, &key, &version_id, prepared);
            store.put(obj);
            result
        };

        debug!(bucket = %bucket_name, key = %key, version_id = %version_id, "put_object completed");

        let real_version_id = if version_id == "null" {
            None
        } else {
            Some(version_id.clone())
        };

        self.emit_object_event(
            &bucket_name,
            "s3:ObjectCreated:Put",
            &key,
            write_result.size,
            Some(write_result.etag.clone()),
            real_version_id.clone(),
        );

        let sse_out = input.server_side_encryption.or_else(|| {
            bucket
                .encryption
                .read()
                .as_ref()
                .map(|enc| ServerSideEncryption::from(enc.sse_algorithm.as_str()))
        });
        let cksum = checksum_to_fields(&checksum);
        if let Some(rep_status) = self
            .maybe_replicate_object(&bucket, &key, &version_id, &input.metadata)
            .await
        {
            let mut store = bucket.objects.write();
            if let Some(stored) = store.get_mut(&key) {
                stored.metadata.user_metadata.insert(
                    "rustack-replication-status".to_owned(),
                    rep_status.as_str().to_owned(),
                );
            }
        }
        Ok(PutObjectOutput {
            e_tag: Some(write_result.etag),
            version_id: real_version_id,
            server_side_encryption: sse_out,
            ssekms_key_id: input.ssekms_key_id,
            checksum_crc32: cksum.crc32,
            checksum_crc32c: cksum.crc32c,
            checksum_crc64nvme: cksum.crc64nvme,
            checksum_sha1: cksum.sha1,
            checksum_sha256: cksum.sha256,
            checksum_type: cksum.checksum_type,
            ..PutObjectOutput::default()
        })
    }

    async fn maybe_replicate_object(
        &self,
        source_bucket: &crate::state::bucket::S3Bucket,
        key: &str,
        version_id: &str,
        user_meta: &std::collections::HashMap<String, String>,
    ) -> Option<rustack_s3_model::types::ReplicationStatus> {
        if user_meta.contains_key("rustack-replicated") {
            return Some(rustack_s3_model::types::ReplicationStatus::Replica);
        }
        let rules: Vec<(String, String)> = {
            let guard = source_bucket.replication.read();
            let cfg = guard.as_ref()?;
            cfg.get("rules")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|r| {
                            let status = r.get("status").and_then(serde_json::Value::as_str)?;
                            if !status.eq_ignore_ascii_case("Enabled") {
                                return None;
                            }
                            let prefix = r
                                .get("prefix")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("");
                            if !key.starts_with(prefix) {
                                return None;
                            }
                            let dest_bucket = r
                                .get("destinationBucket")
                                .and_then(serde_json::Value::as_str)?;
                            Some((prefix.to_owned(), dest_bucket.to_owned()))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        if rules.is_empty() {
            return None;
        }
        let Ok(body_bytes) = self
            .storage
            .read_object(&source_bucket.name, key, version_id, None)
            .await
        else {
            return Some(rustack_s3_model::types::ReplicationStatus::Failed);
        };
        let mut all_ok = true;
        for (_, dest_bucket) in rules {
            if dest_bucket == source_bucket.name {
                continue;
            }
            let mut replica_meta = user_meta.clone();
            replica_meta.insert("rustack-replicated".to_owned(), "true".to_owned());
            let put_in = PutObjectInput {
                bucket: dest_bucket,
                key: key.to_owned(),
                body: Some(rustack_s3_model::StreamingBlob::new(body_bytes.clone())),
                metadata: replica_meta,
                ..Default::default()
            };
            if Box::pin(self.put_object_body(put_in, None)).await.is_err() {
                all_ok = false;
            }
        }
        Some(if all_ok {
            rustack_s3_model::types::ReplicationStatus::Completed
        } else {
            rustack_s3_model::types::ReplicationStatus::Failed
        })
    }

    /// Get (download) an object.
    pub async fn handle_get_object(
        &self,
        input: GetObjectInput,
    ) -> Result<GetObjectOutput, S3Error> {
        self.get_object_body(input, false)
            .await
            .map(|(output, _)| output)
    }

    /// Get validated response metadata plus a bounded streaming file when available.
    pub async fn handle_get_object_streaming(
        &self,
        input: GetObjectInput,
    ) -> Result<(GetObjectOutput, Option<crate::storage::StagedRead>), S3Error> {
        self.get_object_body(input, true).await
    }

    // Metadata projection retains the existing GetObject operation's field-by-field mapping.
    #[allow(clippy::too_many_lines)]
    async fn get_object_body(
        &self,
        input: GetObjectInput,
        streaming: bool,
    ) -> Result<(GetObjectOutput, Option<crate::storage::StagedRead>), S3Error> {
        let bucket_name = input.bucket;
        let key = input.key;
        let version_id_param = input.version_id;
        let if_match_param = input.if_match;
        let if_unmodified_since_param = input.if_unmodified_since;
        let if_none_match_param = input.if_none_match;
        let if_modified_since_param = input.if_modified_since;
        let range_param = input.range;
        let part_number_param = input.part_number;
        let checksum_mode = input.checksum_mode;

        // S3 response header overrides (from query parameters in presigned URLs).
        let override_cache_control = input.response_cache_control;
        let override_content_disposition = input.response_content_disposition;
        let override_content_encoding = input.response_content_encoding;
        let override_content_language = input.response_content_language;
        let override_content_type = input.response_content_type;
        let override_expires = input.response_expires;

        // Look up the object and extract all needed data while holding the lock.
        // The lock must be dropped before any `.await` calls since parking_lot
        // guards are `!Send`.
        let (
            obj_size,
            obj_etag,
            obj_last_modified,
            obj_version_id,
            obj_storage_class,
            obj_meta,
            obj_parts_count,
            obj_part_sizes,
            obj_checksum,
            version_for_storage,
        ) = {
            let bucket = self
                .state
                .get_bucket(&bucket_name)
                .map_err(S3ServiceError::into_s3_error)?;

            let store = bucket.objects.read();
            let obj = lookup_object(&store, &key, version_id_param.as_deref())?;
            let effective_storage_class = evaluate_lifecycle_for_read(&bucket, &key, obj, true)?;

            // Conditional request checks.
            check_read_preconditions(
                &obj.etag,
                obj.last_modified,
                if_match_param.as_deref(),
                if_unmodified_since_param,
                if_none_match_param.as_deref(),
                if_modified_since_param,
            )?;

            let version_id_opt = if obj.version_id == "null" {
                None
            } else {
                Some(obj.version_id.clone())
            };

            (
                obj.size,
                obj.etag.clone(),
                obj.last_modified,
                version_id_opt,
                effective_storage_class,
                obj.metadata.clone(),
                obj.parts_count,
                obj.part_sizes.clone(),
                obj.checksum.clone(),
                obj.version_id.clone(),
            )
        };

        // Parse partNumber or Range header if provided.
        let range = if let Some(part_num) = part_number_param {
            Some(resolve_part_byte_range(
                part_num,
                &obj_part_sizes,
                obj_size,
            )?)
        } else if let Some(ref range_value) = range_param {
            let (start, end) =
                parse_range_header(range_value, obj_size).map_err(S3ServiceError::into_s3_error)?;
            Some((start, end))
        } else {
            None
        };

        let staged = if streaming {
            self.storage
                .staged_object(&bucket_name, &key, &version_for_storage)
                .map(|upload| {
                    let (offset, length) = range.map_or((0, obj_size), |(start, end)| {
                        (start, end.saturating_sub(start).saturating_add(1))
                    });
                    crate::storage::StagedRead {
                        upload,
                        offset,
                        length,
                    }
                })
        } else {
            None
        };
        let (body, content_length) = if let Some(ref staged) = staged {
            (
                None,
                i64::try_from(staged.length)
                    .map_err(|_| S3ServiceError::InvalidRange.into_s3_error())?,
            )
        } else {
            let data = self
                .storage
                .read_object(&bucket_name, &key, &version_for_storage, range)
                .await
                .map_err(S3ServiceError::into_s3_error)?;
            let length = data.len() as i64;
            (Some(StreamingBlob::new(data)), length)
        };

        let content_range = range.map(|(start, end)| format!("bytes {start}-{end}/{obj_size}"));

        let content_type = Some(
            obj_meta
                .content_type
                .clone()
                .unwrap_or_else(|| "binary/octet-stream".to_owned()),
        );

        let metadata = if obj_meta.user_metadata.is_empty() {
            HashMap::default()
        } else {
            obj_meta.user_metadata.clone()
        };

        // Only return checksums when ChecksumMode=ENABLED (matching AWS behavior)
        // and the request is for the full object (not a range request). A range
        // response covers a subset of the object data, so the full-object
        // checksum would not match and SDKs would reject the response.
        let checksum_enabled = checksum_mode
            .as_ref()
            .is_some_and(|m| m.as_str() == "ENABLED");
        let cksum = if checksum_enabled && range.is_none() {
            obj_checksum.as_ref().map(checksum_to_fields)
        } else {
            None
        };
        let replication_status = metadata
            .get("rustack-replication-status")
            .map(|s| rustack_s3_model::types::ReplicationStatus::from(s.as_str()));
        let output = GetObjectOutput {
            accept_ranges: Some("bytes".to_owned()),
            body,
            cache_control: override_cache_control.or(obj_meta.cache_control),
            checksum_crc32: cksum.as_ref().and_then(|c| c.crc32.clone()),
            checksum_crc32c: cksum.as_ref().and_then(|c| c.crc32c.clone()),
            checksum_crc64nvme: cksum.as_ref().and_then(|c| c.crc64nvme.clone()),
            checksum_sha1: cksum.as_ref().and_then(|c| c.sha1.clone()),
            checksum_sha256: cksum.as_ref().and_then(|c| c.sha256.clone()),
            checksum_type: cksum.as_ref().and_then(|c| c.checksum_type.clone()),
            content_disposition: override_content_disposition.or(obj_meta.content_disposition),
            content_encoding: override_content_encoding.or(obj_meta.content_encoding),
            content_language: override_content_language.or(obj_meta.content_language),
            content_length: Some(content_length),
            content_range,
            content_type: override_content_type.or(content_type),
            expires: override_expires
                .map(|dt| dt.to_rfc2822())
                .or(obj_meta.expires),
            e_tag: Some(obj_etag),
            last_modified: Some(obj_last_modified),
            metadata,
            object_lock_legal_hold_status: obj_meta
                .object_lock_legal_hold
                .filter(|&v| v)
                .map(|_| ObjectLockLegalHoldStatus::from("ON")),
            object_lock_mode: obj_meta
                .object_lock_mode
                .as_deref()
                .map(ObjectLockMode::from),
            object_lock_retain_until_date: obj_meta.object_lock_retain_until,
            parts_count: obj_parts_count.map(|n| n as i32),
            replication_status,
            restore: format_restore_header(obj_meta.restore_expiry),
            sse_customer_algorithm: obj_meta.sse_customer_algorithm,
            sse_customer_key_md5: obj_meta.sse_customer_key_md5,
            ssekms_key_id: obj_meta.sse_kms_key_id,
            server_side_encryption: obj_meta
                .sse_algorithm
                .as_deref()
                .map(ServerSideEncryption::from),
            storage_class: Some(StorageClass::from(obj_storage_class.as_str())),
            version_id: obj_version_id,
            ..GetObjectOutput::default()
        };
        Ok((output, staged))
    }

    /// Restore an archived (`GLACIER` / `DEEP_ARCHIVE`) object for `days` days
    /// driven by `SimClock`.
    ///
    /// Returns `Ok(true)` if a new restore was started (`202 Accepted`), or
    /// `Ok(false)` if an active restore copy already existed (`200 OK`).
    pub fn handle_restore_object(
        &self,
        bucket_name: &str,
        key: &str,
        version_id: Option<&str>,
        days: u32,
    ) -> Result<bool, S3Error> {
        let bucket = self
            .state
            .get_bucket(bucket_name)
            .map_err(S3ServiceError::into_s3_error)?;
        let mut store = bucket.objects.write();
        let obj = match version_id {
            Some(vid) => store.get_version_mut(key, vid),
            None => store.get_mut(key),
        }
        .ok_or_else(|| {
            S3ServiceError::NoSuchKey {
                key: key.to_owned(),
            }
            .into_s3_error()
        })?;
        let now = rustack_core::clock::global().now_utc();
        let already_restored = obj.metadata.restore_expiry.is_some_and(|exp| exp > now);
        let ttl_days = i64::from(days.max(1));
        obj.metadata.restore_expiry = Some(now + chrono::Duration::days(ttl_days));
        Ok(!already_restored)
    }

    /// Head object (get metadata without body).
    #[allow(clippy::too_many_lines)]
    pub async fn handle_head_object(
        &self,
        input: HeadObjectInput,
    ) -> Result<HeadObjectOutput, S3Error> {
        let bucket_name = input.bucket;
        let key = input.key;
        let version_id_param = input.version_id;
        let checksum_mode = input.checksum_mode;

        // S3 response header overrides (from query parameters in presigned URLs).
        let override_cache_control = input.response_cache_control;
        let override_content_disposition = input.response_content_disposition;
        let override_content_encoding = input.response_content_encoding;
        let override_content_language = input.response_content_language;
        let override_content_type = input.response_content_type;
        let override_expires = input.response_expires;

        let bucket = self
            .state
            .get_bucket(&bucket_name)
            .map_err(S3ServiceError::into_s3_error)?;

        let store = bucket.objects.read();
        let obj = lookup_object(&store, &key, version_id_param.as_deref())?;
        let effective_storage_class = evaluate_lifecycle_for_read(&bucket, &key, obj, false)?;

        // Conditional request checks (matching GetObject semantics).
        check_read_preconditions(
            &obj.etag,
            obj.last_modified,
            input.if_match.as_deref(),
            input.if_unmodified_since,
            input.if_none_match.as_deref(),
            input.if_modified_since,
        )?;

        // Parse partNumber or Range header if provided.
        let range = if let Some(part_num) = input.part_number {
            Some(resolve_part_byte_range(
                part_num,
                &obj.part_sizes,
                obj.size,
            )?)
        } else if let Some(ref range_value) = input.range {
            let (start, end) =
                parse_range_header(range_value, obj.size).map_err(S3ServiceError::into_s3_error)?;
            Some((start, end))
        } else {
            None
        };

        let (content_length, content_range) = match range {
            Some((start, end)) => (
                end.saturating_sub(start).saturating_add(1) as i64,
                Some(format!("bytes {start}-{end}/{}", obj.size)),
            ),
            None => (obj.size as i64, None),
        };

        let obj_version_id = if obj.version_id == "null" {
            None
        } else {
            Some(obj.version_id.clone())
        };

        let content_type = Some(
            obj.metadata
                .content_type
                .clone()
                .unwrap_or_else(|| "binary/octet-stream".to_owned()),
        );

        let metadata = if obj.metadata.user_metadata.is_empty() {
            HashMap::default()
        } else {
            obj.metadata.user_metadata.clone()
        };

        // Only return checksums when ChecksumMode=ENABLED (matching AWS behavior)
        // and the request is for the full object (not a range request).
        let checksum_enabled = checksum_mode
            .as_ref()
            .is_some_and(|m| m.as_str() == "ENABLED");
        let cksum = if checksum_enabled && range.is_none() {
            obj.checksum.as_ref().map(checksum_to_fields)
        } else {
            None
        };
        let output = HeadObjectOutput {
            accept_ranges: Some("bytes".to_owned()),
            cache_control: override_cache_control.or(obj.metadata.cache_control.clone()),
            checksum_crc32: cksum.as_ref().and_then(|c| c.crc32.clone()),
            checksum_crc32c: cksum.as_ref().and_then(|c| c.crc32c.clone()),
            checksum_crc64nvme: cksum.as_ref().and_then(|c| c.crc64nvme.clone()),
            checksum_sha1: cksum.as_ref().and_then(|c| c.sha1.clone()),
            checksum_sha256: cksum.as_ref().and_then(|c| c.sha256.clone()),
            checksum_type: cksum.as_ref().and_then(|c| c.checksum_type.clone()),
            content_disposition: override_content_disposition
                .or(obj.metadata.content_disposition.clone()),
            content_encoding: override_content_encoding.or(obj.metadata.content_encoding.clone()),
            content_language: override_content_language.or(obj.metadata.content_language.clone()),
            content_length: Some(content_length),
            content_range,
            content_type: override_content_type.or(content_type),
            expires: override_expires
                .map(|dt| dt.to_rfc2822())
                .or_else(|| obj.metadata.expires.clone()),
            e_tag: Some(obj.etag.clone()),
            last_modified: Some(obj.last_modified),
            metadata,
            object_lock_legal_hold_status: obj
                .metadata
                .object_lock_legal_hold
                .filter(|&v| v)
                .map(|_| ObjectLockLegalHoldStatus::from("ON")),
            object_lock_mode: obj
                .metadata
                .object_lock_mode
                .as_deref()
                .map(ObjectLockMode::from),
            object_lock_retain_until_date: obj.metadata.object_lock_retain_until,
            parts_count: obj.parts_count.map(|n| n as i32),
            restore: format_restore_header(obj.metadata.restore_expiry),
            sse_customer_algorithm: obj.metadata.sse_customer_algorithm.clone(),
            sse_customer_key_md5: obj.metadata.sse_customer_key_md5.clone(),
            ssekms_key_id: obj.metadata.sse_kms_key_id.clone(),
            server_side_encryption: obj
                .metadata
                .sse_algorithm
                .as_deref()
                .map(ServerSideEncryption::from),
            storage_class: Some(StorageClass::from(effective_storage_class.as_str())),
            version_id: obj_version_id,
            ..HeadObjectOutput::default()
        };
        Ok(output)
    }

    /// Delete a single object.
    pub async fn handle_delete_object(
        &self,
        input: DeleteObjectInput,
    ) -> Result<DeleteObjectOutput, S3Error> {
        let bucket_name = input.bucket;
        let key = input.key;

        let bucket = self
            .state
            .get_bucket(&bucket_name)
            .map_err(S3ServiceError::into_s3_error)?;

        let (delete_marker_version_id, version_id_to_remove) =
            if let Some(version_id) = &input.version_id {
                // Delete a specific version.
                let bypass = input.bypass_governance_retention.unwrap_or(false);
                let mut store = bucket.objects.write();
                check_delete_preconditions(
                    &store,
                    &key,
                    Some(version_id),
                    input.if_match.as_deref(),
                    input.if_match_last_modified_time,
                    input.if_match_size,
                )?;
                check_object_lock_for_delete(&store, &key, version_id, bypass)?;
                let removed = store.delete_version(&key, version_id);
                if let Some(ref version) = removed {
                    self.storage
                        .delete_object(&bucket_name, &key, version.version_id());
                }
                let is_dm = removed
                    .as_ref()
                    .is_some_and(crate::state::object::ObjectVersion::is_delete_marker);
                (is_dm, removed.map(|v| v.version_id().to_owned()))
            } else {
                // Delete without version: in versioned bucket, create delete marker.
                let mut store = bucket.objects.write();
                check_delete_preconditions(
                    &store,
                    &key,
                    None,
                    input.if_match.as_deref(),
                    input.if_match_last_modified_time,
                    input.if_match_size,
                )?;
                let (dm_id, _had) = store.delete_versioned(&key, &InternalOwner::default());
                if dm_id.is_none() {
                    // Un-versioned bucket: remove the storage data.
                    self.storage.delete_object(&bucket_name, &key, "null");
                }
                (dm_id.is_some(), dm_id)
            };

        debug!(bucket = %bucket_name, key = %key, "delete_object completed");

        self.emit_object_event(
            &bucket_name,
            "s3:ObjectRemoved:Delete",
            &key,
            0,
            None,
            version_id_to_remove.clone(),
        );

        Ok(DeleteObjectOutput {
            delete_marker: if delete_marker_version_id {
                Some(true)
            } else {
                None
            },
            request_charged: None,
            version_id: version_id_to_remove,
        })
    }

    /// Delete multiple objects (bulk delete).
    pub async fn handle_delete_objects(
        &self,
        input: DeleteObjectsInput,
    ) -> Result<DeleteObjectsOutput, S3Error> {
        let bucket_name = input.bucket;

        let bucket = self
            .state
            .get_bucket(&bucket_name)
            .map_err(S3ServiceError::into_s3_error)?;

        let bypass = input.bypass_governance_retention.unwrap_or(false);
        let delete_request = input.delete;

        let objects = delete_request.objects;
        let quiet = delete_request.quiet.unwrap_or(false);

        let mut deleted: Vec<DeletedObject> = Vec::with_capacity(objects.len());
        let mut errors: Vec<rustack_s3_model::types::Error> = Vec::new();
        let mut storage_deletes: Vec<(String, String)> = Vec::with_capacity(objects.len());

        // Acquire the bucket metadata write lock once for the whole batch
        // instead of re-acquiring up to 1,000 times, then remove object payloads
        // from storage outside the metadata lock.
        {
            let mut store = bucket.objects.write();
            for obj_id in objects {
                let key = obj_id.key;
                let version_id = obj_id.version_id;

                if let Err(precond_err) = check_delete_preconditions(
                    &store,
                    &key,
                    version_id.as_deref(),
                    obj_id.e_tag.as_deref(),
                    obj_id.last_modified_time,
                    obj_id.size,
                ) {
                    errors.push(rustack_s3_model::types::Error {
                        code: Some(precond_err.code.as_str().to_owned()),
                        key: Some(key),
                        message: Some(precond_err.message),
                        version_id,
                    });
                    continue;
                }

                if let Some(ref vid) = version_id {
                    if let Err(lock_err) = check_object_lock_for_delete(&store, &key, vid, bypass) {
                        errors.push(rustack_s3_model::types::Error {
                            code: Some(lock_err.code.as_str().to_owned()),
                            key: Some(key),
                            message: Some(lock_err.message),
                            version_id: Some(vid.clone()),
                        });
                        continue;
                    }
                    let removed = store.delete_version(&key, vid);
                    if let Some(ref version) = removed {
                        storage_deletes.push((key.clone(), version.version_id().to_owned()));
                    }
                    let is_dm = removed
                        .as_ref()
                        .is_some_and(crate::state::object::ObjectVersion::is_delete_marker);
                    deleted.push(DeletedObject {
                        delete_marker: if is_dm { Some(true) } else { None },
                        delete_marker_version_id: if is_dm { Some(vid.clone()) } else { None },
                        key: Some(key),
                        version_id: Some(vid.clone()),
                    });
                } else {
                    let (dm_id, _had) = store.delete_versioned(&key, &InternalOwner::default());
                    if dm_id.is_none() {
                        storage_deletes.push((key.clone(), "null".to_owned()));
                    }
                    deleted.push(DeletedObject {
                        delete_marker: dm_id.as_ref().map(|_| true),
                        delete_marker_version_id: dm_id.clone(),
                        key: Some(key),
                        version_id: dm_id,
                    });
                }
            }
        }

        for (key, version_id) in storage_deletes {
            self.storage.delete_object(&bucket_name, &key, &version_id);
        }

        for item in &deleted {
            if let Some(ref key) = item.key {
                self.emit_object_event(
                    &bucket_name,
                    "s3:ObjectRemoved:Delete",
                    key,
                    0,
                    None,
                    item.version_id.clone(),
                );
            }
        }

        debug!(
            bucket = %bucket_name,
            deleted_count = deleted.len(),
            error_count = errors.len(),
            "delete_objects completed"
        );

        Ok(DeleteObjectsOutput {
            deleted: if quiet { Vec::new() } else { deleted },
            errors,
            request_charged: None,
        })
    }

    /// Copy an object from a source to a destination.
    #[allow(clippy::too_many_lines)]
    pub async fn handle_copy_object(
        &self,
        input: CopyObjectInput,
    ) -> Result<CopyObjectOutput, S3Error> {
        let dst_bucket = input.bucket.clone();
        let dst_key = input.key.clone();

        validate_object_key(&dst_key).map_err(S3ServiceError::into_s3_error)?;

        let (src_bucket, src_key, src_version_id) =
            parse_copy_source(&input.copy_source).map_err(S3ServiceError::into_s3_error)?;

        // Look up source object to get its metadata.
        // Keep this entire block synchronous -- no awaits while the lock is held.
        let (src_metadata, src_checksum, src_version_for_storage) = {
            let src_bucket_ref = self
                .state
                .get_bucket(&src_bucket)
                .map_err(S3ServiceError::into_s3_error)?;

            let src_store = src_bucket_ref.objects.read();
            let src_obj = if let Some(ref vid) = src_version_id {
                src_store.get_version(&src_key, vid).ok_or_else(|| {
                    S3ServiceError::NoSuchVersion {
                        key: src_key.clone(),
                        version_id: vid.clone(),
                    }
                    .into_s3_error()
                })?
            } else {
                src_store.get(&src_key).ok_or_else(|| {
                    S3ServiceError::NoSuchKey {
                        key: src_key.clone(),
                    }
                    .into_s3_error()
                })?
            };

            check_copy_source_preconditions(
                &src_obj.etag,
                src_obj.last_modified,
                input.copy_source_if_match.as_deref(),
                input.copy_source_if_unmodified_since,
                input.copy_source_if_none_match.as_deref(),
                input.copy_source_if_modified_since,
            )?;

            (
                src_obj.metadata.clone(),
                src_obj.checksum.clone(),
                src_obj.version_id.clone(),
            )
        };

        // Determine destination versioning.
        let dst_bucket_ref = self
            .state
            .get_bucket(&dst_bucket)
            .map_err(S3ServiceError::into_s3_error)?;

        let dst_version_id = if dst_bucket_ref.is_versioning_enabled() {
            crate::utils::generate_version_id()
        } else {
            "null".to_owned()
        };

        // Drop the bucket ref before await to avoid holding it across await points.
        drop(dst_bucket_ref);

        let prepared = self
            .storage
            .prepare_copy(&src_bucket, &src_key, &src_version_for_storage)
            .await
            .map_err(|e| S3ServiceError::Internal(anyhow::anyhow!("{e}")).into_s3_error())?;

        // Determine metadata: use source metadata unless MetadataDirective is REPLACE.
        let mut metadata = if input
            .metadata_directive
            .as_ref()
            .is_some_and(|d| *d == MetadataDirective::Replace)
        {
            build_metadata_for_copy(&input)
        } else {
            src_metadata.clone()
        };

        // Honor TaggingDirective independently of MetadataDirective (AWS default is COPY).
        if input
            .tagging_directive
            .as_ref()
            .is_some_and(|d| *d == TaggingDirective::Replace)
        {
            metadata.tagging = input
                .tagging
                .as_deref()
                .map(parse_tagging_header)
                .unwrap_or_default();
        } else {
            metadata.tagging = src_metadata.tagging;
        }

        let storage_class = input
            .storage_class
            .as_ref()
            .map_or_else(|| "STANDARD".to_owned(), StorageClass::as_str_owned);

        let now = rustack_core::clock::global().now_utc();
        let dst_obj = S3Object {
            key: dst_key.clone(),
            version_id: dst_version_id.clone(),
            etag: prepared.result.etag.clone(),
            size: prepared.result.size,
            last_modified: now,
            storage_class,
            metadata,
            owner: InternalOwner::default(),
            checksum: src_checksum,
            parts_count: None,
            part_etags: Vec::new(),
            part_sizes: Vec::new(),
        };

        // Re-acquire the bucket ref to store the object.
        let dst_bucket_ref = self
            .state
            .get_bucket(&dst_bucket)
            .map_err(S3ServiceError::into_s3_error)?;
        let write_result = {
            let mut store = dst_bucket_ref.objects.write();
            check_put_preconditions(
                &store,
                &dst_key,
                input.if_match.as_deref(),
                input.if_none_match.as_deref(),
            )?;
            let result =
                self.storage
                    .publish_object(&dst_bucket, &dst_key, &dst_version_id, prepared);
            store.put(dst_obj);
            result
        };

        debug!(
            src_bucket = %src_bucket,
            src_key = %src_key,
            dst_bucket = %dst_bucket,
            dst_key = %dst_key,
            "copy_object completed"
        );

        let real_version_id = if dst_version_id == "null" {
            None
        } else {
            Some(dst_version_id)
        };

        self.emit_object_event(
            &dst_bucket,
            "s3:ObjectCreated:Copy",
            &dst_key,
            write_result.size,
            Some(write_result.etag.clone()),
            real_version_id.clone(),
        );

        let copy_result = CopyObjectResult {
            e_tag: Some(write_result.etag),
            last_modified: Some(now),
            ..CopyObjectResult::default()
        };

        Ok(CopyObjectOutput {
            copy_object_result: Some(copy_result),
            copy_source_version_id: src_version_id,
            version_id: real_version_id,
            ..CopyObjectOutput::default()
        })
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Helper trait to get an owned string from a [`StorageClass`] reference.
///
/// This avoids closure type inference issues when calling `as_str()` through
/// `Option::map_or_else`.
trait AsStrOwned {
    /// Return `as_str().to_owned()`.
    fn as_str_owned(&self) -> String;
}

impl AsStrOwned for StorageClass {
    fn as_str_owned(&self) -> String {
        self.as_str().to_owned()
    }
}

/// Build [`ObjectMetadata`] from a [`PutObjectInput`].
fn build_metadata(input: &PutObjectInput) -> ObjectMetadata {
    let user_metadata = input.metadata.clone();

    // Parse tagging from the x-amz-tagging header.
    let tagging = input
        .tagging
        .as_deref()
        .map(parse_tagging_header)
        .unwrap_or_default();

    let acl = parse_acl(input.acl.as_ref());

    ObjectMetadata {
        content_type: input.content_type.clone(),
        content_encoding: input.content_encoding.clone(),
        content_disposition: input.content_disposition.clone(),
        content_language: input.content_language.clone(),
        cache_control: input.cache_control.clone(),
        expires: input.expires.clone(),
        user_metadata,
        sse_algorithm: input
            .server_side_encryption
            .as_ref()
            .map(|sse: &ServerSideEncryption| sse.as_str().to_owned()),
        sse_kms_key_id: input.ssekms_key_id.clone(),
        sse_bucket_key_enabled: input.bucket_key_enabled,
        sse_customer_algorithm: input.sse_customer_algorithm.clone(),
        sse_customer_key_md5: input.sse_customer_key_md5.clone(),
        tagging,
        acl,
        object_lock_mode: input
            .object_lock_mode
            .as_ref()
            .map(|m: &ObjectLockMode| m.as_str().to_owned()),
        object_lock_retain_until: input.object_lock_retain_until_date,
        object_lock_legal_hold: input
            .object_lock_legal_hold_status
            .as_ref()
            .map(|s: &ObjectLockLegalHoldStatus| s.as_str() == "ON"),
        restore_expiry: None,
    }
}

/// Build [`ObjectMetadata`] for a copy operation with REPLACE directive.
fn build_metadata_for_copy(input: &CopyObjectInput) -> ObjectMetadata {
    let user_metadata = input.metadata.clone();

    let tagging = input
        .tagging
        .as_deref()
        .map(parse_tagging_header)
        .unwrap_or_default();

    let acl = parse_acl(input.acl.as_ref());

    ObjectMetadata {
        content_type: input.content_type.clone(),
        content_encoding: input.content_encoding.clone(),
        content_disposition: input.content_disposition.clone(),
        content_language: input.content_language.clone(),
        cache_control: input.cache_control.clone(),
        expires: input.expires.clone(),
        user_metadata,
        sse_algorithm: input
            .server_side_encryption
            .as_ref()
            .map(|sse: &ServerSideEncryption| sse.as_str().to_owned()),
        sse_kms_key_id: input.ssekms_key_id.clone(),
        sse_bucket_key_enabled: input.bucket_key_enabled,
        sse_customer_algorithm: input.sse_customer_algorithm.clone(),
        sse_customer_key_md5: input.sse_customer_key_md5.clone(),
        tagging,
        acl,
        object_lock_mode: input
            .object_lock_mode
            .as_ref()
            .map(|m: &ObjectLockMode| m.as_str().to_owned()),
        object_lock_retain_until: input.object_lock_retain_until_date,
        object_lock_legal_hold: input
            .object_lock_legal_hold_status
            .as_ref()
            .map(|s: &ObjectLockLegalHoldStatus| s.as_str() == "ON"),
        restore_expiry: None,
    }
}

/// Parse an optional [`ObjectCannedACL`] into our internal [`CannedAcl`].
fn parse_acl(acl: Option<&ObjectCannedACL>) -> CannedAcl {
    acl.and_then(|a| a.as_str().parse::<CannedAcl>().ok())
        .unwrap_or_default()
}

/// Parse the `x-amz-tagging` URL-encoded query string into tag pairs.
pub(super) fn parse_tagging_header(tagging: &str) -> Vec<(String, String)> {
    tagging
        .split('&')
        .filter(|s| !s.is_empty())
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let key = percent_encoding::percent_decode_str(k)
                .decode_utf8()
                .ok()?
                .to_string();
            let value = percent_encoding::percent_decode_str(v)
                .decode_utf8()
                .ok()?
                .to_string();
            Some((key, value))
        })
        .collect()
}

/// Holds the individual checksum fields for populating output structs.
struct ChecksumFields {
    crc32: Option<String>,
    crc32c: Option<String>,
    crc64nvme: Option<String>,
    sha1: Option<String>,
    sha256: Option<String>,
    checksum_type: Option<ChecksumType>,
}

/// Map a [`ChecksumData`] to individual output fields.
fn checksum_to_fields(checksum: &ChecksumData) -> ChecksumFields {
    let mut fields = ChecksumFields {
        crc32: None,
        crc32c: None,
        crc64nvme: None,
        sha1: None,
        sha256: None,
        checksum_type: None,
    };
    match checksum.algorithm.as_str() {
        "CRC32" => fields.crc32 = Some(checksum.value.clone()),
        "CRC32C" => fields.crc32c = Some(checksum.value.clone()),
        "CRC64NVME" => fields.crc64nvme = Some(checksum.value.clone()),
        "SHA1" => fields.sha1 = Some(checksum.value.clone()),
        "SHA256" => fields.sha256 = Some(checksum.value.clone()),
        _ => {}
    }
    fields.checksum_type = Some(match checksum.checksum_type.as_str() {
        "COMPOSITE" => ChecksumType::Composite,
        _ => ChecksumType::FullObject,
    });
    fields
}

/// Validate the supplied checksum or compute the default CRC32.
fn resolve_put_checksum(
    input: &PutObjectInput,
    upload: Option<&StagedUpload>,
    body: &[u8],
) -> Result<ChecksumData, S3ServiceError> {
    let compute = |algorithm| match upload {
        Some(upload) => upload.checksum(algorithm),
        None => Ok(compute_checksum(algorithm, body)),
    };
    if let Some(checksum) = extract_checksum_from_put(input)? {
        let algorithm = ChecksumAlgorithm::from_str(&checksum.algorithm)
            .map_err(|_| S3ServiceError::BadDigest)?;
        if checksum.value != compute(algorithm)? {
            return Err(S3ServiceError::BadDigest);
        }
        return Ok(checksum);
    }
    Ok(ChecksumData {
        algorithm: "CRC32".to_owned(),
        value: compute(ChecksumAlgorithm::Crc32)?,
        checksum_type: "FULL_OBJECT".to_owned(),
    })
}

/// Extract checksum data from a [`PutObjectInput`] if any checksum fields are
/// set.
///
/// Returns an error if multiple checksum fields are set (only one is allowed
/// per request, matching AWS behavior).
fn extract_checksum_from_put(
    input: &PutObjectInput,
) -> Result<Option<ChecksumData>, S3ServiceError> {
    let candidates: [(&str, &Option<String>); 5] = [
        ("CRC32", &input.checksum_crc32),
        ("CRC32C", &input.checksum_crc32c),
        ("CRC64NVME", &input.checksum_crc64nvme),
        ("SHA1", &input.checksum_sha1),
        ("SHA256", &input.checksum_sha256),
    ];
    let found: Vec<_> = candidates.iter().filter(|(_, v)| v.is_some()).collect();
    if found.len() > 1 {
        return Err(S3ServiceError::InvalidArgument {
            message: "Only one checksum value can be provided per request".to_owned(),
        });
    }
    Ok(found.into_iter().next().map(|(alg, val)| ChecksumData {
        algorithm: (*alg).to_owned(),
        value: val.as_ref().unwrap_or(&String::new()).clone(),
        checksum_type: "FULL_OBJECT".to_owned(),
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{config::S3Config, storage::UploadWriter};

    const TEST_BUCKET: &str = "conditional-put";
    const TEST_KEY: &str = "key";

    async fn test_provider() -> RustackS3 {
        let provider = RustackS3::new(S3Config::default());
        provider
            .handle_create_bucket(rustack_s3_model::input::CreateBucketInput {
                bucket: TEST_BUCKET.to_owned(),
                ..Default::default()
            })
            .await
            .unwrap();
        provider
    }

    fn test_put(body: &'static [u8]) -> PutObjectInput {
        PutObjectInput {
            bucket: TEST_BUCKET.to_owned(),
            key: TEST_KEY.to_owned(),
            body: Some(StreamingBlob::new(Bytes::from_static(body))),
            ..Default::default()
        }
    }

    fn test_get() -> GetObjectInput {
        GetObjectInput {
            bucket: TEST_BUCKET.to_owned(),
            key: TEST_KEY.to_owned(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_should_conditionally_replace_current_etag() {
        let provider = test_provider().await;
        let original = provider
            .handle_put_object(test_put(b"original"))
            .await
            .unwrap();
        let updated = provider
            .handle_put_object(PutObjectInput {
                if_match: original.e_tag.clone(),
                ..test_put(b"updated")
            })
            .await
            .unwrap();
        assert_ne!(original.e_tag, updated.e_tag);

        let rejected = provider
            .handle_put_object(PutObjectInput {
                if_match: original.e_tag,
                ..test_put(b"stale update")
            })
            .await
            .unwrap_err();
        assert_eq!(rejected.code, S3ErrorCode::PreconditionFailed);
        let current = provider.handle_get_object(test_get()).await.unwrap();
        assert_eq!(current.e_tag, updated.e_tag);
        assert_eq!(current.body.unwrap().data.as_ref(), b"updated");
    }

    #[tokio::test]
    async fn test_should_check_only_the_current_object_version() {
        let provider = test_provider().await;
        let bucket = provider.state.get_bucket(TEST_BUCKET).unwrap();
        bucket.enable_versioning();

        let missing = provider
            .handle_put_object(PutObjectInput {
                if_match: Some("*".to_owned()),
                ..test_put(b"unexpected")
            })
            .await
            .unwrap_err();
        assert_eq!(missing.code, S3ErrorCode::NoSuchKey);

        let original = provider
            .handle_put_object(PutObjectInput {
                if_none_match: Some("*".to_owned()),
                ..test_put(b"original")
            })
            .await
            .unwrap();
        let marker = provider
            .handle_delete_object(DeleteObjectInput {
                bucket: TEST_BUCKET.to_owned(),
                key: TEST_KEY.to_owned(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(marker.delete_marker, Some(true));

        let missing = provider
            .handle_put_object(PutObjectInput {
                if_match: original.e_tag.clone(),
                ..test_put(b"unexpected")
            })
            .await
            .unwrap_err();
        assert_eq!(missing.code, S3ErrorCode::NoSuchKey);
        assert_eq!(
            provider
                .handle_get_object(test_get())
                .await
                .unwrap_err()
                .code,
            S3ErrorCode::NoSuchKey
        );

        let recreated = provider
            .handle_put_object(PutObjectInput {
                if_none_match: Some("*".to_owned()),
                ..test_put(b"recreated")
            })
            .await
            .unwrap();
        let rejected = provider
            .handle_put_object(PutObjectInput {
                if_none_match: Some("*".to_owned()),
                ..test_put(b"unexpected")
            })
            .await
            .unwrap_err();
        assert_eq!(rejected.code, S3ErrorCode::PreconditionFailed);

        let current = provider.handle_get_object(test_get()).await.unwrap();
        assert_eq!(current.version_id, recreated.version_id);
        assert_eq!(current.body.unwrap().data.as_ref(), b"recreated");
        let previous = provider
            .handle_get_object(GetObjectInput {
                version_id: original.version_id,
                ..test_get()
            })
            .await
            .unwrap();
        assert_eq!(previous.e_tag, original.e_tag);
        assert_eq!(previous.body.unwrap().data.as_ref(), b"original");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_should_commit_only_one_concurrent_update_with_the_same_etag() {
        let provider = test_provider().await;
        let original = provider
            .handle_put_object(test_put(b"original"))
            .await
            .unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let start_write = |body: &'static [u8]| {
            let provider = provider.clone();
            let barrier = Arc::clone(&barrier);
            let etag = original.e_tag.clone();
            tokio::spawn(async move {
                let mut writer = UploadWriter::new().await.unwrap();
                writer.write(body).await.unwrap();
                let upload = Arc::new(writer.finish().await.unwrap());
                let input = PutObjectInput {
                    bucket: TEST_BUCKET.to_owned(),
                    key: TEST_KEY.to_owned(),
                    if_match: etag,
                    ..Default::default()
                };
                barrier.wait().await;
                provider.handle_put_object_staged(input, upload).await
            })
        };
        let (first, second) = tokio::join!(start_write(b"first"), start_write(b"second"));
        let (updated, body, rejected) = match (first.unwrap(), second.unwrap()) {
            (Ok(updated), Err(rejected)) => (updated, b"first".as_slice(), rejected),
            (Err(rejected), Ok(updated)) => (updated, b"second".as_slice(), rejected),
            results => panic!("expected one conditional write to succeed: {results:?}"),
        };
        assert_eq!(rejected.code, S3ErrorCode::PreconditionFailed);
        let current = provider.handle_get_object(test_get()).await.unwrap();
        assert_eq!(current.e_tag, updated.e_tag);
        assert_eq!(current.body.unwrap().data.as_ref(), body);
    }

    #[tokio::test]
    async fn test_should_preserve_existing_object_after_bad_staged_checksum() {
        let provider = RustackS3::new(S3Config::default());
        provider
            .handle_create_bucket(rustack_s3_model::input::CreateBucketInput {
                bucket: "stream-test".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap();
        let input = PutObjectInput {
            bucket: "stream-test".to_owned(),
            key: "key".to_owned(),
            body: Some(StreamingBlob::new(Bytes::from_static(b"original"))),
            ..Default::default()
        };
        provider.handle_put_object(input).await.unwrap();
        let mut writer = UploadWriter::new().await.unwrap();
        writer.write(b"modified").await.unwrap();
        let upload = Arc::new(writer.finish().await.unwrap());
        let input = PutObjectInput {
            bucket: "stream-test".to_owned(),
            key: "key".to_owned(),
            checksum_crc32: Some("AAAAAA==".to_owned()),
            ..Default::default()
        };
        assert!(
            provider
                .handle_put_object_staged(input, upload)
                .await
                .is_err()
        );
        let output = provider
            .handle_get_object(GetObjectInput {
                bucket: "stream-test".to_owned(),
                key: "key".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(output.body.unwrap().data.as_ref(), b"original");
    }

    #[test]
    fn test_should_parse_copy_source_simple() {
        let (bucket, key, vid) = parse_copy_source("my-bucket/my-key").unwrap();
        assert_eq!(bucket, "my-bucket");
        assert_eq!(key, "my-key");
        assert!(vid.is_none());
    }

    #[tokio::test]
    async fn test_should_support_range_and_preconditions_on_head_and_get_object() {
        let provider = RustackS3::new(S3Config::default());
        provider
            .handle_create_bucket(rustack_s3_model::input::CreateBucketInput {
                bucket: "range-test".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap();
        let put = provider
            .handle_put_object(PutObjectInput {
                bucket: "range-test".to_owned(),
                key: "obj.bin".to_owned(),
                body: Some(StreamingBlob::new(Bytes::from_static(b"0123456789abcdef"))),
                ..Default::default()
            })
            .await
            .unwrap();
        let etag = put.e_tag.clone().unwrap();

        // Range GET produces content_range and sliced body.
        let get_range = provider
            .handle_get_object(GetObjectInput {
                bucket: "range-test".to_owned(),
                key: "obj.bin".to_owned(),
                range: Some("bytes=4-9".to_owned()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(get_range.content_range.as_deref(), Some("bytes 4-9/16"));
        assert_eq!(get_range.content_length, Some(6));
        assert_eq!(get_range.body.unwrap().data.as_ref(), b"456789");

        // Range HEAD mirrors Range GET headers.
        let head_range = provider
            .handle_head_object(HeadObjectInput {
                bucket: "range-test".to_owned(),
                key: "obj.bin".to_owned(),
                range: Some("bytes=4-9".to_owned()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(head_range.content_range.as_deref(), Some("bytes 4-9/16"));
        assert_eq!(head_range.content_length, Some(6));

        // Invalid range on HEAD returns 416 InvalidRange.
        let head_invalid_range = provider
            .handle_head_object(HeadObjectInput {
                bucket: "range-test".to_owned(),
                key: "obj.bin".to_owned(),
                range: Some("bytes=100-200".to_owned()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(head_invalid_range.code, S3ErrorCode::InvalidRange);

        // Conditional headers on HEAD and GET: If-Match / If-None-Match / date preconditions.
        let past = chrono::Utc::now() - chrono::Duration::hours(1);
        let future = chrono::Utc::now() + chrono::Duration::hours(1);

        let err_unmod = provider
            .handle_head_object(HeadObjectInput {
                bucket: "range-test".to_owned(),
                key: "obj.bin".to_owned(),
                if_unmodified_since: Some(past),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err_unmod.code, S3ErrorCode::PreconditionFailed);

        // If-Match present and matching overrides failing If-Unmodified-Since per RFC 9110.
        let ok_override = provider
            .handle_get_object(GetObjectInput {
                bucket: "range-test".to_owned(),
                key: "obj.bin".to_owned(),
                if_match: Some(etag.clone()),
                if_unmodified_since: Some(past),
                ..Default::default()
            })
            .await;
        assert!(ok_override.is_ok());

        // If-Modified-Since in the future triggers 304 NotModified.
        let err_not_mod = provider
            .handle_head_object(HeadObjectInput {
                bucket: "range-test".to_owned(),
                key: "obj.bin".to_owned(),
                if_modified_since: Some(future),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err_not_mod.code, S3ErrorCode::NotModified);

        // If-None-Match non-matching overrides If-Modified-Since per RFC 9110.
        let ok_none_match = provider
            .handle_head_object(HeadObjectInput {
                bucket: "range-test".to_owned(),
                key: "obj.bin".to_owned(),
                if_none_match: Some("\"different\"".to_owned()),
                if_modified_since: Some(future),
                ..Default::default()
            })
            .await;
        assert!(ok_none_match.is_ok());
    }

    #[test]
    fn test_should_parse_copy_source_with_leading_slash() {
        let (bucket, key, vid) = parse_copy_source("/my-bucket/my-key").unwrap();
        assert_eq!(bucket, "my-bucket");
        assert_eq!(key, "my-key");
        assert!(vid.is_none());
    }

    #[test]
    fn test_should_parse_copy_source_with_version_id() {
        let (bucket, key, vid) = parse_copy_source("/my-bucket/my-key?versionId=abc123").unwrap();
        assert_eq!(bucket, "my-bucket");
        assert_eq!(key, "my-key");
        assert_eq!(vid.as_deref(), Some("abc123"));
    }

    #[test]
    fn test_should_parse_copy_source_with_nested_key() {
        let (bucket, key, vid) = parse_copy_source("bucket/path/to/key").unwrap();
        assert_eq!(bucket, "bucket");
        assert_eq!(key, "path/to/key");
        assert!(vid.is_none());
    }

    #[test]
    fn test_should_parse_copy_source_with_encoded_key() {
        let (bucket, key, vid) = parse_copy_source("bucket/path%20to/key%2B1").unwrap();
        assert_eq!(bucket, "bucket");
        assert_eq!(key, "path to/key+1");
        assert!(vid.is_none());
    }

    #[test]
    fn test_should_reject_copy_source_no_key() {
        assert!(parse_copy_source("bucket-only").is_err());
    }

    #[test]
    fn test_should_reject_copy_source_empty_bucket() {
        assert!(parse_copy_source("/").is_err());
    }

    #[test]
    fn test_should_reject_copy_source_empty_key() {
        assert!(parse_copy_source("bucket/").is_err());
    }

    #[test]
    fn test_should_parse_tagging_header_basic() {
        let tags = parse_tagging_header("key1=value1&key2=value2");
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0], ("key1".to_owned(), "value1".to_owned()));
        assert_eq!(tags[1], ("key2".to_owned(), "value2".to_owned()));
    }

    #[test]
    fn test_should_parse_tagging_header_encoded() {
        let tags = parse_tagging_header("key%201=value%201");
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0], ("key 1".to_owned(), "value 1".to_owned()));
    }

    #[test]
    fn test_should_parse_tagging_header_empty() {
        let tags = parse_tagging_header("");
        assert_eq!(tags.len(), 0);
    }

    #[test]
    fn test_should_parse_tagging_header_no_value() {
        let tags = parse_tagging_header("key1");
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0], ("key1".to_owned(), String::new()));
    }

    #[tokio::test]
    async fn test_should_enforce_copy_object_source_and_destination_preconditions() {
        use rustack_s3_model::input::CreateBucketInput;

        let s3 = RustackS3::new(crate::S3Config::default());
        s3.handle_create_bucket(CreateBucketInput {
            bucket: "copy-cond".to_owned(),
            ..Default::default()
        })
        .await
        .unwrap();

        let put_src = s3
            .handle_put_object(PutObjectInput {
                bucket: "copy-cond".to_owned(),
                key: "src.txt".to_owned(),
                body: Some(StreamingBlob::new(Bytes::from_static(b"source"))),
                ..Default::default()
            })
            .await
            .unwrap();
        let src_etag = put_src.e_tag.unwrap();

        // CopySourceIfMatch mismatch -> 412 PreconditionFailed.
        let err = s3
            .handle_copy_object(CopyObjectInput {
                bucket: "copy-cond".to_owned(),
                key: "dst.txt".to_owned(),
                copy_source: "/copy-cond/src.txt".to_owned(),
                copy_source_if_match: Some("\"wrong-etag\"".to_owned()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, S3ErrorCode::PreconditionFailed);

        // CopySourceIfNoneMatch matching source ETag -> 412 PreconditionFailed (not 304).
        let err = s3
            .handle_copy_object(CopyObjectInput {
                bucket: "copy-cond".to_owned(),
                key: "dst.txt".to_owned(),
                copy_source: "/copy-cond/src.txt".to_owned(),
                copy_source_if_none_match: Some(src_etag.clone()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, S3ErrorCode::PreconditionFailed);

        // CopySourceIfModifiedSince in the future -> 412 PreconditionFailed.
        let err = s3
            .handle_copy_object(CopyObjectInput {
                bucket: "copy-cond".to_owned(),
                key: "dst.txt".to_owned(),
                copy_source: "/copy-cond/src.txt".to_owned(),
                copy_source_if_modified_since: Some(
                    chrono::Utc::now() + chrono::Duration::hours(1),
                ),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, S3ErrorCode::PreconditionFailed);

        // CopySourceIfUnmodifiedSince in the past -> 412 PreconditionFailed.
        let err = s3
            .handle_copy_object(CopyObjectInput {
                bucket: "copy-cond".to_owned(),
                key: "dst.txt".to_owned(),
                copy_source: "/copy-cond/src.txt".to_owned(),
                copy_source_if_unmodified_since: Some(
                    chrono::Utc::now() - chrono::Duration::hours(1),
                ),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, S3ErrorCode::PreconditionFailed);

        // Matching CopySourceIfMatch + destination If-None-Match: * succeeds once.
        s3.handle_copy_object(CopyObjectInput {
            bucket: "copy-cond".to_owned(),
            key: "dst.txt".to_owned(),
            copy_source: "/copy-cond/src.txt".to_owned(),
            copy_source_if_match: Some(src_etag.clone()),
            if_none_match: Some("*".to_owned()),
            ..Default::default()
        })
        .await
        .unwrap();

        // Second copy with destination If-None-Match: * fails with 412 PreconditionFailed.
        let err = s3
            .handle_copy_object(CopyObjectInput {
                bucket: "copy-cond".to_owned(),
                key: "dst.txt".to_owned(),
                copy_source: "/copy-cond/src.txt".to_owned(),
                copy_source_if_match: Some(src_etag),
                if_none_match: Some("*".to_owned()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, S3ErrorCode::PreconditionFailed);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn test_should_expire_and_archive_objects_when_sim_clock_advances() {
        use rustack_s3_model::types::{
            BucketLifecycleConfiguration, ExpirationStatus, LifecycleExpiration, LifecycleRule,
            LifecycleRuleFilter, Transition, TransitionStorageClass,
        };

        let clock = rustack_core::clock::global();
        clock.reset();
        let s3 = test_provider().await;
        s3.state
            .create_bucket(
                "lc-bucket".to_owned(),
                "us-east-1".to_owned(),
                InternalOwner::default(),
            )
            .unwrap();

        {
            let bucket = s3.state.get_bucket("lc-bucket").unwrap();
            *bucket.lifecycle.write() = Some(BucketLifecycleConfiguration {
                rules: vec![
                    LifecycleRule {
                        id: Some("archive-cold".to_owned()),
                        status: ExpirationStatus::Enabled,
                        filter: Some(LifecycleRuleFilter {
                            prefix: Some("archive/".to_owned()),
                            ..Default::default()
                        }),
                        transitions: vec![Transition {
                            days: Some(30),
                            date: None,
                            storage_class: Some(TransitionStorageClass::Glacier),
                        }],
                        ..Default::default()
                    },
                    LifecycleRule {
                        id: Some("expire-tmp".to_owned()),
                        status: ExpirationStatus::Enabled,
                        filter: Some(LifecycleRuleFilter {
                            prefix: Some("tmp/".to_owned()),
                            ..Default::default()
                        }),
                        expiration: Some(LifecycleExpiration {
                            days: Some(7),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                ],
            });
        }

        for k in ["tmp/a.txt", "archive/b.txt"] {
            s3.handle_put_object(PutObjectInput {
                bucket: "lc-bucket".to_owned(),
                key: k.to_owned(),
                body: Some(StreamingBlob::new(Bytes::from_static(b"hello"))),
                ..Default::default()
            })
            .await
            .unwrap();
        }

        // Advance SimClock by 10 days: tmp/a.txt expires, archive/b.txt still readable.
        clock.advance_millis(10 * 86_400 * 1_000);
        let expired = s3
            .handle_get_object(GetObjectInput {
                bucket: "lc-bucket".to_owned(),
                key: "tmp/a.txt".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(expired.code, S3ErrorCode::NoSuchKey);
        assert!(
            s3.handle_get_object(GetObjectInput {
                bucket: "lc-bucket".to_owned(),
                key: "archive/b.txt".to_owned(),
                ..Default::default()
            })
            .await
            .is_ok()
        );

        // Advance another 25 days (total 35 days): archive/b.txt moves to GLACIER.
        clock.advance_millis(25 * 86_400 * 1_000);
        let head = s3
            .handle_head_object(HeadObjectInput {
                bucket: "lc-bucket".to_owned(),
                key: "archive/b.txt".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            head.storage_class.as_ref().map(StorageClass::as_str),
            Some("GLACIER")
        );
        let archived = s3
            .handle_get_object(GetObjectInput {
                bucket: "lc-bucket".to_owned(),
                key: "archive/b.txt".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(archived.code, S3ErrorCode::InvalidObjectState);

        // RestoreObject for 2 days -> immediately readable with x-amz-restore header.
        let newly_restored = s3
            .handle_restore_object("lc-bucket", "archive/b.txt", None, 2)
            .unwrap();
        assert!(newly_restored);
        let restored_get = s3
            .handle_get_object(GetObjectInput {
                bucket: "lc-bucket".to_owned(),
                key: "archive/b.txt".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            restored_get
                .restore
                .as_deref()
                .is_some_and(|h| h.contains("ongoing-request=\"false\""))
        );

        // Advance past the 2-day restore expiry -> InvalidObjectState again!
        clock.advance_millis(3 * 86_400 * 1_000);
        let expired_restore = s3
            .handle_get_object(GetObjectInput {
                bucket: "lc-bucket".to_owned(),
                key: "archive/b.txt".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(expired_restore.code, S3ErrorCode::InvalidObjectState);

        clock.reset();
    }

    #[derive(Debug, Clone)]
    enum S3ModelOp {
        Put(u8, Vec<u8>),
        PutIfNoneMatchStar(u8, Vec<u8>),
        Get(u8),
        Delete(u8),
        DeleteIfMatchValid(u8),
        DeleteIfMatchStale(u8),
    }

    fn s3_op_strategy() -> impl proptest::strategy::Strategy<Value = S3ModelOp> {
        use proptest::prelude::*;
        prop_oneof![
            (0u8..4, proptest::collection::vec(any::<u8>(), 0..32))
                .prop_map(|(k, b)| S3ModelOp::Put(k, b)),
            (0u8..4, proptest::collection::vec(any::<u8>(), 0..32))
                .prop_map(|(k, b)| S3ModelOp::PutIfNoneMatchStar(k, b)),
            (0u8..4).prop_map(S3ModelOp::Get),
            (0u8..4).prop_map(S3ModelOp::Delete),
            (0u8..4).prop_map(S3ModelOp::DeleteIfMatchValid),
            (0u8..4).prop_map(S3ModelOp::DeleteIfMatchStale),
        ]
    }

    fn s3_ver_op_strategy() -> impl proptest::strategy::Strategy<Value = (u8, Vec<u8>)> {
        use proptest::prelude::*;
        prop_oneof![
            proptest::collection::vec(any::<u8>(), 0..24).prop_map(|b| (0u8, b)),
            Just((1u8, Vec::new())),
            Just((2u8, Vec::new())),
            Just((3u8, Vec::new())),
        ]
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

        #[test]
        fn test_should_match_reference_model_under_random_object_sequences(
            ops in proptest::collection::vec(s3_op_strategy(), 1..25)
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let s3 = RustackS3::new(crate::S3Config::default());
                s3.handle_create_bucket(rustack_s3_model::input::CreateBucketInput {
                    bucket: "prop-bucket".to_owned(),
                    ..Default::default()
                })
                .await
                .unwrap();

                let mut model: std::collections::BTreeMap<String, (Vec<u8>, String)> =
                    std::collections::BTreeMap::new();

                for op in ops {
                    match op {
                        S3ModelOp::Put(k, body) => {
                            let key = format!("k{k}");
                            let out = s3
                                .handle_put_object(PutObjectInput {
                                    bucket: "prop-bucket".to_owned(),
                                    key: key.clone(),
                                    body: Some(StreamingBlob::new(Bytes::from(body.clone()))),
                                    ..Default::default()
                                })
                                .await
                                .unwrap();
                            let etag = out.e_tag.expect("etag present");
                            model.insert(key, (body, etag));
                        }
                        S3ModelOp::PutIfNoneMatchStar(k, body) => {
                            let key = format!("k{k}");
                            let res = s3
                                .handle_put_object(PutObjectInput {
                                    bucket: "prop-bucket".to_owned(),
                                    key: key.clone(),
                                    body: Some(StreamingBlob::new(Bytes::from(body.clone()))),
                                    if_none_match: Some("*".to_owned()),
                                    ..Default::default()
                                })
                                .await;
                            if let std::collections::btree_map::Entry::Vacant(e) = model.entry(key)
                            {
                                let etag = res.unwrap().e_tag.expect("etag present");
                                e.insert((body, etag));
                            } else {
                                let err = res.unwrap_err();
                                assert_eq!(err.code, S3ErrorCode::PreconditionFailed);
                            }
                        }
                        S3ModelOp::Get(k) => {
                            let key = format!("k{k}");
                            let res = s3
                                .handle_get_object(GetObjectInput {
                                    bucket: "prop-bucket".to_owned(),
                                    key: key.clone(),
                                    ..Default::default()
                                })
                                .await;
                            match model.get(&key) {
                                Some((expected_body, expected_etag)) => {
                                    let out = res.unwrap();
                                    assert_eq!(out.e_tag.as_deref(), Some(expected_etag.as_str()));
                                    let got = out.body.map(|b| b.data.to_vec()).unwrap_or_default();
                                    assert_eq!(&got, expected_body);
                                }
                                None => {
                                    assert_eq!(res.unwrap_err().code, S3ErrorCode::NoSuchKey);
                                }
                            }
                        }
                        S3ModelOp::Delete(k) => {
                            let key = format!("k{k}");
                            s3.handle_delete_object(DeleteObjectInput {
                                bucket: "prop-bucket".to_owned(),
                                key: key.clone(),
                                ..Default::default()
                            })
                            .await
                            .unwrap();
                            model.remove(&key);
                        }
                        S3ModelOp::DeleteIfMatchValid(k) => {
                            let key = format!("k{k}");
                            let expected_etag = model
                                .get(&key)
                                .map_or_else(|| "\"missing\"".to_owned(), |(_, e)| e.clone());
                            let res = s3
                                .handle_delete_object(DeleteObjectInput {
                                    bucket: "prop-bucket".to_owned(),
                                    key: key.clone(),
                                    if_match: Some(expected_etag),
                                    ..Default::default()
                                })
                                .await;
                            if model.contains_key(&key) {
                                res.unwrap();
                                model.remove(&key);
                            } else {
                                assert_eq!(
                                    res.unwrap_err().code,
                                    S3ErrorCode::PreconditionFailed
                                );
                            }
                        }
                        S3ModelOp::DeleteIfMatchStale(k) => {
                            let key = format!("k{k}");
                            let res = s3
                                .handle_delete_object(DeleteObjectInput {
                                    bucket: "prop-bucket".to_owned(),
                                    key,
                                    if_match: Some("\"00000000000000000000000000000000\"".to_owned()),
                                    ..Default::default()
                                })
                                .await;
                            assert_eq!(res.unwrap_err().code, S3ErrorCode::PreconditionFailed);
                        }
                    }
                }

                // Final full-state equivalence check across all keys.
                for k in 0u8..4 {
                    let key = format!("k{k}");
                    let res = s3
                        .handle_get_object(GetObjectInput {
                            bucket: "prop-bucket".to_owned(),
                            key: key.clone(),
                            ..Default::default()
                        })
                        .await;
                    match model.get(&key) {
                        Some((expected_body, expected_etag)) => {
                            let out = res.unwrap();
                            assert_eq!(out.e_tag.as_deref(), Some(expected_etag.as_str()));
                            let got = out.body.map(|b| b.data.to_vec()).unwrap_or_default();
                            assert_eq!(&got, expected_body);
                        }
                        None => assert_eq!(res.unwrap_err().code, S3ErrorCode::NoSuchKey),
                    }
                }
            });
        }

        #[test]
        fn test_should_match_versioning_and_delete_marker_stack_model(
            ops in proptest::collection::vec(s3_ver_op_strategy(), 1..24)
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let s3 = RustackS3::new(crate::S3Config::default());
                s3.handle_create_bucket(rustack_s3_model::input::CreateBucketInput {
                    bucket: "ver-prop".to_owned(),
                    ..Default::default()
                })
                .await
                .unwrap();
                s3.state.get_bucket("ver-prop").unwrap().enable_versioning();

                // Stack of `(version_id, Option<bytes>)`, where `None` is a DeleteMarker.
                let mut stack: Vec<(String, Option<Vec<u8>>)> = Vec::new();

                for (kind, payload) in ops {
                    match kind {
                        0 => {
                            let out = s3
                                .handle_put_object(PutObjectInput {
                                    bucket: "ver-prop".to_owned(),
                                    key: "doc".to_owned(),
                                    body: Some(StreamingBlob::new(Bytes::from(payload.clone()))),
                                    ..Default::default()
                                })
                                .await
                                .unwrap();
                            let vid = out.version_id.expect("version id on versioned bucket");
                            stack.push((vid, Some(payload)));
                        }
                        1 => {
                            let out = s3
                                .handle_delete_object(DeleteObjectInput {
                                    bucket: "ver-prop".to_owned(),
                                    key: "doc".to_owned(),
                                    ..Default::default()
                                })
                                .await
                                .unwrap();
                            assert_eq!(out.delete_marker, Some(true));
                            let vid = out.version_id.expect("delete marker version id");
                            stack.push((vid, None));
                        }
                        2 => {
                            let res = s3
                                .handle_get_object(GetObjectInput {
                                    bucket: "ver-prop".to_owned(),
                                    key: "doc".to_owned(),
                                    ..Default::default()
                                })
                                .await;
                            match stack.last() {
                                Some((expected_vid, Some(expected_body))) => {
                                    let out = res.unwrap();
                                    assert_eq!(out.version_id.as_deref(), Some(expected_vid.as_str()));
                                    let got = out.body.map(|b| b.data.to_vec()).unwrap_or_default();
                                    assert_eq!(&got, expected_body);
                                }
                                Some((_, None)) | None => {
                                    assert_eq!(res.unwrap_err().code, S3ErrorCode::NoSuchKey);
                                }
                            }
                        }
                        _ => {
                            if let Some((top_vid, _)) = stack.pop() {
                                s3.handle_delete_object(DeleteObjectInput {
                                    bucket: "ver-prop".to_owned(),
                                    key: "doc".to_owned(),
                                    version_id: Some(top_vid),
                                    ..Default::default()
                                })
                                .await
                                .unwrap();
                            }
                        }
                    }
                }

                // Verify every historical non-marker version remains readable by explicit VersionId.
                for (vid, body_opt) in &stack {
                    let res = s3
                        .handle_get_object(GetObjectInput {
                            bucket: "ver-prop".to_owned(),
                            key: "doc".to_owned(),
                            version_id: Some(vid.clone()),
                            ..Default::default()
                        })
                        .await;
                    match body_opt {
                        Some(expected) => {
                            let out = res.unwrap();
                            let got = out.body.map(|b| b.data.to_vec()).unwrap_or_default();
                            assert_eq!(&got, expected);
                        }
                        None => {
                            assert_eq!(res.unwrap_err().code, S3ErrorCode::MethodNotAllowed);
                        }
                    }
                }
            });
        }
    }
}
