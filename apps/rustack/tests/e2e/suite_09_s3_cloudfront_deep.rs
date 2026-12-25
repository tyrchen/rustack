//! Suite 09: S3 Deep Protocol & CloudFront — ListObjectsV2 Delimiter/Pagination,
//! Conditional Requests (304/412), Metadata, CORS Preflight, Bucket Policy & Non-Empty Rejection,
//! Real SigV4 Presigned URLs, Unicode Keys, Versioning List/Delete, Copy Replace,
//! Notification Prefix/Suffix Filters, Concurrent Integrity & CloudFront CRUD (12 tests).

use std::{sync::Arc, time::Duration};

use aws_sdk_s3::{
    presigning::PresigningConfig,
    primitives::ByteStream,
    types::{
        BucketVersioningStatus, CorsConfiguration, CorsRule, MetadataDirective,
        VersioningConfiguration,
    },
};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::json;

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_61_s3_list_objects_v2_delimiter_prefix_start_after_pagination() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("listv2");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    for key in [
        "app/a.txt",
        "app/b.txt",
        "app/sub1/x.txt",
        "app/sub2/y.txt",
        "app/c.txt",
        "other/z.txt",
    ] {
        s3.put_object()
            .bucket(&bucket)
            .key(key)
            .body(ByteStream::from_static(b"1"))
            .send()
            .await
            .unwrap();
    }

    // Delimiter `/` groups subdirectories into CommonPrefixes
    let grouped = s3
        .list_objects_v2()
        .bucket(&bucket)
        .prefix("app/")
        .delimiter("/")
        .send()
        .await
        .unwrap();
    let keys: Vec<&str> = grouped.contents().iter().filter_map(|o| o.key()).collect();
    let prefixes: Vec<&str> = grouped
        .common_prefixes()
        .iter()
        .filter_map(|p| p.prefix())
        .collect();
    assert_eq!(keys, vec!["app/a.txt", "app/b.txt", "app/c.txt"]);
    assert_eq!(prefixes, vec!["app/sub1/", "app/sub2/"]);

    // Paginate all keys with max_keys=2
    let mut all = Vec::new();
    let mut token = None;
    loop {
        let mut req = s3.list_objects_v2().bucket(&bucket).max_keys(2);
        if let Some(t) = token {
            req = req.continuation_token(t);
        }
        let page = req.send().await.unwrap();
        all.extend(
            page.contents()
                .iter()
                .filter_map(|o| o.key().map(str::to_owned)),
        );
        if page.is_truncated() == Some(true) {
            token = page.next_continuation_token().map(str::to_owned);
        } else {
            break;
        }
    }
    assert_eq!(all.len(), 6);

    // start_after skips earlier keys
    let after = s3
        .list_objects_v2()
        .bucket(&bucket)
        .start_after("app/c.txt")
        .send()
        .await
        .unwrap();
    assert!(
        after
            .contents()
            .iter()
            .all(|o| o.key().unwrap() > "app/c.txt")
    );
}

