//! S3 operation handler implementation for [`RustackS3`].
//!
//! This module bridges the HTTP layer (`rustack-s3-http`) with the business logic
//! (`rustack-s3-core`) by implementing the [`S3Handler`] trait. Each S3 operation is
//! dispatched to the corresponding `handle_*` method on [`RustackS3`], with request
//! deserialization via [`FromS3Request`] and response serialization via [`IntoS3Response`].

use std::{collections::HashMap, future::Future, pin::Pin};

use bytes::Bytes;
use rustack_s3_core::RustackS3;
use rustack_s3_http::{
    body::S3ResponseBody, dispatch::S3Handler, multipart, request::FromS3Request,
    response::IntoS3Response, router::RoutingContext,
};
use rustack_s3_model::{
    S3Operation,
    error::{S3Error, S3ErrorCode},
    input::PutObjectInput,
    request::StreamingBlob,
};

/// Wrapper that implements [`S3Handler`] by delegating to [`RustackS3`] handler methods.
#[derive(Debug, Clone)]
pub struct RustackHandler(pub RustackS3);

impl S3Handler for RustackHandler {
    fn cors_index(&self) -> Option<&rustack_s3_core::cors::CorsIndex> {
        Some(self.0.cors_index())
    }

    fn handle_staged_upload(
        &self,
        mut parts: http::request::Parts,
        upload: std::sync::Arc<rustack_s3_core::storage::StagedUpload>,
        ctx: RoutingContext,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<S3ResponseBody>, S3Error>> + Send>> {
        parts.extensions.insert(upload);
        self.handle_operation(ctx.operation, parts, Bytes::new(), ctx)
    }

    // This function dispatches all S3 operations via a match expression. Each arm
    // is a single-line delegation, so the overall line count is proportional to
    // the number of S3 operations rather than logic complexity.
    #[allow(clippy::too_many_lines)]
    fn handle_operation(
        &self,
        op: S3Operation,
        parts: http::request::Parts,
        body: Bytes,
        ctx: RoutingContext,
    ) -> Pin<Box<dyn Future<Output = Result<http::Response<S3ResponseBody>, S3Error>> + Send>> {
        let provider = self.0.clone();
        Box::pin(async move {
            let bucket = ctx.bucket.as_deref();
            let key = ctx.key.as_deref();
            let query_params = &ctx.query_params;

            match op {
                // ---------------------------------------------------------------
                // Bucket CRUD
                // ---------------------------------------------------------------
                S3Operation::CreateBucket => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_create_bucket(input)
                    })
                    .await
                }
                S3Operation::DeleteBucket => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_bucket(input)
                    })
                    .await
                }
                S3Operation::HeadBucket => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_head_bucket(input)
                    })
                    .await
                }
                S3Operation::ListBuckets => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_list_buckets(input)
                    })
                    .await
                }
                S3Operation::GetBucketLocation => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_location(input)
                    })
                    .await
                }

                // ---------------------------------------------------------------
                // Bucket Configuration
                // ---------------------------------------------------------------
                S3Operation::GetBucketVersioning => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_versioning(input)
                    })
                    .await
                }
                S3Operation::PutBucketVersioning => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_versioning(input)
                    })
                    .await
                }
                S3Operation::GetBucketEncryption => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_encryption(input)
                    })
                    .await
                }
                S3Operation::PutBucketEncryption => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_encryption(input)
                    })
                    .await
                }
                S3Operation::DeleteBucketEncryption => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_bucket_encryption(input)
                    })
                    .await
                }
                S3Operation::GetBucketCors => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_cors(input)
                    })
                    .await
                }
                S3Operation::PutBucketCors => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_cors(input)
                    })
                    .await
                }
                S3Operation::DeleteBucketCors => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_bucket_cors(input)
                    })
                    .await
                }
                S3Operation::GetBucketLifecycleConfiguration => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_lifecycle_configuration(input)
                    })
                    .await
                }
                S3Operation::PutBucketLifecycleConfiguration => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_lifecycle_configuration(input)
                    })
                    .await
                }
                S3Operation::DeleteBucketLifecycle => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_bucket_lifecycle(input)
                    })
                    .await
                }
                S3Operation::GetBucketPolicy => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_policy(input)
                    })
                    .await
                }
                S3Operation::PutBucketPolicy => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_policy(input)
                    })
                    .await
                }
                S3Operation::DeleteBucketPolicy => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_bucket_policy(input)
                    })
                    .await
                }
                S3Operation::GetBucketTagging => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_tagging(input)
                    })
                    .await
                }
                S3Operation::PutBucketTagging => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_tagging(input)
                    })
                    .await
                }
                S3Operation::DeleteBucketTagging => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_bucket_tagging(input)
                    })
                    .await
                }
                S3Operation::GetBucketNotificationConfiguration => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_notification_configuration(input)
                    })
                    .await
                }
                S3Operation::PutBucketNotificationConfiguration => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_notification_configuration(input)
                    })
                    .await
                }
                S3Operation::GetBucketLogging => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_logging(input)
                    })
                    .await
                }
                S3Operation::PutBucketLogging => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_logging(input)
                    })
                    .await
                }
                S3Operation::GetPublicAccessBlock => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_public_access_block(input)
                    })
                    .await
                }
                S3Operation::PutPublicAccessBlock => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_public_access_block(input)
                    })
                    .await
                }
                S3Operation::DeletePublicAccessBlock => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_public_access_block(input)
                    })
                    .await
                }
                S3Operation::GetBucketOwnershipControls => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_ownership_controls(input)
                    })
                    .await
                }
                S3Operation::PutBucketOwnershipControls => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_ownership_controls(input)
                    })
                    .await
                }
                S3Operation::DeleteBucketOwnershipControls => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_bucket_ownership_controls(input)
                    })
                    .await
                }
                S3Operation::GetObjectLockConfiguration => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_object_lock_configuration(input)
                    })
                    .await
                }
                S3Operation::PutObjectLockConfiguration => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_object_lock_configuration(input)
                    })
                    .await
                }
                S3Operation::GetBucketAccelerateConfiguration => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_accelerate_configuration(input)
                    })
                    .await
                }
                S3Operation::PutBucketAccelerateConfiguration => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_accelerate_configuration(input)
                    })
                    .await
                }
                S3Operation::GetBucketRequestPayment => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_request_payment(input)
                    })
                    .await
                }
                S3Operation::PutBucketRequestPayment => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_request_payment(input)
                    })
                    .await
                }
                S3Operation::GetBucketWebsite => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_website(input)
                    })
                    .await
                }
                S3Operation::PutBucketWebsite => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_website(input)
                    })
                    .await
                }
                S3Operation::DeleteBucketWebsite => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_bucket_website(input)
                    })
                    .await
                }
                S3Operation::GetBucketAcl => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_acl(input)
                    })
                    .await
                }
                S3Operation::PutBucketAcl => {
                    dispatch_void(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_bucket_acl(input)
                    })
                    .await
                }
                S3Operation::GetBucketPolicyStatus => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_bucket_policy_status(input)
                    })
                    .await
                }

                // ---------------------------------------------------------------
                // Object CRUD
                // ---------------------------------------------------------------
                S3Operation::PutObject => {
                    let upload = parts
                        .extensions
                        .get::<std::sync::Arc<rustack_s3_core::storage::StagedUpload>>()
                        .cloned();
                    dispatch_output(
                        &parts,
                        bucket,
                        key,
                        query_params,
                        body,
                        |input| async move {
                            match upload {
                                Some(upload) => {
                                    provider.handle_put_object_staged(input, upload).await
                                }
                                None => provider.handle_put_object(input).await,
                            }
                        },
                    )
                    .await
                }
                S3Operation::GetObject => {
                    let input = rustack_s3_model::input::GetObjectInput::from_s3_request(
                        &parts,
                        bucket,
                        key,
                        query_params,
                        body,
                    )?;
                    let (output, staged) = provider.handle_get_object_streaming(input).await?;
                    let mut response = output.into_s3_response()?;
                    if let Some(staged) = staged {
                        *response.body_mut() = S3ResponseBody::from_staged(staged)
                            .await
                            .map_err(|error| S3Error::internal_error(error.to_string()))?;
                    }
                    Ok(response)
                }
                S3Operation::HeadObject => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_head_object(input)
                    })
                    .await
                }
                S3Operation::DeleteObject => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_object(input)
                    })
                    .await
                }
                S3Operation::DeleteObjects => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_objects(input)
                    })
                    .await
                }
                S3Operation::CopyObject => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_copy_object(input)
                    })
                    .await
                }
                S3Operation::PostObject => {
                    dispatch_post_object(&parts, bucket, body, &provider).await
                }
                S3Operation::RestoreObject => {
                    dispatch_restore_object(bucket, key, query_params, &body, &provider)
                }

                // ---------------------------------------------------------------
                // Object Configuration
                // ---------------------------------------------------------------
                S3Operation::GetObjectTagging => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_object_tagging(input)
                    })
                    .await
                }
                S3Operation::PutObjectTagging => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_object_tagging(input)
                    })
                    .await
                }
                S3Operation::DeleteObjectTagging => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_delete_object_tagging(input)
                    })
                    .await
                }
                S3Operation::GetObjectAcl => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_object_acl(input)
                    })
                    .await
                }
                S3Operation::PutObjectAcl => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_object_acl(input)
                    })
                    .await
                }
                S3Operation::GetObjectRetention => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_object_retention(input)
                    })
                    .await
                }
                S3Operation::PutObjectRetention => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_object_retention(input)
                    })
                    .await
                }
                S3Operation::GetObjectLegalHold => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_object_legal_hold(input)
                    })
                    .await
                }
                S3Operation::PutObjectLegalHold => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_put_object_legal_hold(input)
                    })
                    .await
                }
                S3Operation::GetObjectAttributes => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_get_object_attributes(input)
                    })
                    .await
                }

                // ---------------------------------------------------------------
                // List Operations
                // ---------------------------------------------------------------
                S3Operation::ListObjects => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_list_objects(input)
                    })
                    .await
                }
                S3Operation::ListObjectsV2 => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_list_objects_v2(input)
                    })
                    .await
                }
                S3Operation::ListObjectVersions => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_list_object_versions(input)
                    })
                    .await
                }

                // ---------------------------------------------------------------
                // Multipart Operations
                // ---------------------------------------------------------------
                S3Operation::CreateMultipartUpload => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_create_multipart_upload(input)
                    })
                    .await
                }
                S3Operation::UploadPart => {
                    let upload = parts
                        .extensions
                        .get::<std::sync::Arc<rustack_s3_core::storage::StagedUpload>>()
                        .cloned();
                    dispatch_output(
                        &parts,
                        bucket,
                        key,
                        query_params,
                        body,
                        |input| async move {
                            match upload {
                                Some(upload) => {
                                    provider.handle_upload_part_staged(input, upload).await
                                }
                                None => provider.handle_upload_part(input).await,
                            }
                        },
                    )
                    .await
                }
                S3Operation::UploadPartCopy => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_upload_part_copy(input)
                    })
                    .await
                }
                S3Operation::CompleteMultipartUpload => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_complete_multipart_upload(input)
                    })
                    .await
                }
                S3Operation::AbortMultipartUpload => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_abort_multipart_upload(input)
                    })
                    .await
                }
                S3Operation::ListParts => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_list_parts(input)
                    })
                    .await
                }
                S3Operation::ListMultipartUploads => {
                    dispatch_output(&parts, bucket, key, query_params, body, |input| {
                        provider.handle_list_multipart_uploads(input)
                    })
                    .await
                }
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Generic dispatch helpers
// ---------------------------------------------------------------------------

