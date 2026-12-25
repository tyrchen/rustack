//! Suite 06: S3 Conditional Headers, Ranges & Overrides (`e2e_610` – `e2e_630`, 21 tests).

use aws_sdk_s3::{
    primitives::{ByteStream, DateTime},
    types::{CompletedMultipartUpload, CompletedPart, ObjectAttributes},
};
use bytes::Bytes;
use http::{Method, StatusCode};

use crate::harness::{TestServer, uid};

async fn create_bucket_and_obj(
    s3: &aws_sdk_s3::Client,
    bucket: &str,
    key: &str,
    body: &[u8],
) -> String {
    s3.create_bucket().bucket(bucket).send().await.unwrap();
    let put = s3
        .put_object()
        .bucket(bucket)
        .key(key)
        .body(ByteStream::from(body.to_vec()))
        .send()
        .await
        .unwrap();
    put.e_tag().expect("etag").to_owned()
}

#[tokio::test]
async fn e2e_610_s3_get_if_match_matching_and_mismatch_412() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cond-im");
    let etag = create_bucket_and_obj(&s3, &bucket, "doc.txt", b"hello-etag").await;

    let (st_ok, body) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/doc.txt"),
            &[("if-match", &etag)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(body.as_ref(), b"hello-etag");

    let (st_fail, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/doc.txt"),
            &[("if-match", "\"00000000000000000000000000000000\"")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_fail, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn e2e_611_s3_get_if_none_match_matching_304_and_mismatch_200() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cond-inm");
    let etag = create_bucket_and_obj(&s3, &bucket, "doc.txt", b"payload").await;

    let (st_304, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/doc.txt"),
            &[("if-none-match", &etag)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_304, StatusCode::NOT_MODIFIED);

    let (st_star, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/doc.txt"),
            &[("if-none-match", "*")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_star, StatusCode::NOT_MODIFIED);

    let (st_200, body) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/doc.txt"),
            &[("if-none-match", "\"different\"")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_200, StatusCode::OK);
    assert_eq!(body.as_ref(), b"payload");
}

#[tokio::test]
async fn e2e_612_s3_get_if_modified_since_past_200_future_304() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cond-ims");
    create_bucket_and_obj(&s3, &bucket, "f.txt", b"time-check").await;

    let (st_200, body) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/f.txt"),
            &[("if-modified-since", "Mon, 01 Jan 2001 00:00:00 GMT")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_200, StatusCode::OK);
    assert_eq!(body.as_ref(), b"time-check");

    let (st_304, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/f.txt"),
            &[("if-modified-since", "Thu, 01 Jan 2099 00:00:00 GMT")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_304, StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn e2e_613_s3_get_if_unmodified_since_future_200_past_412() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cond-ius");
    create_bucket_and_obj(&s3, &bucket, "f.txt", b"unmod").await;

    let (st_200, body) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/f.txt"),
            &[("if-unmodified-since", "Thu, 01 Jan 2099 00:00:00 GMT")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_200, StatusCode::OK);
    assert_eq!(body.as_ref(), b"unmod");

    let (st_412, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/f.txt"),
            &[("if-unmodified-since", "Mon, 01 Jan 2001 00:00:00 GMT")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_412, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn e2e_614_s3_head_conditional_if_match_and_if_none_match() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cond-head-et");
    let etag = create_bucket_and_obj(&s3, &bucket, "h.txt", b"head-body").await;

    let (st_ok, _) = srv
        .raw_http(
            Method::HEAD,
            &format!("/{bucket}/h.txt"),
            &[("if-match", &etag)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);

    let (st_412, _) = srv
        .raw_http(
            Method::HEAD,
            &format!("/{bucket}/h.txt"),
            &[("if-match", "\"wrong\"")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_412, StatusCode::PRECONDITION_FAILED);

    let (st_304, _) = srv
        .raw_http(
            Method::HEAD,
            &format!("/{bucket}/h.txt"),
            &[("if-none-match", &etag)],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_304, StatusCode::NOT_MODIFIED);

    let (st_200, _) = srv
        .raw_http(
            Method::HEAD,
            &format!("/{bucket}/h.txt"),
            &[("if-none-match", "\"other\"")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_200, StatusCode::OK);
}

#[tokio::test]
async fn e2e_615_s3_head_conditional_if_modified_and_unmodified_since() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cond-head-dt");
    create_bucket_and_obj(&s3, &bucket, "h.txt", b"dates").await;

    let (st_ims_200, _) = srv
        .raw_http(
            Method::HEAD,
            &format!("/{bucket}/h.txt"),
            &[("if-modified-since", "Mon, 01 Jan 2001 00:00:00 GMT")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ims_200, StatusCode::OK);

    let (st_ims_304, _) = srv
        .raw_http(
            Method::HEAD,
            &format!("/{bucket}/h.txt"),
            &[("if-modified-since", "Thu, 01 Jan 2099 00:00:00 GMT")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ims_304, StatusCode::NOT_MODIFIED);

    let (st_ius_200, _) = srv
        .raw_http(
            Method::HEAD,
            &format!("/{bucket}/h.txt"),
            &[("if-unmodified-since", "Thu, 01 Jan 2099 00:00:00 GMT")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ius_200, StatusCode::OK);

    let (st_ius_412, _) = srv
        .raw_http(
            Method::HEAD,
            &format!("/{bucket}/h.txt"),
            &[("if-unmodified-since", "Mon, 01 Jan 2001 00:00:00 GMT")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ius_412, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn e2e_616_s3_conditional_precedence_if_match_beats_if_unmodified_since() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cond-prec");
    let etag = create_bucket_and_obj(&s3, &bucket, "p.txt", b"prec").await;

    // Matching If-Match takes precedence over past If-Unmodified-Since -> 200
    let (st1, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/p.txt"),
            &[
                ("if-match", &etag),
                ("if-unmodified-since", "Mon, 01 Jan 2001 00:00:00 GMT"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);

    // Non-matching If-None-Match takes precedence over future If-Modified-Since -> 200
    let (st2, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/p.txt"),
            &[
                ("if-none-match", "\"other\""),
                ("if-modified-since", "Tue, 01 Jan 2099 00:00:00 GMT"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::OK);
}

#[tokio::test]
async fn e2e_617_s3_put_if_none_match_star_create_only_cas() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("put-inm");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    // First conditional create succeeds
    let (st1, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}/lock.txt"),
            &[("if-none-match", "*")],
            Some(Bytes::from_static(b"v1")),
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);

    // Second conditional create fails with 412 and preserves v1
    let (st2, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}/lock.txt"),
            &[("if-none-match", "*")],
            Some(Bytes::from_static(b"v2")),
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::PRECONDITION_FAILED);

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key("lock.txt")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(got.as_ref(), b"v1");
}

#[tokio::test]
async fn e2e_618_s3_put_if_match_optimistic_cas_and_stale_etag_412() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("put-im");
    let etag1 = create_bucket_and_obj(&s3, &bucket, "cas.txt", b"gen1").await;

    // Matching If-Match succeeds
    let (st_ok, hdrs, _) = srv
        .raw_http_with_headers(
            Method::PUT,
            &format!("/{bucket}/cas.txt"),
            &[("if-match", &etag1)],
            Some(Bytes::from_static(b"gen2")),
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
    let etag2 = hdrs.get("etag").unwrap().to_str().unwrap().to_owned();
    assert_ne!(etag1, etag2);

    // Replaying stale etag1 fails with 412
    let (st_stale, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}/cas.txt"),
            &[("if-match", &etag1)],
            Some(Bytes::from_static(b"gen3")),
        )
        .await
        .unwrap();
    assert_eq!(st_stale, StatusCode::PRECONDITION_FAILED);

    // If-Match on nonexistent key fails with 404/412
    let (st_missing, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}/does-not-exist.txt"),
            &[("if-match", &etag2)],
            Some(Bytes::from_static(b"nope")),
        )
        .await
        .unwrap();
    assert!(
        st_missing == StatusCode::NOT_FOUND || st_missing == StatusCode::PRECONDITION_FAILED,
        "expected 404 or 412, got {st_missing}"
    );
}

#[tokio::test]
async fn e2e_619_s3_copy_source_if_match_pass_and_412() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cp-im");
    let etag = create_bucket_and_obj(&s3, &bucket, "src.txt", b"copy-me").await;

    s3.copy_object()
        .bucket(&bucket)
        .key("dst-ok.txt")
        .copy_source(format!("{bucket}/src.txt"))
        .copy_source_if_match(&etag)
        .send()
        .await
        .expect("copy with matching source etag");

    let err = s3
        .copy_object()
        .bucket(&bucket)
        .key("dst-fail.txt")
        .copy_source(format!("{bucket}/src.txt"))
        .copy_source_if_match("\"wrong-etag\"")
        .send()
        .await
        .expect_err("copy with mismatched source etag must fail");
    assert!(
        format!("{err:?}").contains("PreconditionFailed") || format!("{err:?}").contains("412"),
        "unexpected err: {err:?}"
    );
}

#[tokio::test]
async fn e2e_620_s3_copy_source_if_none_match_pass_and_412() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cp-inm");
    let etag = create_bucket_and_obj(&s3, &bucket, "src.txt", b"copy-inm").await;

    s3.copy_object()
        .bucket(&bucket)
        .key("dst-ok.txt")
        .copy_source(format!("{bucket}/src.txt"))
        .copy_source_if_none_match("\"other-etag\"")
        .send()
        .await
        .expect("copy with non-matching source etag");

    let err = s3
        .copy_object()
        .bucket(&bucket)
        .key("dst-fail.txt")
        .copy_source(format!("{bucket}/src.txt"))
        .copy_source_if_none_match(&etag)
        .send()
        .await
        .expect_err("copy with matching if-none-match must fail");
    assert!(
        format!("{err:?}").contains("PreconditionFailed") || format!("{err:?}").contains("412"),
        "unexpected err: {err:?}"
    );
}

#[tokio::test]
async fn e2e_621_s3_copy_source_if_modified_and_unmodified_since() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cp-dt");
    create_bucket_and_obj(&s3, &bucket, "src.txt", b"copy-dates").await;

    let past = DateTime::from_secs(978_307_200); // 2001-01-01
    let future = DateTime::from_secs(4_070_908_800); // 2099-01-01

    s3.copy_object()
        .bucket(&bucket)
        .key("dst1.txt")
        .copy_source(format!("{bucket}/src.txt"))
        .copy_source_if_modified_since(past)
        .send()
        .await
        .expect("modified since past succeeds");

    assert!(
        s3.copy_object()
            .bucket(&bucket)
            .key("dst2.txt")
            .copy_source(format!("{bucket}/src.txt"))
            .copy_source_if_modified_since(future)
            .send()
            .await
            .is_err()
    );

    s3.copy_object()
        .bucket(&bucket)
        .key("dst3.txt")
        .copy_source(format!("{bucket}/src.txt"))
        .copy_source_if_unmodified_since(future)
        .send()
        .await
        .expect("unmodified since future succeeds");

    assert!(
        s3.copy_object()
            .bucket(&bucket)
            .key("dst4.txt")
            .copy_source(format!("{bucket}/src.txt"))
            .copy_source_if_unmodified_since(past)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_622_s3_range_prefix_and_middle_slices() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("rng-mid");
    let data = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    create_bucket_and_obj(&s3, &bucket, "data.bin", data).await;

    let (st1, h1, b1) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/{bucket}/data.bin"),
            &[("range", "bytes=0-9")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::PARTIAL_CONTENT);
    assert_eq!(b1.as_ref(), b"0123456789");
    assert_eq!(
        h1.get("content-range").unwrap().to_str().unwrap(),
        format!("bytes 0-9/{}", data.len())
    );

    let (st2, h2, b2) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/{bucket}/data.bin"),
            &[("range", "bytes=10-19")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::PARTIAL_CONTENT);
    assert_eq!(b2.as_ref(), b"ABCDEFGHIJ");
    assert_eq!(
        h2.get("content-range").unwrap().to_str().unwrap(),
        format!("bytes 10-19/{}", data.len())
    );
}

#[tokio::test]
async fn e2e_623_s3_range_suffix_and_open_ended() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("rng-suf");
    let data = b"abcdefghijklmnopqrstuvwxyz";
    create_bucket_and_obj(&s3, &bucket, "alpha.txt", data).await;

    // Suffix range: last 6 bytes
    let (st1, h1, b1) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/{bucket}/alpha.txt"),
            &[("range", "bytes=-6")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::PARTIAL_CONTENT);
    assert_eq!(b1.as_ref(), b"uvwxyz");
    assert_eq!(
        h1.get("content-range").unwrap().to_str().unwrap(),
        "bytes 20-25/26"
    );

    // Open-ended range: from 20 to end
    let (st2, h2, b2) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/{bucket}/alpha.txt"),
            &[("range", "bytes=20-")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::PARTIAL_CONTENT);
    assert_eq!(b2.as_ref(), b"uvwxyz");
    assert_eq!(
        h2.get("content-range").unwrap().to_str().unwrap(),
        "bytes 20-25/26"
    );
}

#[tokio::test]
async fn e2e_624_s3_range_single_byte_first_and_last() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("rng-one");
    create_bucket_and_obj(&s3, &bucket, "one.txt", b"ABCDE").await;

    let (st_first, h_first, b_first) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/{bucket}/one.txt"),
            &[("range", "bytes=0-0")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_first, StatusCode::PARTIAL_CONTENT);
    assert_eq!(b_first.as_ref(), b"A");
    assert_eq!(
        h_first.get("content-range").unwrap().to_str().unwrap(),
        "bytes 0-0/5"
    );

    let (st_last, h_last, b_last) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/{bucket}/one.txt"),
            &[("range", "bytes=4-4")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_last, StatusCode::PARTIAL_CONTENT);
    assert_eq!(b_last.as_ref(), b"E");
    assert_eq!(
        h_last.get("content-range").unwrap().to_str().unwrap(),
        "bytes 4-4/5"
    );
}

#[tokio::test]
async fn e2e_625_s3_range_clamped_end_exceeding_size() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("rng-clamp");
    create_bucket_and_obj(&s3, &bucket, "c.txt", b"0123456789").await;

    let (st, hdrs, body) = srv
        .raw_http_with_headers(
            Method::GET,
            &format!("/{bucket}/c.txt"),
            &[("range", "bytes=7-9999")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body.as_ref(), b"789");
    assert_eq!(
        hdrs.get("content-range").unwrap().to_str().unwrap(),
        "bytes 7-9/10"
    );
}

#[tokio::test]
async fn e2e_626_s3_range_out_of_bounds_returns_416() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("rng-416");
    create_bucket_and_obj(&s3, &bucket, "small.txt", b"0123456789").await;

    let (st, body) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/small.txt"),
            &[("range", "bytes=50-100")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::RANGE_NOT_SATISFIABLE);
    assert!(String::from_utf8_lossy(&body).contains("InvalidRange"));
}

#[tokio::test]
async fn e2e_627_s3_range_empty_object_returns_416() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("rng-empty");
    create_bucket_and_obj(&s3, &bucket, "empty.bin", b"").await;

    let (st, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/empty.bin"),
            &[("range", "bytes=0-0")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::RANGE_NOT_SATISFIABLE);
}

#[tokio::test]
async fn e2e_628_s3_response_override_content_type_and_disposition() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("resp-ov1");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("report.bin")
        .content_type("application/octet-stream")
        .body(ByteStream::from_static(b"csv,data"))
        .send()
        .await
        .unwrap();

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key("report.bin")
        .response_content_type("text/csv")
        .response_content_disposition("attachment; filename=\"report.csv\"")
        .send()
        .await
        .expect("get with overrides");
    assert_eq!(got.content_type(), Some("text/csv"));
    assert_eq!(
        got.content_disposition(),
        Some("attachment; filename=\"report.csv\"")
    );
}

#[tokio::test]
async fn e2e_629_s3_response_override_cache_control_encoding_language_expires() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("resp-ov2");
    create_bucket_and_obj(&s3, &bucket, "asset.txt", b"asset").await;

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key("asset.txt")
        .response_cache_control("public, max-age=3600")
        .response_content_encoding("gzip")
        .response_content_language("en-US")
        .send()
        .await
        .expect("get with cache/encoding/lang overrides");
    assert_eq!(got.cache_control(), Some("public, max-age=3600"));
    assert_eq!(got.content_encoding(), Some("gzip"));
    assert_eq!(got.content_language(), Some("en-US"));
}

#[tokio::test]
async fn e2e_630_s3_get_object_attributes_and_multipart_parts_count() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-attrs");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let create = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("big.bin")
        .send()
        .await
        .unwrap();
    let upload_id = create.upload_id().unwrap().to_owned();

    // Two parts (first >= 5 MiB per S3 multipart rule)
    let p1_bytes = vec![b'A'; 5 * 1024 * 1024];
    let p2_bytes = b"tail-part-2".to_vec();

    let u1 = s3
        .upload_part()
        .bucket(&bucket)
        .key("big.bin")
        .upload_id(&upload_id)
        .part_number(1)
        .body(ByteStream::from(p1_bytes))
        .send()
        .await
        .unwrap();
    let u2 = s3
        .upload_part()
        .bucket(&bucket)
        .key("big.bin")
        .upload_id(&upload_id)
        .part_number(2)
        .body(ByteStream::from(p2_bytes))
        .send()
        .await
        .unwrap();

    let done = s3
        .complete_multipart_upload()
        .bucket(&bucket)
        .key("big.bin")
        .upload_id(&upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(
                    CompletedPart::builder()
                        .part_number(1)
                        .e_tag(u1.e_tag().unwrap())
                        .build(),
                )
                .parts(
                    CompletedPart::builder()
                        .part_number(2)
                        .e_tag(u2.e_tag().unwrap())
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();
    assert!(done.e_tag().unwrap().contains("-2"));

    // GetObjectAttributes reports ObjectSize, ETag, and ObjectParts total_parts_count
    let attrs = s3
        .get_object_attributes()
        .bucket(&bucket)
        .key("big.bin")
        .object_attributes(ObjectAttributes::Etag)
        .object_attributes(ObjectAttributes::ObjectSize)
        .object_attributes(ObjectAttributes::ObjectParts)
        .send()
        .await
        .expect("get_object_attributes");
    assert_eq!(attrs.object_size(), Some(5 * 1024 * 1024 + 11));
    assert_eq!(attrs.object_parts().unwrap().total_parts_count(), Some(2));

    // HeadObject with part_number=1 reports parts_count=2
    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("big.bin")
        .part_number(1)
        .send()
        .await
        .expect("head with part_number");
    assert_eq!(head.parts_count(), Some(2));
}