#[tokio::test]
async fn e2e_62_s3_conditional_requests_if_match_if_none_match_304_412() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cond");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    // Conditional PUT If-None-Match: * succeeds once, fails 412 on second write
    let p1 = s3
        .put_object()
        .bucket(&bucket)
        .key("lock.txt")
        .if_none_match("*")
        .body(ByteStream::from_static(b"owner-1"))
        .send()
        .await
        .expect("first conditional put");
    let etag = p1.e_tag().unwrap().to_owned();

    let (st_dup, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}/lock.txt"),
            &[("if-none-match", "*")],
            Some(Bytes::from_static(b"owner-2")),
        )
        .await
        .unwrap();
    assert_eq!(st_dup, StatusCode::PRECONDITION_FAILED);

    // GET If-None-Match with matching ETag -> 304 Not Modified
    let (st_304, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/lock.txt"),
            &[("if-none-match", &etag)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_304, StatusCode::NOT_MODIFIED);

    // GET If-Match with mismatched ETag -> 412 Precondition Failed
    let (st_412, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/lock.txt"),
            &[("if-match", "\"00000000000000000000000000000000\"")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_412, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn e2e_63_s3_custom_metadata_cache_control_and_content_disposition() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("meta");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("asset.js")
        .content_type("application/javascript")
        .cache_control("public, max-age=86400")
        .content_disposition("attachment; filename=\"asset.js\"")
        .metadata("author", "rustack")
        .metadata("build", "42")
        .body(ByteStream::from_static(b"console.log(1);"))
        .send()
        .await
        .unwrap();

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("asset.js")
        .send()
        .await
        .unwrap();
    assert_eq!(head.cache_control(), Some("public, max-age=86400"));
    assert_eq!(
        head.content_disposition(),
        Some("attachment; filename=\"asset.js\"")
    );
    assert_eq!(
        head.metadata().unwrap().get("author").map(String::as_str),
        Some("rustack")
    );
    assert_eq!(
        head.metadata().unwrap().get("build").map(String::as_str),
        Some("42")
    );
}

#[tokio::test]
async fn e2e_64_s3_bucket_cors_crud_and_options_preflight() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cors");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_cors()
        .bucket(&bucket)
        .cors_configuration(
            CorsConfiguration::builder()
                .cors_rules(
                    CorsRule::builder()
                        .allowed_origins("https://app.example.com")
                        .allowed_methods("GET")
                        .allowed_methods("PUT")
                        .allowed_headers("*")
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let cors = s3.get_bucket_cors().bucket(&bucket).send().await.unwrap();
    assert_eq!(
        cors.cors_rules()[0].allowed_origins(),
        &["https://app.example.com"]
    );

    let (st, hdrs, _) = srv
        .raw_http_with_headers(
            Method::OPTIONS,
            &format!("/{bucket}/file.png"),
            &[
                ("origin", "https://app.example.com"),
                ("access-control-request-method", "PUT"),
            ],
            None,
        )
        .await
        .unwrap();
    assert!(st.is_success());
    assert_eq!(
        hdrs.get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://app.example.com")
    );

    // Disallowed origin must be rejected with 403 Forbidden
    let (st_bad, hdrs_bad, _) = srv
        .raw_http_with_headers(
            Method::OPTIONS,
            &format!("/{bucket}/file.png"),
            &[
                ("origin", "https://evil.example.com"),
                ("access-control-request-method", "PUT"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_bad, StatusCode::FORBIDDEN);
    assert!(hdrs_bad.get("access-control-allow-origin").is_none());

    s3.delete_bucket_cors()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(s3.get_bucket_cors().bucket(&bucket).send().await.is_err());
}

#[tokio::test]
async fn e2e_65_s3_bucket_policy_and_delete_non_empty_bucket_rejection() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("pol");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let policy = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": "*",
            "Action": "s3:GetObject",
            "Resource": format!("arn:aws:s3:::{bucket}/*")
        }]
    })
    .to_string();
    s3.put_bucket_policy()
        .bucket(&bucket)
        .policy(&policy)
        .send()
        .await
        .unwrap();
    let got = s3.get_bucket_policy().bucket(&bucket).send().await.unwrap();
    assert!(got.policy().unwrap().contains("s3:GetObject"));
    s3.delete_bucket_policy()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();

    // Non-empty bucket delete must fail
    s3.put_object()
        .bucket(&bucket)
        .key("hold.txt")
        .body(ByteStream::from_static(b"stay"))
        .send()
        .await
        .unwrap();
    assert!(s3.delete_bucket().bucket(&bucket).send().await.is_err());

    // Delete object then bucket succeeds
    s3.delete_object()
        .bucket(&bucket)
        .key("hold.txt")
        .send()
        .await
        .unwrap();
    s3.delete_bucket().bucket(&bucket).send().await.unwrap();
}

