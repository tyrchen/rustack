//! Suite 15: S3 Advanced Storage Semantics, Streaming, Headers, Multipart Edge Cases,
//! Bucket Security Configs, Versioning Recovery & Presigned URLs (18 tests: e2e_127..e2e_144).

use std::time::Duration;

use aws_sdk_s3::{
    presigning::PresigningConfig,
    types::{
        BucketCannedAcl, BucketVersioningStatus, CompletedMultipartUpload, CompletedPart,
        IndexDocument, ObjectAttributes, PublicAccessBlockConfiguration, ServerSideEncryption,
        ServerSideEncryptionByDefault, ServerSideEncryptionConfiguration, ServerSideEncryptionRule,
        Tag, Tagging, VersioningConfiguration, WebsiteConfiguration,
    },
};
use bytes::Bytes;
use http::{Method, StatusCode};
use sha2::{Digest, Sha256};

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_127_s3_zero_byte_empty_object_crud_head_and_copy() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("empty");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("zero.bin")
        .body(Vec::<u8>::new().into())
        .send()
        .await
        .unwrap();

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("zero.bin")
        .send()
        .await
        .unwrap();
    assert_eq!(head.content_length(), Some(0));

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key("zero.bin")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert!(got.is_empty());

    s3.copy_object()
        .bucket(&bucket)
        .key("zero-copy.bin")
        .copy_source(format!("{bucket}/zero.bin"))
        .send()
        .await
        .unwrap();
    let head2 = s3
        .head_object()
        .bucket(&bucket)
        .key("zero-copy.bin")
        .send()
        .await
        .unwrap();
    assert_eq!(head2.content_length(), Some(0));
}

#[tokio::test]
async fn e2e_128_s3_large_2mib_binary_payload_sha256_integrity() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("big2m");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let payload: Vec<u8> = (0usize..(2 * 1024 * 1024))
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xFF) as u8)
        .collect();
    let expected_hash = Sha256::digest(&payload);

    s3.put_object()
        .bucket(&bucket)
        .key("blob.bin")
        .body(payload.into())
        .send()
        .await
        .unwrap();

    let downloaded = s3
        .get_object()
        .bucket(&bucket)
        .key("blob.bin")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(downloaded.len(), 2 * 1024 * 1024);
    assert_eq!(Sha256::digest(&downloaded), expected_hash);
}

#[tokio::test]
async fn e2e_129_s3_standard_http_content_headers_preserved() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("hdrs");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("doc.json")
        .content_type("application/json; charset=utf-8")
        .cache_control("public, max-age=3600")
        .content_disposition("attachment; filename=\"doc.json\"")
        .content_encoding("identity")
        .content_language("en-US")
        .body(b"{}".to_vec().into())
        .send()
        .await
        .unwrap();

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("doc.json")
        .send()
        .await
        .unwrap();
    assert_eq!(head.content_type(), Some("application/json; charset=utf-8"));
    assert_eq!(head.cache_control(), Some("public, max-age=3600"));
    assert_eq!(
        head.content_disposition(),
        Some("attachment; filename=\"doc.json\"")
    );
    assert_eq!(head.content_encoding(), Some("identity"));
    assert_eq!(head.content_language(), Some("en-US"));
}

#[tokio::test]
async fn e2e_130_s3_cross_bucket_copy_and_upload_part_copy() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let src_bkt = uid("cp-src");
    let dst_bkt = uid("cp-dst");
    s3.create_bucket().bucket(&src_bkt).send().await.unwrap();
    s3.create_bucket().bucket(&dst_bkt).send().await.unwrap();

    s3.put_object()
        .bucket(&src_bkt)
        .key("origin.txt")
        .body(b"0123456789ABCDEF".to_vec().into())
        .send()
        .await
        .unwrap();

    // Cross-bucket CopyObject
    s3.copy_object()
        .bucket(&dst_bkt)
        .key("cloned.txt")
        .copy_source(format!("{src_bkt}/origin.txt"))
        .send()
        .await
        .unwrap();

    // UploadPartCopy assembling a ranged slice from src object (single-part upload has no 5 MiB
    // min)
    let upload_id = s3
        .create_multipart_upload()
        .bucket(&dst_bkt)
        .key("sliced.txt")
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_owned();
    let p1 = s3
        .upload_part_copy()
        .bucket(&dst_bkt)
        .key("sliced.txt")
        .upload_id(&upload_id)
        .part_number(1)
        .copy_source(format!("{src_bkt}/origin.txt"))
        .copy_source_range("bytes=4-11")
        .send()
        .await
        .unwrap();
    s3.complete_multipart_upload()
        .bucket(&dst_bkt)
        .key("sliced.txt")
        .upload_id(&upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(
                    CompletedPart::builder()
                        .part_number(1)
                        .e_tag(p1.copy_part_result().unwrap().e_tag().unwrap())
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();

    let assembled = s3
        .get_object()
        .bucket(&dst_bkt)
        .key("sliced.txt")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(assembled.as_ref(), b"456789AB");
}

#[tokio::test]
async fn e2e_131_s3_list_multipart_uploads_and_list_parts() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("listmpu");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let u1 = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("a.bin")
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_owned();
    let _u2 = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("b.bin")
        .send()
        .await
        .unwrap();

    for p in 1..=3 {
        s3.upload_part()
            .bucket(&bucket)
            .key("a.bin")
            .upload_id(&u1)
            .part_number(p)
            .body(vec![b'x'; 16].into())
            .send()
            .await
            .unwrap();
    }

    let uploads = s3
        .list_multipart_uploads()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(uploads.uploads().len(), 2);

    let parts = s3
        .list_parts()
        .bucket(&bucket)
        .key("a.bin")
        .upload_id(&u1)
        .send()
        .await
        .unwrap();
    assert_eq!(parts.parts().len(), 3);
}