/// Dispatch an operation that returns a typed Output implementing [`IntoS3Response`].
///
/// 1. Deserializes the HTTP request into the Input type via [`FromS3Request`].
/// 2. Calls the handler function with the deserialized input.
/// 3. Serializes the output into an HTTP response via [`IntoS3Response`].
async fn dispatch_output<I, O, F, Fut>(
    parts: &http::request::Parts,
    bucket: Option<&str>,
    key: Option<&str>,
    query_params: &[(String, String)],
    body: Bytes,
    handler_fn: F,
) -> Result<http::Response<S3ResponseBody>, S3Error>
where
    I: FromS3Request,
    O: IntoS3Response,
    F: FnOnce(I) -> Fut,
    Fut: Future<Output = Result<O, S3Error>>,
{
    let input = I::from_s3_request(parts, bucket, key, query_params, body)?;
    let output = handler_fn(input).await?;
    output.into_s3_response()
}

/// Dispatch an operation that returns `Result<(), S3Error>` (void result).
///
/// Returns a 204 No Content response on success.
async fn dispatch_void<I, F, Fut>(
    parts: &http::request::Parts,
    bucket: Option<&str>,
    key: Option<&str>,
    query_params: &[(String, String)],
    body: Bytes,
    handler_fn: F,
) -> Result<http::Response<S3ResponseBody>, S3Error>
where
    I: FromS3Request,
    F: FnOnce(I) -> Fut,
    Fut: Future<Output = Result<(), S3Error>>,
{
    let input = I::from_s3_request(parts, bucket, key, query_params, body)?;
    handler_fn(input).await?;
    http::Response::builder()
        .status(http::StatusCode::NO_CONTENT)
        .body(S3ResponseBody::empty())
        .map_err(|e| S3Error::internal_error(e.to_string()))
}