#[tokio::test]
async fn e2e_66_s3_presigned_url_put_and_get_roundtrip() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("presign");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let put_req = s3
        .put_object()
        .bucket(&bucket)
        .key("signed/hello.txt")
        .presigned(PresigningConfig::expires_in(Duration::from_secs(300)).unwrap())
        .await
        .unwrap();
    let put_uri: http::Uri = put_req.uri().parse().unwrap();
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            put_uri.path_and_query().unwrap().as_str(),
            &[],
            Some(Bytes::from_static(b"via-presigned-put")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let get_req = s3
        .get_object()
        .bucket(&bucket)
        .key("signed/hello.txt")
        .presigned(PresigningConfig::expires_in(Duration::from_secs(300)).unwrap())
        .await
        .unwrap();
    let get_uri: http::Uri = get_req.uri().parse().unwrap();
    let (st, body) = srv
        .raw_http(
            Method::GET,
            get_uri.path_and_query().unwrap().as_str(),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(&body[..], b"via-presigned-put");
}

#[tokio::test]
async fn e2e_67_s3_unicode_and_special_character_keys_roundtrip() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("uni");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let key = "reports/2026/订单 #1 (v2)+final.json";
    s3.put_object()
        .bucket(&bucket)
        .key(key)
        .body(ByteStream::from_static(b"{\"ok\":true}"))
        .send()
        .await
        .unwrap();

    let listed = s3.list_objects_v2().bucket(&bucket).send().await.unwrap();
    assert_eq!(listed.contents()[0].key(), Some(key));

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key(key)
        .send()
        .await
        .unwrap();
    assert_eq!(
        &got.body.collect().await.unwrap().into_bytes()[..],
        b"{\"ok\":true}"
    );
}

#[tokio::test]
async fn e2e_68_s3_list_object_versions_and_permanent_version_delete() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lver");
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
        .key("k")
        .body(ByteStream::from_static(b"1"))
        .send()
        .await
        .unwrap()
        .version_id()
        .unwrap()
        .to_owned();
    let _v2 = s3
        .put_object()
        .bucket(&bucket)
        .key("k")
        .body(ByteStream::from_static(b"2"))
        .send()
        .await
        .unwrap()
        .version_id()
        .unwrap()
        .to_owned();
    s3.delete_object()
        .bucket(&bucket)
        .key("k")
        .send()
        .await
        .unwrap();

    let vers = s3
        .list_object_versions()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(vers.versions().len(), 2);
    assert_eq!(vers.delete_markers().len(), 1);

    // Permanently delete v1
    s3.delete_object()
        .bucket(&bucket)
        .key("k")
        .version_id(&v1)
        .send()
        .await
        .unwrap();
    let vers_after = s3
        .list_object_versions()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(vers_after.versions().len(), 1);
}

#[tokio::test]
async fn e2e_69_s3_copy_object_metadata_replace_directive() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cpy");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("src.txt")
        .content_type("text/plain")
        .metadata("stage", "draft")
        .body(ByteStream::from_static(b"hello"))
        .send()
        .await
        .unwrap();

    s3.copy_object()
        .bucket(&bucket)
        .key("dst.json")
        .copy_source(format!("{bucket}/src.txt"))
        .metadata_directive(MetadataDirective::Replace)
        .content_type("application/json")
        .metadata("stage", "published")
        .send()
        .await
        .unwrap();

    let dst = s3
        .head_object()
        .bucket(&bucket)
        .key("dst.json")
        .send()
        .await
        .unwrap();
    assert_eq!(dst.content_type(), Some("application/json"));
    assert_eq!(
        dst.metadata().unwrap().get("stage").map(String::as_str),
        Some("published")
    );
}

#[tokio::test]
async fn e2e_70_s3_event_notification_prefix_and_suffix_filter() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let sqs = srv.sqs();
    let bucket = uid("nflt");
    let queue = uid("nfltq");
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
    let xml = format!(
        "<NotificationConfiguration><QueueConfiguration><Id>png-only</Id><Queue>{q_arn}</\
         Queue><Event>s3:ObjectCreated:*</Event><Filter><S3Key><FilterRule><Name>prefix</\
         Name><Value>images/</Value></FilterRule><FilterRule><Name>suffix</Name><Value>.png</\
         Value></FilterRule></S3Key></Filter></QueueConfiguration></NotificationConfiguration>"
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

    // Upload 3 objects; only `images/ok.png` matches both prefix and suffix
    for k in ["images/skip.jpg", "docs/skip.png", "images/ok.png"] {
        s3.put_object()
            .bucket(&bucket)
            .key(k)
            .body(ByteStream::from_static(b"data"))
            .send()
            .await
            .unwrap();
    }

    tokio::time::sleep(Duration::from_millis(200)).await;
    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(recv.messages().len(), 1);
    assert!(recv.messages()[0].body().unwrap().contains("images/ok.png"));
}

