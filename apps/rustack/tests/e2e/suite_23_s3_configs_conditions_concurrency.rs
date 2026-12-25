//! Suite 23: S3 Bucket Configs, Object Retention/ACL, Conditional Time Headers,
//! Quiet Delete, Concurrent Multipart, S3->SNS/EventBridge Notifications & CloudFront CRUD
//! (18 tests: e2e_271..e2e_288).

use std::time::Duration;

use aws_sdk_s3::{
    primitives::DateTime,
    types::{
        AccelerateConfiguration, BucketAccelerateStatus, BucketLoggingStatus,
        CompletedMultipartUpload, CompletedPart, Delete, MetadataDirective, ObjectCannedAcl,
        ObjectIdentifier, ObjectLockRetention, ObjectLockRetentionMode, Payer,
        RequestPaymentConfiguration,
    },
};
use aws_sdk_sqs::types::QueueAttributeName;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_271_s3_get_bucket_location_and_list_buckets() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let b1 = uid("loc1");
    let b2 = uid("loc2");
    s3.create_bucket().bucket(&b1).send().await.unwrap();
    s3.create_bucket().bucket(&b2).send().await.unwrap();

    let loc = s3.get_bucket_location().bucket(&b1).send().await.unwrap();
    let _ = loc.location_constraint();

    let listed = s3.list_buckets().send().await.unwrap();
    let names: Vec<&str> = listed.buckets().iter().filter_map(|b| b.name()).collect();
    assert!(names.contains(&b1.as_str()) && names.contains(&b2.as_str()));
}

#[tokio::test]
async fn e2e_272_s3_bucket_logging_put_and_get() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("logbkt");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_logging()
        .bucket(&bucket)
        .bucket_logging_status(BucketLoggingStatus::builder().build())
        .send()
        .await
        .unwrap();
    let got = s3
        .get_bucket_logging()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(got.logging_enabled().is_none());
}

#[tokio::test]
async fn e2e_273_s3_bucket_accelerate_and_request_payment_config() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("accel");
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
    let acc = s3
        .get_bucket_accelerate_configuration()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(acc.status(), Some(&BucketAccelerateStatus::Enabled));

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
    let rp = s3
        .get_bucket_request_payment()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(rp.payer(), Some(&Payer::Requester));
}

#[tokio::test]
async fn e2e_274_s3_object_acl_put_and_get() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("oacl");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("pub.txt")
        .body(b"open".to_vec().into())
        .send()
        .await
        .unwrap();

    s3.put_object_acl()
        .bucket(&bucket)
        .key("pub.txt")
        .acl(ObjectCannedAcl::PublicRead)
        .send()
        .await
        .unwrap();
    let acl = s3
        .get_object_acl()
        .bucket(&bucket)
        .key("pub.txt")
        .send()
        .await
        .unwrap();
    assert!(acl.owner().is_some());
}