/// Dispatch an S3 POST Object (browser-based / presigned POST upload).
///
/// This is a special case that doesn't use `FromS3Request` because the key and body
/// come from multipart form data rather than URL path and raw body.
async fn dispatch_post_object(
    parts: &http::request::Parts,
    bucket: Option<&str>,
    body: Bytes,
    provider: &RustackS3,
) -> Result<http::Response<S3ResponseBody>, S3Error> {
    let bucket_name = bucket
        .ok_or_else(|| S3Error::with_message(S3ErrorCode::InvalidRequest, "Missing bucket name"))?;

    // Extract Content-Type header to get the boundary.
    let content_type = parts
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            S3Error::with_message(
                S3ErrorCode::InvalidRequest,
                "POST Object requires Content-Type header",
            )
        })?;

    let boundary = multipart::extract_boundary(content_type)?;
    let form = multipart::parse_multipart(&body, &boundary)?;

    // The "key" field is required.
    let key = form.fields.get("key").ok_or_else(|| {
        S3Error::with_message(
            S3ErrorCode::InvalidRequest,
            "Missing required 'key' field in POST form data",
        )
    })?;

    // Optional Presigned POST policy validation (base64 JSON policy with
    // expiration and bucket/key/content-length-range conditions).
    if let Some(policy_b64) = form
        .fields
        .get("policy")
        .or_else(|| form.fields.get("Policy"))
    {
        validate_post_policy(policy_b64, bucket_name, key, form.file_data.len())?;
    }

    // Determine success_action_status (default 204).
    let success_status = form
        .fields
        .get("success_action_status")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(204);

    // Extract user metadata from form fields (x-amz-meta-* fields).
    let metadata: HashMap<String, String> = form
        .fields
        .iter()
        .filter(|(k, _)| k.starts_with("x-amz-meta-"))
        .map(|(k, v)| {
            (
                k.strip_prefix("x-amz-meta-").unwrap_or(k).to_owned(),
                v.clone(),
            )
        })
        .collect();

    // Build a PutObjectInput and delegate to the existing handler.
    let input = PutObjectInput {
        bucket: bucket_name.to_owned(),
        key: key.clone(),
        body: Some(StreamingBlob::new(form.file_data)),
        content_type: form.file_content_type,
        metadata,
        ..PutObjectInput::default()
    };

    let output = provider.handle_put_object(input).await?;

    // Build response based on success_action_status.
    match success_status {
        200 | 201 => {
            // Return XML response with bucket, key, etag, location.
            let etag = output.e_tag.unwrap_or_default();
            let location = format!("/{bucket_name}/{key}");
            let xml = format!(
                "<?xml version=\"1.0\" \
                 encoding=\"UTF-8\"?>\n<PostResponse>\n<Location>{location}</Location>\\
                 \
                 n<Bucket>{bucket_name}</Bucket>\n<Key>{key}</Key>\n<ETag>{etag}</ETag>\n</\
                 PostResponse>"
            );
            http::Response::builder()
                .status(success_status)
                .header("Content-Type", "application/xml")
                .header("ETag", &etag)
                .body(S3ResponseBody::from_string(xml))
                .map_err(|e| S3Error::internal_error(e.to_string()))
        }
        _ => {
            // 204 No Content (default).
            let mut builder = http::Response::builder().status(204);
            if let Some(etag) = &output.e_tag {
                builder = builder.header("ETag", etag);
            }
            builder
                .body(S3ResponseBody::empty())
                .map_err(|e| S3Error::internal_error(e.to_string()))
        }
    }
}

