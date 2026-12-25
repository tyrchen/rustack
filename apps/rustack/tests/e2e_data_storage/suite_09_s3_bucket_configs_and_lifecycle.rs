//! Suite 09: S3 Bucket Configs & Lifecycle (`e2e_673` – `e2e_693`, 21 tests).

use std::collections::HashMap;

use aws_sdk_s3::{
    primitives::ByteStream,
    types::{
        AbortIncompleteMultipartUpload, AccelerateConfiguration, BucketAccelerateStatus,
        BucketCannedAcl, BucketLifecycleConfiguration, BucketLocationConstraint,
        BucketLoggingStatus, BucketVersioningStatus, CorsConfiguration, CorsRule,
        CreateBucketConfiguration, ErrorDocument, Event, ExpirationStatus, FilterRule,
        FilterRuleName, IndexDocument, LambdaFunctionConfiguration, LifecycleExpiration,
        LifecycleRule, LifecycleRuleFilter, LoggingEnabled, NoncurrentVersionExpiration,
        NotificationConfiguration, NotificationConfigurationFilter, ObjectOwnership,
        OwnershipControls, OwnershipControlsRule, Payer, PublicAccessBlockConfiguration,
        QueueConfiguration, RequestPaymentConfiguration, S3KeyFilter, ServerSideEncryption,
        ServerSideEncryptionByDefault, ServerSideEncryptionConfiguration, ServerSideEncryptionRule,
        Tag, Tagging, TopicConfiguration, VersioningConfiguration, WebsiteConfiguration,
    },
};
use http::{Method, StatusCode};

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_673_s3_cors_multi_rule_preflight_matching_and_rejection() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cors-multi");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let rule_read = CorsRule::builder()
        .id("read-only")
        .allowed_origins("https://app.example.com")
        .allowed_methods("GET")
        .allowed_headers("Authorization")
        .expose_headers("ETag")
        .max_age_seconds(600)
        .build()
        .unwrap();
    let rule_write = CorsRule::builder()
        .id("admin-write")
        .allowed_origins("https://admin.example.com")
        .allowed_methods("PUT")
        .allowed_methods("DELETE")
        .allowed_headers("*")
        .max_age_seconds(1200)
        .build()
        .unwrap();

    s3.put_bucket_cors()
        .bucket(&bucket)
        .cors_configuration(
            CorsConfiguration::builder()
                .cors_rules(rule_read)
                .cors_rules(rule_write)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("put_bucket_cors");

    // Matching rule 1
    let (st1, h1, _) = srv
        .raw_http_with_headers(
            Method::OPTIONS,
            &format!("/{bucket}/file.txt"),
            &[
                ("origin", "https://app.example.com"),
                ("access-control-request-method", "GET"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(
        h1.get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://app.example.com")
    );
    assert_eq!(
        h1.get("access-control-max-age")
            .and_then(|v| v.to_str().ok()),
        Some("600")
    );

    // Matching rule 2
    let (st2, h2, _) = srv
        .raw_http_with_headers(
            Method::OPTIONS,
            &format!("/{bucket}/file.txt"),
            &[
                ("origin", "https://admin.example.com"),
                ("access-control-request-method", "PUT"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(
        h2.get("access-control-max-age")
            .and_then(|v| v.to_str().ok()),
        Some("1200")
    );

    // Disallowed method on app.example.com -> 403
    let (st_deny, _) = srv
        .raw_http(
            Method::OPTIONS,
            &format!("/{bucket}/file.txt"),
            &[
                ("origin", "https://app.example.com"),
                ("access-control-request-method", "DELETE"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_deny, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn e2e_674_s3_cors_get_and_delete_roundtrip() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cors-crud");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_cors()
        .bucket(&bucket)
        .cors_configuration(
            CorsConfiguration::builder()
                .cors_rules(
                    CorsRule::builder()
                        .allowed_origins("*")
                        .allowed_methods("GET")
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let got = s3.get_bucket_cors().bucket(&bucket).send().await.unwrap();
    assert_eq!(got.cors_rules().len(), 1);

    s3.delete_bucket_cors()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    let err = s3
        .get_bucket_cors()
        .bucket(&bucket)
        .send()
        .await
        .expect_err("deleted CORS must 404");
    assert!(format!("{err:?}").contains("NoSuchCORSConfiguration"));
}

#[tokio::test]
async fn e2e_675_s3_bucket_policy_crud_and_policy_status() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("pol-crud");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let doc = format!(
        "{{\"Version\":\"2012-10-17\",\"Statement\":[{{\"Sid\":\"Read\",\"Effect\":\"Allow\",\"\
         Principal\":{{\"AWS\":\"arn:aws:iam::000000000000:root\"}},\"Action\":\"s3:GetObject\",\"\
         Resource\":\"arn:aws:s3:::{bucket}/*\"}}]}}"
    );
    s3.put_bucket_policy()
        .bucket(&bucket)
        .policy(&doc)
        .send()
        .await
        .expect("put_bucket_policy");

    let got = s3.get_bucket_policy().bucket(&bucket).send().await.unwrap();
    assert_eq!(got.policy(), Some(doc.as_str()));

    let status = s3
        .get_bucket_policy_status()
        .bucket(&bucket)
        .send()
        .await
        .expect("get_bucket_policy_status");
    assert_eq!(status.policy_status().unwrap().is_public(), Some(false));

    s3.delete_bucket_policy()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(s3.get_bucket_policy().bucket(&bucket).send().await.is_err());
}

#[tokio::test]
async fn e2e_676_s3_bucket_tagging_put_get_replace_delete() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("btag-crud");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_tagging()
        .bucket(&bucket)
        .tagging(
            Tagging::builder()
                .tag_set(Tag::builder().key("env").value("dev").build().unwrap())
                .tag_set(Tag::builder().key("owner").value("eng").build().unwrap())
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let got1 = s3
        .get_bucket_tagging()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(got1.tag_set().len(), 2);

    // Replace with single tag
    s3.put_bucket_tagging()
        .bucket(&bucket)
        .tagging(
            Tagging::builder()
                .tag_set(Tag::builder().key("env").value("prod").build().unwrap())
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let got2 = s3
        .get_bucket_tagging()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(got2.tag_set().len(), 1);
    assert_eq!(got2.tag_set()[0].value(), "prod");

    s3.delete_bucket_tagging()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    let err = s3
        .get_bucket_tagging()
        .bucket(&bucket)
        .send()
        .await
        .expect_err("deleted bucket tags must fail");
    assert!(format!("{err:?}").contains("NoSuchTagSet"));
}

#[tokio::test]
async fn e2e_677_s3_bucket_encryption_aes256_and_kms_crud() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("enc-crud");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    // AES256
    s3.put_bucket_encryption()
        .bucket(&bucket)
        .server_side_encryption_configuration(
            ServerSideEncryptionConfiguration::builder()
                .rules(
                    ServerSideEncryptionRule::builder()
                        .apply_server_side_encryption_by_default(
                            ServerSideEncryptionByDefault::builder()
                                .sse_algorithm(ServerSideEncryption::Aes256)
                                .build()
                                .unwrap(),
                        )
                        .build(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("put AES256 encryption");

    let got1 = s3
        .get_bucket_encryption()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    let alg1 = got1.server_side_encryption_configuration().unwrap().rules()[0]
        .apply_server_side_encryption_by_default()
        .unwrap()
        .sse_algorithm();
    assert_eq!(alg1, &ServerSideEncryption::Aes256);

    // Update to KMS with key ID & BucketKeyEnabled
    s3.put_bucket_encryption()
        .bucket(&bucket)
        .server_side_encryption_configuration(
            ServerSideEncryptionConfiguration::builder()
                .rules(
                    ServerSideEncryptionRule::builder()
                        .bucket_key_enabled(true)
                        .apply_server_side_encryption_by_default(
                            ServerSideEncryptionByDefault::builder()
                                .sse_algorithm(ServerSideEncryption::AwsKms)
                                .kms_master_key_id("arn:aws:kms:us-east-1:000000000000:key/abc")
                                .build()
                                .unwrap(),
                        )
                        .build(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("put KMS encryption");

    let got2 = s3
        .get_bucket_encryption()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    let r2 = &got2.server_side_encryption_configuration().unwrap().rules()[0];
    assert_eq!(r2.bucket_key_enabled(), Some(true));
    assert_eq!(
        r2.apply_server_side_encryption_by_default()
            .unwrap()
            .sse_algorithm(),
        &ServerSideEncryption::AwsKms
    );

    s3.delete_bucket_encryption()
        .bucket(&bucket)
        .send()
        .await
        .expect("delete_bucket_encryption");
    assert!(
        s3.get_bucket_encryption()
            .bucket(&bucket)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_678_s3_public_access_block_put_get_update_delete() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("pab-crud");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_public_access_block()
        .bucket(&bucket)
        .public_access_block_configuration(
            PublicAccessBlockConfiguration::builder()
                .block_public_acls(true)
                .ignore_public_acls(true)
                .block_public_policy(true)
                .restrict_public_buckets(true)
                .build(),
        )
        .send()
        .await
        .unwrap();

    let got = s3
        .get_public_access_block()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    let cfg = got.public_access_block_configuration().unwrap();
    assert_eq!(cfg.block_public_acls(), Some(true));
    assert_eq!(cfg.restrict_public_buckets(), Some(true));

    // Partial toggle
    s3.put_public_access_block()
        .bucket(&bucket)
        .public_access_block_configuration(
            PublicAccessBlockConfiguration::builder()
                .block_public_acls(false)
                .ignore_public_acls(true)
                .block_public_policy(false)
                .restrict_public_buckets(true)
                .build(),
        )
        .send()
        .await
        .unwrap();

    let got2 = s3
        .get_public_access_block()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    let cfg2 = got2.public_access_block_configuration().unwrap();
    assert_eq!(cfg2.block_public_acls(), Some(false));
    assert_eq!(cfg2.ignore_public_acls(), Some(true));

    s3.delete_public_access_block()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(
        s3.get_public_access_block()
            .bucket(&bucket)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_679_s3_ownership_controls_put_get_delete() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("own-crud");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_ownership_controls()
        .bucket(&bucket)
        .ownership_controls(
            OwnershipControls::builder()
                .rules(
                    OwnershipControlsRule::builder()
                        .object_ownership(ObjectOwnership::BucketOwnerEnforced)
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let got = s3
        .get_bucket_ownership_controls()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(
        got.ownership_controls().unwrap().rules()[0].object_ownership(),
        &ObjectOwnership::BucketOwnerEnforced
    );

    s3.delete_bucket_ownership_controls()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(
        s3.get_bucket_ownership_controls()
            .bucket(&bucket)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_680_s3_bucket_versioning_unversioned_enabled_suspended() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("bver-cfg");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let v0 = s3
        .get_bucket_versioning()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(v0.status().is_none());

    s3.put_bucket_versioning()
        .bucket(&bucket)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Enabled)
                .build(),
        )
        .send()
        .await
        .unwrap();
    let v1 = s3
        .get_bucket_versioning()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(v1.status(), Some(&BucketVersioningStatus::Enabled));

    s3.put_bucket_versioning()
        .bucket(&bucket)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Suspended)
                .build(),
        )
        .send()
        .await
        .unwrap();
    let v2 = s3
        .get_bucket_versioning()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(v2.status(), Some(&BucketVersioningStatus::Suspended));
}

#[tokio::test]
async fn e2e_681_s3_bucket_website_index_and_error_document_crud() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("web-crud");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_website()
        .bucket(&bucket)
        .website_configuration(
            WebsiteConfiguration::builder()
                .index_document(
                    IndexDocument::builder()
                        .suffix("index.html")
                        .build()
                        .unwrap(),
                )
                .error_document(ErrorDocument::builder().key("error.html").build().unwrap())
                .build(),
        )
        .send()
        .await
        .expect("put_bucket_website");

    let got = s3
        .get_bucket_website()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(got.index_document().unwrap().suffix(), "index.html");
    assert_eq!(got.error_document().unwrap().key(), "error.html");

    s3.delete_bucket_website()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(
        s3.get_bucket_website()
            .bucket(&bucket)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_682_s3_bucket_accelerate_enabled_and_suspended() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("acc-cfg");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_accelerate_configuration()
        .bucket(&bucket)
        .accelerate_configuration(
            AccelerateConfiguration::builder()
                .status(BucketAccelerateStatus::Enabled)
                .build(),
        )
        .send()
        .await
        .unwrap();
    let g1 = s3
        .get_bucket_accelerate_configuration()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(g1.status(), Some(&BucketAccelerateStatus::Enabled));

    s3.put_bucket_accelerate_configuration()
        .bucket(&bucket)
        .accelerate_configuration(
            AccelerateConfiguration::builder()
                .status(BucketAccelerateStatus::Suspended)
                .build(),
        )
        .send()
        .await
        .unwrap();
    let g2 = s3
        .get_bucket_accelerate_configuration()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(g2.status(), Some(&BucketAccelerateStatus::Suspended));
}

#[tokio::test]
async fn e2e_683_s3_bucket_logging_enable_and_disable() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let src = uid("log-src");
    let dst = uid("log-dst");
    s3.create_bucket().bucket(&src).send().await.unwrap();
    s3.create_bucket().bucket(&dst).send().await.unwrap();

    s3.put_bucket_logging()
        .bucket(&src)
        .bucket_logging_status(
            BucketLoggingStatus::builder()
                .logging_enabled(
                    LoggingEnabled::builder()
                        .target_bucket(&dst)
                        .target_prefix("access-logs/")
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();

    let g1 = s3.get_bucket_logging().bucket(&src).send().await.unwrap();
    let le = g1.logging_enabled().unwrap();
    assert_eq!(le.target_bucket(), dst);
    assert_eq!(le.target_prefix(), "access-logs/");

    // Disable logging
    s3.put_bucket_logging()
        .bucket(&src)
        .bucket_logging_status(BucketLoggingStatus::builder().build())
        .send()
        .await
        .unwrap();
    let g2 = s3.get_bucket_logging().bucket(&src).send().await.unwrap();
    assert!(g2.logging_enabled().is_none());
}

#[tokio::test]
async fn e2e_684_s3_bucket_request_payment_owner_vs_requester() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("req-pay");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let p0 = s3
        .get_bucket_request_payment()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(p0.payer(), Some(&Payer::BucketOwner));

    s3.put_bucket_request_payment()
        .bucket(&bucket)
        .request_payment_configuration(
            RequestPaymentConfiguration::builder()
                .payer(Payer::Requester)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let p1 = s3
        .get_bucket_request_payment()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(p1.payer(), Some(&Payer::Requester));
}

#[tokio::test]
async fn e2e_685_s3_lifecycle_prefix_expiration_and_simclock_eval() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lc-exp");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("tmp/short.txt")
        .body(ByteStream::from_static(b"ephemeral"))
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("keep/long.txt")
        .body(ByteStream::from_static(b"permanent"))
        .send()
        .await
        .unwrap();

    s3.put_bucket_lifecycle_configuration()
        .bucket(&bucket)
        .lifecycle_configuration(
            BucketLifecycleConfiguration::builder()
                .rules(
                    LifecycleRule::builder()
                        .id("expire-tmp")
                        .status(ExpirationStatus::Enabled)
                        .filter(LifecycleRuleFilter::builder().prefix("tmp/").build())
                        .expiration(LifecycleExpiration::builder().days(3).build())
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("put lifecycle");

    // Advance SimClock 4 days -> tmp/ expires, keep/ survives
    srv.advance_clock(4 * 86_400, false).await;

    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("tmp/short.txt")
            .send()
            .await
            .is_err(),
        "tmp/short.txt must be expired after 4 days"
    );
    let kept = s3
        .get_object()
        .bucket(&bucket)
        .key("keep/long.txt")
        .send()
        .await
        .expect("keep/long.txt must remain readable")
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(kept.as_ref(), b"permanent");
}

#[tokio::test]
async fn e2e_686_s3_lifecycle_tag_filter_config_and_delete() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lc-tag");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_lifecycle_configuration()
        .bucket(&bucket)
        .lifecycle_configuration(
            BucketLifecycleConfiguration::builder()
                .rules(
                    LifecycleRule::builder()
                        .id("tag-exp")
                        .status(ExpirationStatus::Enabled)
                        .filter(
                            LifecycleRuleFilter::builder()
                                .tag(Tag::builder().key("ttl").value("short").build().unwrap())
                                .build(),
                        )
                        .expiration(LifecycleExpiration::builder().days(7).build())
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let got = s3
        .get_bucket_lifecycle_configuration()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(got.rules().len(), 1);
    assert_eq!(got.rules()[0].id(), Some("tag-exp"));

    s3.delete_bucket_lifecycle()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(
        s3.get_bucket_lifecycle_configuration()
            .bucket(&bucket)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_687_s3_lifecycle_noncurrent_version_and_abort_multipart_config() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lc-nc-mp");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_lifecycle_configuration()
        .bucket(&bucket)
        .lifecycle_configuration(
            BucketLifecycleConfiguration::builder()
                .rules(
                    LifecycleRule::builder()
                        .id("cleanup-all")
                        .status(ExpirationStatus::Enabled)
                        .filter(LifecycleRuleFilter::builder().prefix("data/").build())
                        .noncurrent_version_expiration(
                            NoncurrentVersionExpiration::builder()
                                .noncurrent_days(30)
                                .build(),
                        )
                        .abort_incomplete_multipart_upload(
                            AbortIncompleteMultipartUpload::builder()
                                .days_after_initiation(7)
                                .build(),
                        )
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("put noncurrent + abort multipart lifecycle");

    let got = s3
        .get_bucket_lifecycle_configuration()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    let rule = &got.rules()[0];
    assert_eq!(
        rule.noncurrent_version_expiration()
            .unwrap()
            .noncurrent_days(),
        Some(30)
    );
    assert_eq!(
        rule.abort_incomplete_multipart_upload()
            .unwrap()
            .days_after_initiation(),
        Some(7)
    );
}

#[tokio::test]
async fn e2e_688_s3_notification_config_sqs_sns_lambda_filter_rules() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("notif-all");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let filter = NotificationConfigurationFilter::builder()
        .key(
            S3KeyFilter::builder()
                .filter_rules(
                    FilterRule::builder()
                        .name(FilterRuleName::Prefix)
                        .value("uploads/")
                        .build(),
                )
                .filter_rules(
                    FilterRule::builder()
                        .name(FilterRuleName::Suffix)
                        .value(".jpg")
                        .build(),
                )
                .build(),
        )
        .build();

    s3.put_bucket_notification_configuration()
        .bucket(&bucket)
        .notification_configuration(
            NotificationConfiguration::builder()
                .queue_configurations(
                    QueueConfiguration::builder()
                        .id("q1")
                        .queue_arn("arn:aws:sqs:us-east-1:000000000000:q1")
                        .events(Event::S3ObjectCreated)
                        .filter(filter.clone())
                        .build()
                        .unwrap(),
                )
                .topic_configurations(
                    TopicConfiguration::builder()
                        .id("t1")
                        .topic_arn("arn:aws:sns:us-east-1:000000000000:t1")
                        .events(Event::S3ObjectRemoved)
                        .build()
                        .unwrap(),
                )
                .lambda_function_configurations(
                    LambdaFunctionConfiguration::builder()
                        .id("l1")
                        .lambda_function_arn("arn:aws:lambda:us-east-1:000000000000:function:fn1")
                        .events(Event::S3ObjectCreatedPut)
                        .filter(filter)
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .expect("put_bucket_notification_configuration");

    let got = s3
        .get_bucket_notification_configuration()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(got.queue_configurations().len(), 1);
    assert_eq!(got.topic_configurations().len(), 1);
    assert_eq!(got.lambda_function_configurations().len(), 1);
    assert_eq!(got.queue_configurations()[0].id(), Some("q1"));
}

#[tokio::test]
async fn e2e_689_s3_get_bucket_location_default_and_regional() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let b_us = uid("loc-us");
    let b_eu = uid("loc-eu");

    s3.create_bucket().bucket(&b_us).send().await.unwrap();
    let loc_us = s3.get_bucket_location().bucket(&b_us).send().await.unwrap();
    // In AWS S3, us-east-1 returns empty/None LocationConstraint
    assert!(
        loc_us.location_constraint().is_none()
            || loc_us.location_constraint().unwrap().as_str().is_empty()
            || loc_us.location_constraint().unwrap().as_str() == "us-east-1"
    );

    s3.create_bucket()
        .bucket(&b_eu)
        .create_bucket_configuration(
            CreateBucketConfiguration::builder()
                .location_constraint(BucketLocationConstraint::EuWest1)
                .build(),
        )
        .send()
        .await
        .unwrap();
    let loc_eu = s3.get_bucket_location().bucket(&b_eu).send().await.unwrap();
    assert_eq!(
        loc_eu.location_constraint(),
        Some(&BucketLocationConstraint::EuWest1)
    );
}

#[tokio::test]
async fn e2e_690_s3_list_buckets_ordering_and_deletion_cleanup() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let names = [
        format!("z-{}", uid("lb")),
        format!("a-{}", uid("lb")),
        format!("m-{}", uid("lb")),
        format!("b-{}", uid("lb")),
    ];
    for n in &names {
        s3.create_bucket().bucket(n).send().await.unwrap();
    }

    let list1 = s3.list_buckets().send().await.unwrap();
    let got1: Vec<&str> = list1.buckets().iter().filter_map(|b| b.name()).collect();
    for n in &names {
        assert!(got1.contains(&n.as_str()));
    }
    for b in list1.buckets() {
        assert!(b.creation_date().is_some());
    }

    // Delete one bucket and verify removal
    s3.delete_bucket().bucket(&names[2]).send().await.unwrap();
    let list2 = s3.list_buckets().send().await.unwrap();
    let got2: Vec<&str> = list2.buckets().iter().filter_map(|b| b.name()).collect();
    assert!(!got2.contains(&names[2].as_str()));
    assert_eq!(got2.len(), 3);
}

#[tokio::test]
async fn e2e_691_s3_object_tagging_crud_and_versioned_isolation() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("otag-ver");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_bucket_versioning()
        .bucket(&bucket)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Enabled)
                .build(),
        )
        .send()
        .await
        .unwrap();

    let v1 = s3
        .put_object()
        .bucket(&bucket)
        .key("doc.txt")
        .body(ByteStream::from_static(b"v1"))
        .send()
        .await
        .unwrap()
        .version_id()
        .unwrap()
        .to_owned();
    let v2 = s3
        .put_object()
        .bucket(&bucket)
        .key("doc.txt")
        .body(ByteStream::from_static(b"v2"))
        .send()
        .await
        .unwrap()
        .version_id()
        .unwrap()
        .to_owned();

    s3.put_object_tagging()
        .bucket(&bucket)
        .key("doc.txt")
        .version_id(&v1)
        .tagging(
            Tagging::builder()
                .tag_set(Tag::builder().key("ver").value("one").build().unwrap())
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    s3.put_object_tagging()
        .bucket(&bucket)
        .key("doc.txt")
        .version_id(&v2)
        .tagging(
            Tagging::builder()
                .tag_set(Tag::builder().key("ver").value("two").build().unwrap())
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let t1: HashMap<_, _> = s3
        .get_object_tagging()
        .bucket(&bucket)
        .key("doc.txt")
        .version_id(&v1)
        .send()
        .await
        .unwrap()
        .tag_set()
        .iter()
        .map(|t| (t.key().to_owned(), t.value().to_owned()))
        .collect();
    let t2: HashMap<_, _> = s3
        .get_object_tagging()
        .bucket(&bucket)
        .key("doc.txt")
        .version_id(&v2)
        .send()
        .await
        .unwrap()
        .tag_set()
        .iter()
        .map(|t| (t.key().to_owned(), t.value().to_owned()))
        .collect();
    assert_eq!(t1.get("ver").map(String::as_str), Some("one"));
    assert_eq!(t2.get("ver").map(String::as_str), Some("two"));

    // Deleting v1 tags leaves v2 tags intact
    s3.delete_object_tagging()
        .bucket(&bucket)
        .key("doc.txt")
        .version_id(&v1)
        .send()
        .await
        .unwrap();
    assert!(
        s3.get_object_tagging()
            .bucket(&bucket)
            .key("doc.txt")
            .version_id(&v1)
            .send()
            .await
            .unwrap()
            .tag_set()
            .is_empty()
    );
    assert_eq!(
        s3.get_object_tagging()
            .bucket(&bucket)
            .key("doc.txt")
            .version_id(&v2)
            .send()
            .await
            .unwrap()
            .tag_set()
            .len(),
        1
    );
}

#[tokio::test]
async fn e2e_692_s3_bucket_acl_canned_and_grants() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("bacl-crud");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let acl0 = s3.get_bucket_acl().bucket(&bucket).send().await.unwrap();
    assert!(acl0.owner().is_some());
    assert!(!acl0.grants().is_empty());

    s3.put_bucket_acl()
        .bucket(&bucket)
        .acl(BucketCannedAcl::PublicRead)
        .send()
        .await
        .expect("put_bucket_acl");

    let acl1 = s3.get_bucket_acl().bucket(&bucket).send().await.unwrap();
    assert!(acl1.grants().len() >= 2);
}

#[tokio::test]
async fn e2e_693_s3_head_bucket_and_missing_bucket_errors() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("hb-err");

    assert!(s3.head_bucket().bucket(&bucket).send().await.is_err());

    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.head_bucket()
        .bucket(&bucket)
        .send()
        .await
        .expect("head_bucket 200");

    let del_missing = s3
        .delete_bucket()
        .bucket(uid("never-created"))
        .send()
        .await
        .expect_err("delete nonexistent bucket must fail");
    assert!(format!("{del_missing:?}").contains("NoSuchBucket"));
}