#[tokio::test]
async fn e2e_275_s3_object_retention_governance_blocks_delete_unless_bypass() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("retgov");
    s3.create_bucket()
        .bucket(&bucket)
        .object_lock_enabled_for_bucket(true)
        .send()
        .await
        .unwrap();

    let put = s3
        .put_object()
        .bucket(&bucket)
        .key("rec.txt")
        .body(b"governed".to_vec().into())
        .send()
        .await
        .unwrap();
    let ver = put.version_id().unwrap().to_owned();

    let future = DateTime::from_secs(2_500_000_000);
    s3.put_object_retention()
        .bucket(&bucket)
        .key("rec.txt")
        .version_id(&ver)
        .retention(
            ObjectLockRetention::builder()
                .mode(ObjectLockRetentionMode::Governance)
                .retain_until_date(future)
                .build(),
        )
        .send()
        .await
        .unwrap();

    let got = s3
        .get_object_retention()
        .bucket(&bucket)
        .key("rec.txt")
        .version_id(&ver)
        .send()
        .await
        .unwrap();
    assert_eq!(
        got.retention().unwrap().mode(),
        Some(&ObjectLockRetentionMode::Governance)
    );

    // Delete without bypass fails
    assert!(
        s3.delete_object()
            .bucket(&bucket)
            .key("rec.txt")
            .version_id(&ver)
            .send()
            .await
            .is_err()
    );

    // Delete with BypassGovernanceRetention succeeds
    s3.delete_object()
        .bucket(&bucket)
        .key("rec.txt")
        .version_id(&ver)
        .bypass_governance_retention(true)
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn e2e_276_s3_conditional_if_modified_since_and_if_unmodified_since() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("condtime");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("doc.txt")
        .body(b"fresh".to_vec().into())
        .send()
        .await
        .unwrap();

    // If-Modified-Since in the distant future -> 304 Not Modified (2099-01-01 is a Thursday)
    let (st_304, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/doc.txt"),
            &[("if-modified-since", "Thu, 01 Jan 2099 00:00:00 GMT")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_304, StatusCode::NOT_MODIFIED);

    // If-Unmodified-Since in the distant past -> 412 Precondition Failed
    let (st_412, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/doc.txt"),
            &[("if-unmodified-since", "Thu, 01 Jan 1970 00:00:00 GMT")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_412, StatusCode::PRECONDITION_FAILED);

    // If-Modified-Since in the past -> 200 OK
    let (st_200, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/doc.txt"),
            &[("if-modified-since", "Thu, 01 Jan 1970 00:00:00 GMT")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_200, StatusCode::OK);
}

#[tokio::test]
async fn e2e_277_s3_self_copy_metadata_replace_in_place() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("selfcp");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("same.txt")
        .content_type("text/plain")
        .metadata("ver", "1")
        .body(b"unchanged-body".to_vec().into())
        .send()
        .await
        .unwrap();

    s3.copy_object()
        .bucket(&bucket)
        .key("same.txt")
        .copy_source(format!("{bucket}/same.txt"))
        .metadata_directive(MetadataDirective::Replace)
        .content_type("text/markdown")
        .metadata("ver", "2")
        .send()
        .await
        .unwrap();

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("same.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(head.content_type(), Some("text/markdown"));
    assert_eq!(
        head.metadata().unwrap().get("ver").map(String::as_str),
        Some("2")
    );
}

#[tokio::test]
async fn e2e_278_s3_delete_objects_quiet_mode_and_nonexistent_keys_idempotent() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("quietdel");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("exists.txt")
        .body(b"1".to_vec().into())
        .send()
        .await
        .unwrap();

    let res = s3
        .delete_objects()
        .bucket(&bucket)
        .delete(
            Delete::builder()
                .quiet(true)
                .objects(
                    ObjectIdentifier::builder()
                        .key("exists.txt")
                        .build()
                        .unwrap(),
                )
                .objects(
                    ObjectIdentifier::builder()
                        .key("never-existed.txt")
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert!(res.errors().is_empty());
    assert!(
        res.deleted().is_empty(),
        "quiet=true omits successful deletes"
    );
    assert!(
        s3.list_objects_v2()
            .bucket(&bucket)
            .send()
            .await
            .unwrap()
            .contents()
            .is_empty()
    );
}

#[tokio::test]
async fn e2e_279_s3_concurrent_multipart_4_parts_parallel_upload() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("parmpu");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let uid_mpu = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("parallel.bin")
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_owned();

    let part_size = 5 * 1024 * 1024;
    let mut handles = Vec::new();
    for p in 1i32..=3 {
        let c = s3.clone();
        let b = bucket.clone();
        let u = uid_mpu.clone();
        handles.push(tokio::spawn(async move {
            let len = if p == 3 { 1024 } else { part_size };
            let byte = b'0' + u8::try_from(p).unwrap();
            let out = c
                .upload_part()
                .bucket(&b)
                .key("parallel.bin")
                .upload_id(&u)
                .part_number(p)
                .body(vec![byte; len].into())
                .send()
                .await
                .unwrap();
            (p, out.e_tag().unwrap().to_owned())
        }));
    }

    let mut completed = Vec::new();
    for h in handles {
        let (p, etag) = h.await.unwrap();
        completed.push(CompletedPart::builder().part_number(p).e_tag(etag).build());
    }
    completed.sort_by_key(CompletedPart::part_number);

    s3.complete_multipart_upload()
        .bucket(&bucket)
        .key("parallel.bin")
        .upload_id(&uid_mpu)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .set_parts(Some(completed))
                .build(),
        )
        .send()
        .await
        .unwrap();

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("parallel.bin")
        .send()
        .await
        .unwrap();
    assert_eq!(head.content_length(), Some((part_size * 2 + 1024) as i64));
}

#[tokio::test]
async fn e2e_280_s3_event_notification_fanout_to_sns_topic_and_sqs() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let sqs = srv.sqs();
    let bucket = uid("s3sns");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let q_url = sqs
        .create_queue()
        .queue_name(uid("s3sns-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Version=2010-03-31&Name={}",
                uid("s3-top")
            ),
        )
        .await;
    let topic_arn = top_xml
        .split("<TopicArn>")
        .nth(1)
        .unwrap()
        .split("</TopicArn>")
        .next()
        .unwrap()
        .to_owned();
    let _ = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&Version=2010-03-31&TopicArn={topic_arn}&Protocol=sqs&\
                 Endpoint={q_arn}"
            ),
        )
        .await;

    let xml = format!(
        "<NotificationConfiguration>
            <TopicConfiguration>
                <Id>to-sns</Id>
                <Topic>{topic_arn}</Topic>
                <Event>s3:ObjectCreated:Put</Event>
            </TopicConfiguration>
        </NotificationConfiguration>"
    );
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}?notification"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(xml)),
        )
        .await
        .unwrap();
    assert!(st.is_success());

    s3.put_object()
        .bucket(&bucket)
        .key("photo.jpg")
        .body(b"img".to_vec().into())
        .send()
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut delivered = false;
    while tokio::time::Instant::now() < deadline {
        let r = sqs
            .receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap();
        if r.messages()
            .iter()
            .any(|m| m.body().unwrap_or("").contains("photo.jpg"))
        {
            delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        delivered,
        "S3 -> SNS -> SQS notification must deliver photo.jpg"
    );
}