#[tokio::test]
async fn e2e_132_s3_multipart_out_of_order_upload_and_etag_mismatch_rejection() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mpu-ord");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let uid_mpu = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("ordered.txt")
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_owned();

    // Upload parts out of order: 3 (small final part), 1 (5 MiB), 2 (5 MiB)
    let five_mib = 5 * 1024 * 1024;
    let e3 = s3
        .upload_part()
        .bucket(&bucket)
        .key("ordered.txt")
        .upload_id(&uid_mpu)
        .part_number(3)
        .body(b"CCC".to_vec().into())
        .send()
        .await
        .unwrap()
        .e_tag()
        .unwrap()
        .to_owned();
    let e1 = s3
        .upload_part()
        .bucket(&bucket)
        .key("ordered.txt")
        .upload_id(&uid_mpu)
        .part_number(1)
        .body(vec![b'A'; five_mib].into())
        .send()
        .await
        .unwrap()
        .e_tag()
        .unwrap()
        .to_owned();
    let e2 = s3
        .upload_part()
        .bucket(&bucket)
        .key("ordered.txt")
        .upload_id(&uid_mpu)
        .part_number(2)
        .body(vec![b'B'; five_mib].into())
        .send()
        .await
        .unwrap()
        .e_tag()
        .unwrap()
        .to_owned();

    // Negative: wrong ETag must fail with InvalidPart
    let bad = s3
        .complete_multipart_upload()
        .bucket(&bucket)
        .key("ordered.txt")
        .upload_id(&uid_mpu)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(
                    CompletedPart::builder()
                        .part_number(1)
                        .e_tag("\"00000000000000000000000000000000\"")
                        .build(),
                )
                .build(),
        )
        .send()
        .await;
    assert!(bad.is_err());

    // Valid completion in ascending part number order produces [A*5M][B*5M]CCC
    s3.complete_multipart_upload()
        .bucket(&bucket)
        .key("ordered.txt")
        .upload_id(&uid_mpu)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(CompletedPart::builder().part_number(1).e_tag(e1).build())
                .parts(CompletedPart::builder().part_number(2).e_tag(e2).build())
                .parts(CompletedPart::builder().part_number(3).e_tag(e3).build())
                .build(),
        )
        .send()
        .await
        .unwrap();

    let data = s3
        .get_object()
        .bucket(&bucket)
        .key("ordered.txt")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(data.len(), five_mib * 2 + 3);
    assert_eq!(data[0], b'A');
    assert_eq!(data[five_mib], b'B');
    assert_eq!(&data[five_mib * 2..], b"CCC");
}

#[tokio::test]
async fn e2e_133_s3_range_reads_head_suffix_and_416_out_of_bounds() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("range");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("alpha.txt")
        .body(b"abcdefghijklmnopqrstuvwxyz".to_vec().into())
        .send()
        .await
        .unwrap();

    let first = s3
        .get_object()
        .bucket(&bucket)
        .key("alpha.txt")
        .range("bytes=0-4")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(first.as_ref(), b"abcde");

    let suffix = s3
        .get_object()
        .bucket(&bucket)
        .key("alpha.txt")
        .range("bytes=-4")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(suffix.as_ref(), b"wxyz");

    let (st_oob, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{bucket}/alpha.txt"),
            &[("range", "bytes=9999-10000")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_oob, StatusCode::RANGE_NOT_SATISFIABLE);
}