fn validate_post_policy(
    policy_b64: &str,
    bucket: &str,
    key: &str,
    content_len: usize,
) -> Result<(), S3Error> {
    let raw = base64_decode_simple(policy_b64).ok_or_else(|| {
        S3Error::with_message(S3ErrorCode::AccessDenied, "Invalid base64 POST policy")
    })?;
    let val: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| {
        S3Error::with_message(S3ErrorCode::AccessDenied, "Invalid JSON POST policy")
    })?;
    if let Some(exp_str) = val.get("expiration").and_then(serde_json::Value::as_str) {
        let now_iso = rustack_core::clock::global()
            .now_utc()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        if exp_str.ends_with('Z') && now_iso.as_str() > exp_str {
            return Err(S3Error::with_message(
                S3ErrorCode::AccessDenied,
                "Invalid according to Policy: Policy expired.",
            ));
        }
    }
    if let Some(conditions) = val.get("conditions").and_then(serde_json::Value::as_array) {
        for cond in conditions {
            if let Some(obj) = cond.as_object() {
                if let Some(b) = obj.get("bucket").and_then(serde_json::Value::as_str)
                    && b != bucket
                {
                    return Err(S3Error::with_message(
                        S3ErrorCode::AccessDenied,
                        "Invalid according to Policy: Policy Condition failed: bucket",
                    ));
                }
                if let Some(k) = obj.get("key").and_then(serde_json::Value::as_str)
                    && k != key
                {
                    return Err(S3Error::with_message(
                        S3ErrorCode::AccessDenied,
                        "Invalid according to Policy: Policy Condition failed: key",
                    ));
                }
            } else if let Some(arr) = cond.as_array()
                && arr.len() == 3
            {
                let op = arr[0].as_str().unwrap_or("");
                if op == "content-length-range" {
                    let min = arr[1].as_u64().unwrap_or(0);
                    let max = arr[2].as_u64().unwrap_or(u64::MAX);
                    let len_u64 = u64::try_from(content_len).unwrap_or(u64::MAX);
                    if len_u64 < min || len_u64 > max {
                        return Err(S3Error::with_message(
                            S3ErrorCode::EntityTooLarge,
                            "Invalid according to Policy: Policy Condition failed: \
                             content-length-range",
                        ));
                    }
                } else if let (Some(field), Some(expected)) = (arr[1].as_str(), arr[2].as_str()) {
                    let actual = match field {
                        "$bucket" => Some(bucket),
                        "$key" => Some(key),
                        _ => None,
                    };
                    if let Some(act) = actual {
                        let ok = match op {
                            "eq" => act == expected,
                            "starts-with" => act.starts_with(expected),
                            _ => true,
                        };
                        if !ok {
                            return Err(S3Error::with_message(
                                S3ErrorCode::AccessDenied,
                                format!(
                                    "Invalid according to Policy: Policy Condition failed: {field}"
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn base64_decode_simple(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return None;
    }
    let val = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    let (chunks, _) = clean.as_chunks::<4>();
    for chunk in chunks {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

fn dispatch_restore_object(
    bucket: Option<&str>,
    key: Option<&str>,
    query_params: &[(String, String)],
    body: &Bytes,
    provider: &RustackS3,
) -> Result<http::Response<S3ResponseBody>, S3Error> {
    let bucket_name = bucket
        .ok_or_else(|| S3Error::with_message(S3ErrorCode::InvalidRequest, "Missing bucket name"))?;
    let key_name = key
        .ok_or_else(|| S3Error::with_message(S3ErrorCode::InvalidRequest, "Missing object key"))?;
    let version_id = query_params
        .iter()
        .find(|(k, _)| k == "versionId")
        .map(|(_, v)| v.as_str());
    let body_str = std::str::from_utf8(body).unwrap_or("");
    let days = body_str
        .split("<Days>")
        .nth(1)
        .and_then(|rest| rest.split("</Days>").next())
        .and_then(|d| d.trim().parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);
    let newly_restored = provider.handle_restore_object(bucket_name, key_name, version_id, days)?;
    let status = if newly_restored { 202 } else { 200 };
    http::Response::builder()
        .status(status)
        .body(S3ResponseBody::empty())
        .map_err(|e| S3Error::internal_error(e.to_string()))
}