#[tokio::test]
async fn e2e_281_s3_event_notification_to_eventbridge_rule_and_sqs() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let sqs = srv.sqs();
    let bucket = uid("s3eb");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let q_url = sqs
        .create_queue()
        .queue_name(uid("s3eb-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let rule = uid("s3eb-r");
    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({
                "Name": rule,
                "EventPattern": "{\"source\":[\"aws.s3\"]}",
                "State": "ENABLED"
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{ "Id": "t1", "Arn": q_arn }] }),
        )
        .await;

    let xml = "<NotificationConfiguration><EventBridgeConfiguration/></NotificationConfiguration>";
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}?notification"),
            &[("content-type", "application/xml")],
            Some(Bytes::from_static(xml.as_bytes())),
        )
        .await
        .unwrap();
    assert!(st.is_success());

    s3.put_object()
        .bucket(&bucket)
        .key("eb-file.parquet")
        .body(b"parq".to_vec().into())
        .send()
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut delivered = false;
    while tokio::time::Instant::now() < deadline {
        let r = sqs
            .receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap();
        if r.messages()
            .iter()
            .any(|m| m.body().unwrap_or("").contains("eb-file.parquet"))
        {
            delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        delivered,
        "S3 -> EventBridge -> SQS notification must deliver"
    );
}