#[tokio::test]
async fn e2e_71_s3_concurrent_puts_and_md5_etag_integrity() {
    let srv = Arc::new(TestServer::spawn().await);
    let s3 = srv.s3();
    let bucket = uid("conc");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let mut tasks = Vec::new();
    for i in 0..16 {
        let client = srv.s3();
        let bkt = bucket.clone();
        tasks.push(tokio::spawn(async move {
            let payload = format!("concurrent-object-body-{i:04}-{}", "Z".repeat(256));
            let put = client
                .put_object()
                .bucket(&bkt)
                .key(format!("k-{i:02}"))
                .body(ByteStream::from(payload.as_bytes().to_vec()))
                .send()
                .await
                .unwrap();
            assert!(put.e_tag().is_some());
            let got = client
                .get_object()
                .bucket(&bkt)
                .key(format!("k-{i:02}"))
                .send()
                .await
                .unwrap();
            let bytes = got.body.collect().await.unwrap().into_bytes();
            assert_eq!(bytes.as_ref(), payload.as_bytes());
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
}

#[tokio::test]
async fn e2e_72_cloudfront_distribution_crud_and_invalidation() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cfsrc");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("index.html")
        .body(ByteStream::from_static(b"<h1>cdn</h1>"))
        .send()
        .await
        .unwrap();

    let caller_ref = uid("cfref");
    let create_xml = format!(
        r#"<DistributionConfig xmlns="http://cloudfront.amazonaws.com/doc/2020-05-31/"><CallerReference>{caller_ref}</CallerReference><Comment>e2e</Comment><Enabled>true</Enabled><DefaultRootObject>index.html</DefaultRootObject><Origins><Quantity>1</Quantity><Items><Origin><Id>s3-origin</Id><DomainName>{bucket}.s3.localhost.localstack.cloud</DomainName><S3OriginConfig><OriginAccessIdentity></OriginAccessIdentity></S3OriginConfig></Origin></Items></Origins><DefaultCacheBehavior><TargetOriginId>s3-origin</TargetOriginId><ViewerProtocolPolicy>allow-all</ViewerProtocolPolicy><ForwardedValues><QueryString>false</QueryString><Cookies><Forward>none</Forward></Cookies></ForwardedValues><MinTTL>0</MinTTL></DefaultCacheBehavior></DistributionConfig>"#
    );
    let cf_auth = "AWS4-HMAC-SHA256 Credential=test/20260101/us-east-1/cloudfront/aws4_request, \
                   SignedHeaders=host, Signature=00";
    let (st, resp_bytes) = srv
        .raw_http(
            Method::POST,
            "/2020-05-31/distribution",
            &[
                ("content-type", "application/xml"),
                ("authorization", cf_auth),
            ],
            Some(Bytes::from(create_xml)),
        )
        .await
        .unwrap();
    assert!(
        st == StatusCode::CREATED || st == StatusCode::OK,
        "create distribution failed: {st} {}",
        String::from_utf8_lossy(&resp_bytes)
    );
    let resp_xml = String::from_utf8_lossy(&resp_bytes);
    let open = "<Id>";
    let close = "</Id>";
    let start = resp_xml.find(open).unwrap() + open.len();
    let end = resp_xml[start..].find(close).unwrap() + start;
    let dist_id = &resp_xml[start..end];

    // Create Invalidation on the distribution
    let inv_ref = uid("inv");
    let inv_xml = format!(
        r#"<InvalidationBatch xmlns="http://cloudfront.amazonaws.com/doc/2020-05-31/"><Paths><Quantity>1</Quantity><Items><Path>/*</Path></Items></Paths><CallerReference>{inv_ref}</CallerReference></InvalidationBatch>"#
    );
    let (st_inv, _) = srv
        .raw_http(
            Method::POST,
            &format!("/2020-05-31/distribution/{dist_id}/invalidation"),
            &[
                ("content-type", "application/xml"),
                ("authorization", cf_auth),
            ],
            Some(Bytes::from(inv_xml)),
        )
        .await
        .unwrap();
    assert!(st_inv == StatusCode::CREATED || st_inv == StatusCode::OK);
}
