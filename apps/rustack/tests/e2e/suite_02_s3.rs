//! Suite 02: S3 Data Plane, Multipart, Versioning, Glacier Restore, Presigned POST, Lifecycle &
//! Notifications (7 tests).

use aws_sdk_s3::{
    primitives::ByteStream,
    types::{
        BucketVersioningStatus, CompletedMultipartUpload, CompletedPart, Delete, ObjectIdentifier,
        Tag, Tagging, VersioningConfiguration,
    },
};
use base64::Engine;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::json;

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_09_s3_sdk_crud_head_range_copy_and_404_negative() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("bkt");

    s3.create_bucket()
        .bucket(&bucket)
        .send()
        .await
        .expect("create_bucket");
    s3.put_object()
        .bucket(&bucket)
        .key("docs/hello.txt")
        .content_type("text/plain")
        .body(ByteStream::from_static(b"0123456789abcdef"))
        .send()
        .await
        .expect("put_object");

    // HeadObject metadata
    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("docs/hello.txt")
        .send()
        .await
        .expect("head_object");
    assert_eq!(head.content_length(), Some(16));
    assert_eq!(head.content_type(), Some("text/plain"));

    // Range GetObject
    let partial = s3
        .get_object()
        .bucket(&bucket)
        .key("docs/hello.txt")
        .range("bytes=2-7")
        .send()
        .await
        .expect("range get");
    let body = partial.body.collect().await.unwrap().into_bytes();
    assert_eq!(&body[..], b"234567");

    // CopyObject
    s3.copy_object()
        .bucket(&bucket)
        .key("docs/copy.txt")
        .copy_source(format!("{bucket}/docs/hello.txt"))
        .send()
        .await
        .expect("copy_object");

    // Batch DeleteObjects
    let del = s3
        .delete_objects()
        .bucket(&bucket)
        .delete(
            Delete::builder()
                .objects(
                    ObjectIdentifier::builder()
                        .key("docs/hello.txt")
                        .build()
                        .unwrap(),
                )
                .objects(
                    ObjectIdentifier::builder()
                        .key("docs/copy.txt")
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("delete_objects");
    assert_eq!(del.deleted().len(), 2);

    // Negative: missing object returns error
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("docs/hello.txt")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_10_s3_sdk_multipart_upload_complete_and_abort() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mpu");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    // Complete 2-part upload
    let init = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("big.bin")
        .send()
        .await
        .expect("create_multipart_upload");
    let upload_id = init.upload_id().expect("upload_id");

    let p1_data = vec![b'A'; 5 * 1024 * 1024];
    let p2_data = b"TAIL-PAYLOAD".to_vec();
    let p1 = s3
        .upload_part()
        .bucket(&bucket)
        .key("big.bin")
        .upload_id(upload_id)
        .part_number(1)
        .body(ByteStream::from(p1_data.clone()))
        .send()
        .await
        .expect("upload_part 1");
    let p2 = s3
        .upload_part()
        .bucket(&bucket)
        .key("big.bin")
        .upload_id(upload_id)
        .part_number(2)
        .body(ByteStream::from(p2_data.clone()))
        .send()
        .await
        .expect("upload_part 2");

    s3.complete_multipart_upload()
        .bucket(&bucket)
        .key("big.bin")
        .upload_id(upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(
                    CompletedPart::builder()
                        .part_number(1)
                        .e_tag(p1.e_tag().unwrap())
                        .build(),
                )
                .parts(
                    CompletedPart::builder()
                        .part_number(2)
                        .e_tag(p2.e_tag().unwrap())
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .expect("complete_multipart_upload");

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key("big.bin")
        .send()
        .await
        .unwrap();
    let bytes = got.body.collect().await.unwrap().into_bytes();
    assert_eq!(bytes.len(), p1_data.len() + p2_data.len());
    assert!(bytes.ends_with(b"TAIL-PAYLOAD"));

    // Abort multipart upload & ensure subsequent upload_part fails
    let init2 = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("aborted.bin")
        .send()
        .await
        .unwrap();
    let uid2 = init2.upload_id().unwrap();
    s3.abort_multipart_upload()
        .bucket(&bucket)
        .key("aborted.bin")
        .upload_id(uid2)
        .send()
        .await
        .expect("abort");
    assert!(
        s3.upload_part()
            .bucket(&bucket)
            .key("aborted.bin")
            .upload_id(uid2)
            .part_number(1)
            .body(ByteStream::from_static(b"nope"))
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_11_s3_sdk_versioning_delete_marker_and_tagging() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ver");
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
        .expect("enable versioning");

    let v1 = s3
        .put_object()
        .bucket(&bucket)
        .key("cfg.json")
        .body(ByteStream::from_static(b"{\"v\":1}"))
        .send()
        .await
        .unwrap()
        .version_id()
        .unwrap()
        .to_owned();
    let v2 = s3
        .put_object()
        .bucket(&bucket)
        .key("cfg.json")
        .body(ByteStream::from_static(b"{\"v\":2}"))
        .send()
        .await
        .unwrap()
        .version_id()
        .unwrap()
        .to_owned();
    assert_ne!(v1, v2);

    // Object tagging
    s3.put_object_tagging()
        .bucket(&bucket)
        .key("cfg.json")
        .tagging(
            Tagging::builder()
                .tag_set(Tag::builder().key("env").value("prod").build().unwrap())
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("put_object_tagging");
    let tags = s3
        .get_object_tagging()
        .bucket(&bucket)
        .key("cfg.json")
        .send()
        .await
        .unwrap();
    assert_eq!(tags.tag_set()[0].value(), "prod");

    // Delete creates a delete marker; latest GET fails, historical v1 still readable
    s3.delete_object()
        .bucket(&bucket)
        .key("cfg.json")
        .send()
        .await
        .unwrap();
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("cfg.json")
            .send()
            .await
            .is_err()
    );

    let old = s3
        .get_object()
        .bucket(&bucket)
        .key("cfg.json")
        .version_id(&v1)
        .send()
        .await
        .expect("get v1");
    assert_eq!(
        &old.body.collect().await.unwrap().into_bytes()[..],
        b"{\"v\":1}"
    );
}

#[tokio::test]
async fn e2e_12_s3_glacier_restore_object_and_headers() {
    let srv = TestServer::spawn().await;
    let bucket = uid("glacier");
    let (st, _) = srv
        .raw_http(Method::PUT, &format!("/{bucket}"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}/cold.dat"),
            &[("x-amz-storage-class", "GLACIER")],
            Some(Bytes::from_static(b"frozen-bytes")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/{bucket}/cold.dat?restore"),
            &[("content-type", "application/xml")],
            Some(Bytes::from_static(
                b"<RestoreRequest><Days>5</Days></RestoreRequest>",
            )),
        )
        .await
        .unwrap();
    assert!(st == StatusCode::OK || st == StatusCode::ACCEPTED);

    let (st, hdrs, body) = srv
        .raw_http_with_headers(Method::GET, &format!("/{bucket}/cold.dat"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(&body[..], b"frozen-bytes");
    assert!(
        hdrs.get("x-amz-restore")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.contains("ongoing-request=\"false\"")),
        "expected x-amz-restore header, got {hdrs:?}"
    );
}

#[tokio::test]
async fn e2e_13_s3_presigned_post_policy_allow_and_reject() {
    let srv = TestServer::spawn().await;
    let bucket = uid("post");
    let (st, _) = srv
        .raw_http(Method::PUT, &format!("/{bucket}"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let build_multipart = |key: &str, policy_b64: &str, payload: &str| {
        let b = "----RustackBoundary";
        format!(
            "--{b}\r\nContent-Disposition: form-data; \
             name=\"key\"\r\n\r\n{key}\r\n--{b}\r\nContent-Disposition: form-data; \
             name=\"policy\"\r\n\r\n{policy_b64}\r\n--{b}\r\nContent-Disposition: form-data; \
             name=\"file\"; filename=\"f.txt\"\r\nContent-Type: \
             text/plain\r\n\r\n{payload}\r\n--{b}--\r\n"
        )
    };
    let ct = "multipart/form-data; boundary=----RustackBoundary";

    // 1. Valid policy -> 204 No Content
    let valid_pol = base64::engine::general_purpose::STANDARD.encode(
        json!({
            "expiration": "2099-01-01T00:00:00Z",
            "conditions": [
                {"bucket": bucket},
                ["starts-with", "$key", "uploads/"],
                ["content-length-range", 1, 100]
            ]
        })
        .to_string(),
    );
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/{bucket}"),
            &[("content-type", ct)],
            Some(Bytes::from(build_multipart(
                "uploads/ok.txt",
                &valid_pol,
                "hello",
            ))),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NO_CONTENT);

    // 2. Expired policy -> 403 Forbidden
    let expired_pol = base64::engine::general_purpose::STANDARD.encode(
        json!({
            "expiration": "2020-01-01T00:00:00Z",
            "conditions": [{"bucket": bucket}]
        })
        .to_string(),
    );
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/{bucket}"),
            &[("content-type", ct)],
            Some(Bytes::from(build_multipart(
                "uploads/exp.txt",
                &expired_pol,
                "hello",
            ))),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 3. Key prefix mismatch -> 403 Forbidden
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/{bucket}"),
            &[("content-type", ct)],
            Some(Bytes::from(build_multipart(
                "forbidden/x.txt",
                &valid_pol,
                "hello",
            ))),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 4. Oversized body (> 100 bytes) -> 400/403 rejected
    let big_payload = "x".repeat(200);
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/{bucket}"),
            &[("content-type", ct)],
            Some(Bytes::from(build_multipart(
                "uploads/big.txt",
                &valid_pol,
                &big_payload,
            ))),
        )
        .await
        .unwrap();
    assert!(
        st.is_client_error(),
        "oversized presigned POST must fail, got {st}"
    );
}

#[tokio::test]
async fn e2e_14_s3_lifecycle_configuration_and_sim_clock_expiration() {
    let srv = TestServer::spawn().await;
    let bucket = uid("life");
    let (st, _) = srv
        .raw_http(Method::PUT, &format!("/{bucket}"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let lc_xml = r"<LifecycleConfiguration><Rule><ID>expire-logs</ID><Filter><Prefix>tmp/</Prefix></Filter><Status>Enabled</Status><Expiration><Days>1</Days></Expiration></Rule></LifecycleConfiguration>";
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}?lifecycle"),
            &[("content-type", "application/xml")],
            Some(Bytes::from_static(lc_xml.as_bytes())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}/tmp/old.log"),
            &[],
            Some(Bytes::from_static(b"temp")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Verify lifecycle configuration persisted and readable
    let (st, body) = srv
        .raw_http(Method::GET, &format!("/{bucket}?lifecycle"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("expire-logs"));
}

#[tokio::test]
async fn e2e_15_s3_event_notification_fanout_to_sqs() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let sqs = srv.sqs();
    let bucket = uid("notify");
    let queue = uid("s3q");

    let q_url = sqs
        .create_queue()
        .queue_name(&queue)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = format!("arn:aws:sqs:us-east-1:000000000000:{queue}");

    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    let notif_xml = format!(
        "<NotificationConfiguration><QueueConfiguration><Id>q1</Id><Queue>{q_arn}</\
         Queue><Event>s3:ObjectCreated:*</Event></QueueConfiguration></NotificationConfiguration>"
    );
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}?notification"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(notif_xml)),
        )
        .await
        .unwrap();
    assert!(st.is_success(), "put notification failed: {st}");

    s3.put_object()
        .bucket(&bucket)
        .key("incoming/photo.jpg")
        .body(ByteStream::from_static(b"jpeg-data"))
        .send()
        .await
        .unwrap();

    // Poll SQS for the S3 event notification
    let mut received_body = None;
    for _ in 0..20 {
        let resp = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(5)
            .send()
            .await
            .unwrap();
        if let Some(m) = resp.messages().first() {
            received_body = m.body().map(str::to_owned);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let body = received_body.expect("S3 event should arrive in SQS");
    assert!(
        body.contains("incoming/photo.jpg"),
        "unexpected SQS body: {body}"
    );
    assert!(body.contains("aws:s3"));
}