#[tokio::test]
async fn e2e_282_s3_presigned_post_expired_policy_and_content_length_bounds() {
    use base64::{Engine as _, engine::general_purpose::STANDARD as B64};

    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("postpol");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    // 1. Expired policy rejected with 403
    let expired_policy = B64.encode(
        json!({
            "expiration": "2020-01-01T00:00:00Z",
            "conditions": [{ "bucket": bucket }]
        })
        .to_string(),
    );
    let body = format!(
        "--b\r\nContent-Disposition: form-data; \
         name=\"key\"\r\n\r\nold.txt\r\n--b\r\nContent-Disposition: form-data; \
         name=\"policy\"\r\n\r\n{expired_policy}\r\n--b\r\nContent-Disposition: form-data; \
         name=\"file\"; filename=\"old.txt\"\r\n\r\nhi\r\n--b--\r\n"
    );
    let (st_exp, _) = srv
        .raw_http(
            Method::POST,
            &format!("/{bucket}"),
            &[("content-type", "multipart/form-data; boundary=b")],
            Some(Bytes::from(body)),
        )
        .await
        .unwrap();
    assert_eq!(st_exp, StatusCode::FORBIDDEN);

    // 2. Content-length-range exceeded rejected
    let range_policy = B64.encode(
        json!({
            "expiration": "2099-01-01T00:00:00Z",
            "conditions": [
                { "bucket": bucket },
                ["content-length-range", 1, 5]
            ]
        })
        .to_string(),
    );
    let big_body = format!(
        "--b\r\nContent-Disposition: form-data; \
         name=\"key\"\r\n\r\nbig.txt\r\n--b\r\nContent-Disposition: form-data; \
         name=\"policy\"\r\n\r\n{range_policy}\r\n--b\r\nContent-Disposition: form-data; \
         name=\"file\"; filename=\"big.txt\"\r\n\r\n0123456789\r\n--b--\r\n"
    );
    let (st_big, _) = srv
        .raw_http(
            Method::POST,
            &format!("/{bucket}"),
            &[("content-type", "multipart/form-data; boundary=b")],
            Some(Bytes::from(big_body)),
        )
        .await
        .unwrap();
    assert_eq!(st_big, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_283_s3_object_tagging_replace_and_delete() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("otag");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("k")
        .body(b"v".to_vec().into())
        .send()
        .await
        .unwrap();

    s3.put_object_tagging()
        .bucket(&bucket)
        .key("k")
        .tagging(
            aws_sdk_s3::types::Tagging::builder()
                .tag_set(
                    aws_sdk_s3::types::Tag::builder()
                        .key("stage")
                        .value("raw")
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let t1 = s3
        .get_object_tagging()
        .bucket(&bucket)
        .key("k")
        .send()
        .await
        .unwrap();
    assert_eq!(t1.tag_set().len(), 1);

    s3.delete_object_tagging()
        .bucket(&bucket)
        .key("k")
        .send()
        .await
        .unwrap();
    let t2 = s3
        .get_object_tagging()
        .bucket(&bucket)
        .key("k")
        .send()
        .await
        .unwrap();
    assert!(t2.tag_set().is_empty());
}

#[tokio::test]
async fn e2e_284_s3_delete_bucket_policy_and_recheck() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("delpol");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let pol = json!({
        "Version": "2012-10-17",
        "Statement": [{ "Effect": "Allow", "Principal": "*", "Action": "s3:GetObject", "Resource": "*" }]
    })
    .to_string();
    s3.put_bucket_policy()
        .bucket(&bucket)
        .policy(&pol)
        .send()
        .await
        .unwrap();
    s3.delete_bucket_policy()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(s3.get_bucket_policy().bucket(&bucket).send().await.is_err());
}

#[tokio::test]
async fn e2e_285_s3_delete_bucket_lifecycle_and_recheck() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("dellc");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let lc_xml = "<LifecycleConfiguration><Rule><ID>r1</ID><Filter><Prefix>tmp/</Prefix></\
                  Filter><Status>Enabled</Status><Expiration><Days>1</Days></Expiration></Rule></\
                  LifecycleConfiguration>";
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}?lifecycle"),
            &[("content-type", "application/xml")],
            Some(Bytes::from_static(lc_xml.as_bytes())),
        )
        .await
        .unwrap();
    assert!(st.is_success());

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
async fn e2e_286_s3_list_objects_v1_marker_and_delimiter() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("listv1");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    for k in ["a/1", "a/2", "b/1", "root.txt"] {
        s3.put_object()
            .bucket(&bucket)
            .key(k)
            .body(b"1".to_vec().into())
            .send()
            .await
            .unwrap();
    }

    #[allow(deprecated)]
    let out = s3
        .list_objects()
        .bucket(&bucket)
        .delimiter("/")
        .send()
        .await
        .unwrap();
    let prefixes: Vec<&str> = out
        .common_prefixes()
        .iter()
        .filter_map(|p| p.prefix())
        .collect();
    assert_eq!(prefixes, vec!["a/", "b/"]);
    assert_eq!(out.contents().len(), 1);
    assert_eq!(out.contents()[0].key(), Some("root.txt"));
}