#[tokio::test]
async fn e2e_134_s3_list_objects_v2_start_after_and_max_keys_one() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("startafter");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    for k in ["a", "b", "c", "d", "e"] {
        s3.put_object()
            .bucket(&bucket)
            .key(k)
            .body(b"1".to_vec().into())
            .send()
            .await
            .unwrap();
    }

    let p1 = s3
        .list_objects_v2()
        .bucket(&bucket)
        .start_after("b")
        .max_keys(1)
        .fetch_owner(true)
        .send()
        .await
        .unwrap();
    assert_eq!(p1.contents().len(), 1);
    assert_eq!(p1.contents()[0].key(), Some("c"));
    assert_eq!(p1.is_truncated(), Some(true));
    assert!(p1.contents()[0].owner().is_some());

    let p2 = s3
        .list_objects_v2()
        .bucket(&bucket)
        .continuation_token(p1.next_continuation_token().unwrap())
        .max_keys(10)
        .send()
        .await
        .unwrap();
    let rest: Vec<&str> = p2.contents().iter().filter_map(|o| o.key()).collect();
    assert_eq!(rest, vec!["d", "e"]);
}

#[tokio::test]
async fn e2e_135_s3_bucket_tagging_crud() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("btag");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_tagging()
        .bucket(&bucket)
        .tagging(
            Tagging::builder()
                .tag_set(
                    Tag::builder()
                        .key("cost-center")
                        .value("ml")
                        .build()
                        .unwrap(),
                )
                .tag_set(Tag::builder().key("env").value("prod").build().unwrap())
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let got = s3
        .get_bucket_tagging()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(got.tag_set().len(), 2);

    s3.delete_bucket_tagging()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(
        s3.get_bucket_tagging()
            .bucket(&bucket)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_136_s3_bucket_encryption_config_and_sse_header() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("benc");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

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
        .unwrap();

    let cfg = s3
        .get_bucket_encryption()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(
        cfg.server_side_encryption_configuration().unwrap().rules()[0]
            .apply_server_side_encryption_by_default()
            .unwrap()
            .sse_algorithm(),
        &ServerSideEncryption::Aes256
    );

    let put = s3
        .put_object()
        .bucket(&bucket)
        .key("enc.txt")
        .server_side_encryption(ServerSideEncryption::Aes256)
        .body(b"secret".to_vec().into())
        .send()
        .await
        .unwrap();
    assert_eq!(
        put.server_side_encryption(),
        Some(&ServerSideEncryption::Aes256)
    );

    s3.delete_bucket_encryption()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn e2e_137_s3_public_access_block_crud() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("pab");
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
    let c = got.public_access_block_configuration().unwrap();
    assert_eq!(c.block_public_acls(), Some(true));
    assert_eq!(c.restrict_public_buckets(), Some(true));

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
async fn e2e_138_s3_bucket_acl_and_website_configuration_crud() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("aclweb");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_acl()
        .bucket(&bucket)
        .acl(BucketCannedAcl::PublicRead)
        .send()
        .await
        .unwrap();
    let acl = s3.get_bucket_acl().bucket(&bucket).send().await.unwrap();
    assert!(acl.owner().is_some());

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
                .build(),
        )
        .send()
        .await
        .unwrap();
    let web = s3
        .get_bucket_website()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(web.index_document().unwrap().suffix(), "index.html");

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
async fn e2e_139_s3_versioning_suspended_preserves_prior_versions() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("vsusp");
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
        .body(b"v1".to_vec().into())
        .send()
        .await
        .unwrap()
        .version_id()
        .unwrap()
        .to_owned();

    // Suspend versioning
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
    let v_null = s3
        .put_object()
        .bucket(&bucket)
        .key("k")
        .body(b"v2-null".to_vec().into())
        .send()
        .await
        .unwrap();
    assert!(
        v_null.version_id().is_none() || v_null.version_id() == Some("null"),
        "suspended bucket puts null version"
    );

    // Prior version v1 remains readable by VersionId
    let old = s3
        .get_object()
        .bucket(&bucket)
        .key("k")
        .version_id(&v1)
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(old.as_ref(), b"v1");
}

#[tokio::test]
async fn e2e_140_s3_delete_marker_removal_restores_object() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("dm-restore");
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
    s3.put_object()
        .bucket(&bucket)
        .key("precious")
        .body(b"alive".to_vec().into())
        .send()
        .await
        .unwrap();

    // Delete creates delete marker -> GetObject returns 404
    let dm = s3
        .delete_object()
        .bucket(&bucket)
        .key("precious")
        .send()
        .await
        .unwrap();
    let dm_ver = dm.version_id().unwrap().to_owned();
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("precious")
            .send()
            .await
            .is_err()
    );

    // Deleting the DeleteMarker restores the object
    s3.delete_object()
        .bucket(&bucket)
        .key("precious")
        .version_id(&dm_ver)
        .send()
        .await
        .unwrap();
    let restored = s3
        .get_object()
        .bucket(&bucket)
        .key("precious")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(restored.as_ref(), b"alive");
}