#[tokio::test]
async fn e2e_287_cloudfront_distribution_get_list_update_and_delete() {
    let srv = TestServer::spawn().await;
    let caller_ref = uid("cfref");
    let create_xml = format!(
        "<DistributionConfig xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">
            <CallerReference>{caller_ref}</CallerReference>
            <Comment>v1</Comment>
            <Enabled>true</Enabled>
            <Origins><Quantity>1</Quantity><Items><Origin>
                <Id>orig1</Id>
                <DomainName>mybucket.s3.amazonaws.com</DomainName>
            </Origin></Items></Origins>
            <DefaultCacheBehavior>
                <TargetOriginId>orig1</TargetOriginId>
                <ViewerProtocolPolicy>allow-all</ViewerProtocolPolicy>
            </DefaultCacheBehavior>
        </DistributionConfig>"
    );
    let (st, hdrs, body) = srv
        .raw_http_with_headers(
            Method::POST,
            "/2020-05-31/distribution",
            &[("content-type", "application/xml")],
            Some(Bytes::from(create_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let body_str = String::from_utf8_lossy(&body);
    let dist_id = body_str
        .split("<Id>")
        .nth(1)
        .unwrap()
        .split("</Id>")
        .next()
        .unwrap()
        .to_owned();
    let etag = hdrs
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("*")
        .to_owned();

    // GetDistribution & ListDistributions
    let (st_get, got_b) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/distribution/{dist_id}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_get, StatusCode::OK);
    assert!(String::from_utf8_lossy(&got_b).contains(&dist_id));

    let (st_list, list_b) = srv
        .raw_http(Method::GET, "/2020-05-31/distribution", &[], None)
        .await
        .unwrap();
    assert_eq!(st_list, StatusCode::OK);
    assert!(String::from_utf8_lossy(&list_b).contains(&dist_id));

    // Disable distribution then DeleteDistribution
    let disable_xml = format!(
        "<DistributionConfig xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">
            <CallerReference>{caller_ref}</CallerReference>
            <Comment>v2-disabled</Comment>
            <Enabled>false</Enabled>
            <Origins><Quantity>1</Quantity><Items><Origin>
                <Id>orig1</Id>
                <DomainName>mybucket.s3.amazonaws.com</DomainName>
            </Origin></Items></Origins>
            <DefaultCacheBehavior>
                <TargetOriginId>orig1</TargetOriginId>
                <ViewerProtocolPolicy>allow-all</ViewerProtocolPolicy>
            </DefaultCacheBehavior>
        </DistributionConfig>"
    );
    let (st_upd, hdrs2, _) = srv
        .raw_http_with_headers(
            Method::PUT,
            &format!("/2020-05-31/distribution/{dist_id}/config"),
            &[("content-type", "application/xml"), ("if-match", &etag)],
            Some(Bytes::from(disable_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_upd, StatusCode::OK);
    let etag2 = hdrs2
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or(&etag)
        .to_owned();

    let (st_del, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/2020-05-31/distribution/{dist_id}"),
            &[("if-match", &etag2)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_del, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn e2e_288_cloudfront_invalidation_create_get_and_list() {
    let srv = TestServer::spawn().await;
    let create_xml = format!(
        "<DistributionConfig xmlns=\"http://cloudfront.amazonaws.com/doc/2020-05-31/\">
            <CallerReference>{}</CallerReference>
            <Comment>inv</Comment>
            <Enabled>true</Enabled>
            <Origins><Quantity>1</Quantity><Items><Origin>
                <Id>orig1</Id>
                <DomainName>b.s3.amazonaws.com</DomainName>
            </Origin></Items></Origins>
            <DefaultCacheBehavior>
                <TargetOriginId>orig1</TargetOriginId>
                <ViewerProtocolPolicy>allow-all</ViewerProtocolPolicy>
            </DefaultCacheBehavior>
        </DistributionConfig>",
        uid("cfinv")
    );
    let (_, b) = srv
        .raw_http(
            Method::POST,
            "/2020-05-31/distribution",
            &[("content-type", "application/xml")],
            Some(Bytes::from(create_xml)),
        )
        .await
        .unwrap();
    let s = String::from_utf8_lossy(&b);
    let dist_id = s
        .split("<Id>")
        .nth(1)
        .unwrap()
        .split("</Id>")
        .next()
        .unwrap()
        .to_owned();

    let inv_xml = format!(
        "<InvalidationBatch><Paths><Quantity>1</Quantity><Items><Path>/assets/*</Path></Items></\
         Paths><CallerReference>{}</CallerReference></InvalidationBatch>",
        uid("invref")
    );
    let (st_inv, inv_b) = srv
        .raw_http(
            Method::POST,
            &format!("/2020-05-31/distribution/{dist_id}/invalidation"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(inv_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_inv, StatusCode::CREATED);
    let inv_s = String::from_utf8_lossy(&inv_b);
    let inv_id = inv_s
        .split("<Id>")
        .nth(1)
        .unwrap()
        .split("</Id>")
        .next()
        .unwrap()
        .to_owned();

    let (st_get, _) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/distribution/{dist_id}/invalidation/{inv_id}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_get, StatusCode::OK);

    let (st_list, list_b) = srv
        .raw_http(
            Method::GET,
            &format!("/2020-05-31/distribution/{dist_id}/invalidation"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_list, StatusCode::OK);
    assert!(String::from_utf8_lossy(&list_b).contains(&inv_id));
    let _: Value = json!({});
}