#[tokio::test]
async fn e2e_141_s3_object_lock_legal_hold_blocks_delete_until_cleared() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("objlock");

    s3.create_bucket()
        .bucket(&bucket)
        .object_lock_enabled_for_bucket(true)
        .send()
        .await
        .unwrap();
    let put = s3
        .put_object()
        .bucket(&bucket)
        .key("audit.log")
        .body(b"immutable".to_vec().into())
        .send()
        .await
        .unwrap();
    let ver = put.version_id().unwrap().to_owned();

    s3.put_object_legal_hold()
        .bucket(&bucket)
        .key("audit.log")
        .version_id(&ver)
        .legal_hold(
            aws_sdk_s3::types::ObjectLockLegalHold::builder()
                .status(aws_sdk_s3::types::ObjectLockLegalHoldStatus::On)
                .build(),
        )
        .send()
        .await
        .unwrap();

    let lh = s3
        .get_object_legal_hold()
        .bucket(&bucket)
        .key("audit.log")
        .version_id(&ver)
        .send()
        .await
        .unwrap();
    assert_eq!(
        lh.legal_hold().unwrap().status(),
        Some(&aws_sdk_s3::types::ObjectLockLegalHoldStatus::On)
    );

    // Deleting locked version fails while LegalHold=ON
    assert!(
        s3.delete_object()
            .bucket(&bucket)
            .key("audit.log")
            .version_id(&ver)
            .send()
            .await
            .is_err()
    );

    // Clearing LegalHold allows deletion
    s3.put_object_legal_hold()
        .bucket(&bucket)
        .key("audit.log")
        .version_id(&ver)
        .legal_hold(
            aws_sdk_s3::types::ObjectLockLegalHold::builder()
                .status(aws_sdk_s3::types::ObjectLockLegalHoldStatus::Off)
                .build(),
        )
        .send()
        .await
        .unwrap();
    s3.delete_object()
        .bucket(&bucket)
        .key("audit.log")
        .version_id(&ver)
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn e2e_142_s3_head_bucket_and_invalid_bucket_name_rejection() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("hbkt");

    assert!(s3.head_bucket().bucket(&bucket).send().await.is_err());
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.head_bucket().bucket(&bucket).send().await.unwrap();

    // Negative: invalid uppercase/underscore bucket name rejected
    assert!(
        s3.create_bucket()
            .bucket("INVALID_NAME")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_143_s3_get_object_attributes_etag_and_size() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("oattr");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("info.bin")
        .body(vec![42u8; 123].into())
        .send()
        .await
        .unwrap();

    let attrs = s3
        .get_object_attributes()
        .bucket(&bucket)
        .key("info.bin")
        .object_attributes(ObjectAttributes::Etag)
        .object_attributes(ObjectAttributes::ObjectSize)
        .object_attributes(ObjectAttributes::StorageClass)
        .send()
        .await
        .unwrap();
    assert_eq!(attrs.object_size(), Some(123));
    assert!(attrs.e_tag().is_some());
}

#[tokio::test]
async fn e2e_144_s3_presigned_put_and_presigned_get_roundtrip() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("presign");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let presigned_put = s3
        .put_object()
        .bucket(&bucket)
        .key("via-url.txt")
        .presigned(PresigningConfig::expires_in(Duration::from_secs(300)).unwrap())
        .await
        .unwrap();
    let put_path = presigned_put
        .uri()
        .strip_prefix(&srv.endpoint)
        .unwrap()
        .to_owned();
    let (st_put, _) = srv
        .raw_http(
            Method::PUT,
            &put_path,
            &[],
            Some(Bytes::from_static(b"uploaded-via-presigned-put")),
        )
        .await
        .unwrap();
    assert_eq!(st_put, StatusCode::OK);

    let presigned_get = s3
        .get_object()
        .bucket(&bucket)
        .key("via-url.txt")
        .presigned(PresigningConfig::expires_in(Duration::from_secs(300)).unwrap())
        .await
        .unwrap();
    let get_path = presigned_get
        .uri()
        .strip_prefix(&srv.endpoint)
        .unwrap()
        .to_owned();
    let (st_get, body_get) = srv
        .raw_http(Method::GET, &get_path, &[], None)
        .await
        .unwrap();
    assert_eq!(st_get, StatusCode::OK);
    assert_eq!(body_get.as_ref(), b"uploaded-via-presigned-put");
}
