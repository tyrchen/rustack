//! Suite 07: S3 Multipart, Checksums & Metadata (`e2e_631` – `e2e_651`, 21 tests).

use aws_sdk_s3::{
    primitives::{ByteStream, DateTime},
    types::{
        ChecksumMode, CompletedMultipartUpload, CompletedPart, MetadataDirective, Tag,
        TaggingDirective,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use sha2::{Digest, Sha256};

use crate::harness::{TestServer, uid};

/// Compute Castagnoli CRC32C (big-endian bytes base64-encoded for S3 ChecksumCRC32C).
fn crc32c_b64(data: &[u8]) -> String {
    let mut crc = 0xffff_ffff_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0x82f6_3b78;
            } else {
                crc >>= 1;
            }
        }
    }
    B64.encode((!crc).to_be_bytes())
}

fn crc32_b64(data: &[u8]) -> String {
    B64.encode(crc32fast::hash(data).to_be_bytes())
}

fn sha1_b64(data: &[u8]) -> String {
    let d = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA1_FOR_LEGACY_USE_ONLY, data);
    B64.encode(d.as_ref())
}

fn sha256_b64(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    B64.encode(h.finalize())
}

#[tokio::test]
async fn e2e_631_s3_multipart_single_part_small_payload() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-single");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let init = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("one.bin")
        .send()
        .await
        .unwrap();
    let uid_str = init.upload_id().unwrap().to_owned();

    let up = s3
        .upload_part()
        .bucket(&bucket)
        .key("one.bin")
        .upload_id(&uid_str)
        .part_number(1)
        .body(ByteStream::from_static(b"tiny-single-part"))
        .send()
        .await
        .unwrap();

    let done = s3
        .complete_multipart_upload()
        .bucket(&bucket)
        .key("one.bin")
        .upload_id(&uid_str)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(
                    CompletedPart::builder()
                        .part_number(1)
                        .e_tag(up.e_tag().unwrap())
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .expect("single-part complete");
    assert!(done.e_tag().unwrap().contains("-1"));

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key("one.bin")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(got.as_ref(), b"tiny-single-part");
}

#[tokio::test]
async fn e2e_632_s3_multipart_five_parts_out_of_order_upload() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-5ooo");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let init = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("five.bin")
        .send()
        .await
        .unwrap();
    let upload_id = init.upload_id().unwrap().to_owned();

    // Parts 1..4 are 5 MiB each (S3 minimum non-last part size); part 5 is small.
    let part_size = 5 * 1024 * 1024;
    let upload_order = [5_i32, 2, 4, 1, 3];
    let mut etags = std::collections::BTreeMap::new();

    for pn in upload_order {
        let byte = b'0' + u8::try_from(pn).unwrap();
        let payload = if pn < 5 {
            vec![byte; part_size]
        } else {
            vec![byte; 16]
        };
        let resp = s3
            .upload_part()
            .bucket(&bucket)
            .key("five.bin")
            .upload_id(&upload_id)
            .part_number(pn)
            .body(ByteStream::from(payload))
            .send()
            .await
            .expect("upload part");
        etags.insert(pn, resp.e_tag().unwrap().to_owned());
    }

    let completed: Vec<CompletedPart> = etags
        .into_iter()
        .map(|(pn, et)| CompletedPart::builder().part_number(pn).e_tag(et).build())
        .collect();

    let done = s3
        .complete_multipart_upload()
        .bucket(&bucket)
        .key("five.bin")
        .upload_id(&upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .set_parts(Some(completed))
                .build(),
        )
        .send()
        .await
        .expect("complete 5 parts");
    assert!(done.e_tag().unwrap().contains("-5"));

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("five.bin")
        .send()
        .await
        .unwrap();
    assert_eq!(head.content_length(), Some((4 * part_size + 16) as i64));

    // Spot-check boundary bytes across parts 1..5 using Range
    let tail = s3
        .get_object()
        .bucket(&bucket)
        .key("five.bin")
        .range(format!("bytes={}-", 4 * part_size - 2))
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(&tail[..2], b"44");
    assert_eq!(&tail[2..], &[b'5'; 16]);
}

#[tokio::test]
async fn e2e_633_s3_multipart_overwrite_same_part_number() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-over");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let upload_id = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("ow.txt")
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_owned();

    let _first = s3
        .upload_part()
        .bucket(&bucket)
        .key("ow.txt")
        .upload_id(&upload_id)
        .part_number(1)
        .body(ByteStream::from_static(b"stale-part-1"))
        .send()
        .await
        .unwrap();

    let second = s3
        .upload_part()
        .bucket(&bucket)
        .key("ow.txt")
        .upload_id(&upload_id)
        .part_number(1)
        .body(ByteStream::from_static(b"fresh-part-1"))
        .send()
        .await
        .unwrap();

    s3.complete_multipart_upload()
        .bucket(&bucket)
        .key("ow.txt")
        .upload_id(&upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(
                    CompletedPart::builder()
                        .part_number(1)
                        .e_tag(second.e_tag().unwrap())
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .expect("complete with overwritten part");

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key("ow.txt")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(got.as_ref(), b"fresh-part-1");
}

#[tokio::test]
async fn e2e_634_s3_multipart_complete_out_of_order_parts_list_rejected() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-order-err");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let upload_id = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("ord.bin")
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_owned();

    let u1 = s3
        .upload_part()
        .bucket(&bucket)
        .key("ord.bin")
        .upload_id(&upload_id)
        .part_number(1)
        .body(ByteStream::from(vec![b'a'; 5 * 1024 * 1024]))
        .send()
        .await
        .unwrap();
    let u2 = s3
        .upload_part()
        .bucket(&bucket)
        .key("ord.bin")
        .upload_id(&upload_id)
        .part_number(2)
        .body(ByteStream::from_static(b"b"))
        .send()
        .await
        .unwrap();

    let err = s3
        .complete_multipart_upload()
        .bucket(&bucket)
        .key("ord.bin")
        .upload_id(&upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(
                    CompletedPart::builder()
                        .part_number(2)
                        .e_tag(u2.e_tag().unwrap())
                        .build(),
                )
                .parts(
                    CompletedPart::builder()
                        .part_number(1)
                        .e_tag(u1.e_tag().unwrap())
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .expect_err("out-of-order parts must fail");
    assert!(
        format!("{err:?}").contains("InvalidPartOrder"),
        "expected InvalidPartOrder, got {err:?}"
    );
}

#[tokio::test]
async fn e2e_635_s3_multipart_complete_wrong_etag_rejected() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-bad-et");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let upload_id = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("et.bin")
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_owned();

    s3.upload_part()
        .bucket(&bucket)
        .key("et.bin")
        .upload_id(&upload_id)
        .part_number(1)
        .body(ByteStream::from_static(b"hello"))
        .send()
        .await
        .unwrap();

    let err = s3
        .complete_multipart_upload()
        .bucket(&bucket)
        .key("et.bin")
        .upload_id(&upload_id)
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
        .await
        .expect_err("wrong part ETag must fail");
    assert!(
        format!("{err:?}").contains("InvalidPart"),
        "expected InvalidPart, got {err:?}"
    );
}

#[tokio::test]
async fn e2e_636_s3_multipart_abort_cleans_up_and_complete_after_abort_fails() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-abort");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let upload_id = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("ab.bin")
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_owned();

    let p1 = s3
        .upload_part()
        .bucket(&bucket)
        .key("ab.bin")
        .upload_id(&upload_id)
        .part_number(1)
        .body(ByteStream::from_static(b"data"))
        .send()
        .await
        .unwrap();

    s3.abort_multipart_upload()
        .bucket(&bucket)
        .key("ab.bin")
        .upload_id(&upload_id)
        .send()
        .await
        .expect("abort");

    let list = s3
        .list_multipart_uploads()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(list.uploads().is_empty());

    let err = s3
        .complete_multipart_upload()
        .bucket(&bucket)
        .key("ab.bin")
        .upload_id(&upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(
                    CompletedPart::builder()
                        .part_number(1)
                        .e_tag(p1.e_tag().unwrap())
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .expect_err("complete after abort must fail");
    assert!(
        format!("{err:?}").contains("NoSuchUpload"),
        "expected NoSuchUpload, got {err:?}"
    );
}

#[tokio::test]
async fn e2e_637_s3_multipart_invalid_upload_id_404() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-nosuch");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let e1 = s3
        .upload_part()
        .bucket(&bucket)
        .key("k")
        .upload_id("bogus-upload-id")
        .part_number(1)
        .body(ByteStream::from_static(b"x"))
        .send()
        .await
        .unwrap_err();
    let e2 = s3
        .list_parts()
        .bucket(&bucket)
        .key("k")
        .upload_id("bogus-upload-id")
        .send()
        .await
        .unwrap_err();
    let e3 = s3
        .abort_multipart_upload()
        .bucket(&bucket)
        .key("k")
        .upload_id("bogus-upload-id")
        .send()
        .await
        .unwrap_err();

    for (i, msg) in [format!("{e1:?}"), format!("{e2:?}"), format!("{e3:?}")]
        .iter()
        .enumerate()
    {
        assert!(
            msg.contains("NoSuchUpload"),
            "op {i} expected NoSuchUpload, got {msg}"
        );
    }
}

#[tokio::test]
async fn e2e_638_s3_multipart_list_uploads_prefix_and_delimiter() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-list-up");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    for key in [
        "logs/2026/a.log",
        "logs/2026/b.log",
        "logs/root.log",
        "img/pic.png",
    ] {
        s3.create_multipart_upload()
            .bucket(&bucket)
            .key(key)
            .send()
            .await
            .unwrap();
    }

    let list = s3
        .list_multipart_uploads()
        .bucket(&bucket)
        .prefix("logs/")
        .delimiter("/")
        .send()
        .await
        .expect("list_multipart_uploads");

    let keys: Vec<&str> = list.uploads().iter().filter_map(|u| u.key()).collect();
    assert_eq!(keys, vec!["logs/root.log"]);

    let prefixes: Vec<&str> = list
        .common_prefixes()
        .iter()
        .filter_map(|p| p.prefix())
        .collect();
    assert_eq!(prefixes, vec!["logs/2026/"]);
}

#[tokio::test]
async fn e2e_639_s3_multipart_list_parts_pagination() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-list-pts");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let upload_id = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("paged.bin")
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_owned();

    for pn in 1..=5 {
        s3.upload_part()
            .bucket(&bucket)
            .key("paged.bin")
            .upload_id(&upload_id)
            .part_number(pn)
            .body(ByteStream::from(format!("part-{pn}").into_bytes()))
            .send()
            .await
            .unwrap();
    }

    let mut seen = Vec::new();
    let mut marker: Option<String> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        let mut req = s3
            .list_parts()
            .bucket(&bucket)
            .key("paged.bin")
            .upload_id(&upload_id)
            .max_parts(2);
        if let Some(ref m) = marker {
            req = req.part_number_marker(m);
        }
        let resp = req.send().await.unwrap();
        for p in resp.parts() {
            seen.push(p.part_number().unwrap());
        }
        if resp.is_truncated() == Some(true) {
            marker = resp.next_part_number_marker().map(str::to_owned);
        } else {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, vec![1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn e2e_640_s3_multipart_upload_part_copy_full_and_range() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-upc");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    // Source object >= 5 MiB so part 1 meets minimum part size when followed by part 2
    let mut src = vec![b'X'; 5 * 1024 * 1024];
    src.extend_from_slice(b"0123456789ABCDEF");
    s3.put_object()
        .bucket(&bucket)
        .key("src.bin")
        .body(ByteStream::from(src))
        .send()
        .await
        .unwrap();

    let upload_id = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("assembled.bin")
        .send()
        .await
        .unwrap()
        .upload_id()
        .unwrap()
        .to_owned();

    // Part 1: first 5 MiB via CopySourceRange
    let p1 = s3
        .upload_part_copy()
        .bucket(&bucket)
        .key("assembled.bin")
        .upload_id(&upload_id)
        .part_number(1)
        .copy_source(format!("{bucket}/src.bin"))
        .copy_source_range(format!("bytes=0-{}", 5 * 1024 * 1024 - 1))
        .send()
        .await
        .expect("upload_part_copy part 1");

    // Part 2: slice "56789ABCDE" from tail
    let start = 5 * 1024 * 1024 + 5;
    let end = start + 9;
    let p2 = s3
        .upload_part_copy()
        .bucket(&bucket)
        .key("assembled.bin")
        .upload_id(&upload_id)
        .part_number(2)
        .copy_source(format!("{bucket}/src.bin"))
        .copy_source_range(format!("bytes={start}-{end}"))
        .send()
        .await
        .expect("upload_part_copy part 2");

    s3.complete_multipart_upload()
        .bucket(&bucket)
        .key("assembled.bin")
        .upload_id(&upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(
                    CompletedPart::builder()
                        .part_number(1)
                        .e_tag(p1.copy_part_result().unwrap().e_tag().unwrap())
                        .build(),
                )
                .parts(
                    CompletedPart::builder()
                        .part_number(2)
                        .e_tag(p2.copy_part_result().unwrap().e_tag().unwrap())
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .expect("complete upload_part_copy");

    let tail = s3
        .get_object()
        .bucket(&bucket)
        .key("assembled.bin")
        .range(format!("bytes={}-", 5 * 1024 * 1024))
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(tail.as_ref(), b"56789ABCDE");
}

#[tokio::test]
async fn e2e_641_s3_checksum_crc32_valid_and_mismatch_rejected() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ck-crc32");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let payload = b"rustack-crc32-verification";
    let good = crc32_b64(payload);
    let bad = crc32_b64(b"corrupted");

    s3.put_object()
        .bucket(&bucket)
        .key("ok.bin")
        .checksum_crc32(&good)
        .body(ByteStream::from_static(payload))
        .send()
        .await
        .expect("valid CRC32 put");

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key("ok.bin")
        .checksum_mode(ChecksumMode::Enabled)
        .send()
        .await
        .unwrap();
    assert_eq!(got.checksum_crc32(), Some(good.as_str()));

    let err = s3
        .put_object()
        .bucket(&bucket)
        .key("bad.bin")
        .checksum_crc32(&bad)
        .body(ByteStream::from_static(payload))
        .send()
        .await
        .expect_err("mismatched CRC32 must fail");
    assert!(
        format!("{err:?}").contains("BadDigest") || format!("{err:?}").contains("InvalidDigest"),
        "unexpected err: {err:?}"
    );
}

#[tokio::test]
async fn e2e_642_s3_checksum_crc32c_valid_and_mismatch_rejected() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ck-crc32c");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let payload = b"rustack-crc32c-verification";
    let good = crc32c_b64(payload);
    let bad = crc32c_b64(b"other");

    s3.put_object()
        .bucket(&bucket)
        .key("ok.bin")
        .checksum_crc32_c(&good)
        .body(ByteStream::from_static(payload))
        .send()
        .await
        .expect("valid CRC32C put");

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key("ok.bin")
        .checksum_mode(ChecksumMode::Enabled)
        .send()
        .await
        .unwrap();
    assert_eq!(got.checksum_crc32_c(), Some(good.as_str()));

    assert!(
        s3.put_object()
            .bucket(&bucket)
            .key("bad.bin")
            .checksum_crc32_c(&bad)
            .body(ByteStream::from_static(payload))
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_643_s3_checksum_sha1_valid_and_mismatch_rejected() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ck-sha1");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let payload = b"rustack-sha1-verification";
    let good = sha1_b64(payload);
    let bad = sha1_b64(b"wrong");

    s3.put_object()
        .bucket(&bucket)
        .key("ok.bin")
        .checksum_sha1(&good)
        .body(ByteStream::from_static(payload))
        .send()
        .await
        .expect("valid SHA1 put");

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key("ok.bin")
        .checksum_mode(ChecksumMode::Enabled)
        .send()
        .await
        .unwrap();
    assert_eq!(got.checksum_sha1(), Some(good.as_str()));

    assert!(
        s3.put_object()
            .bucket(&bucket)
            .key("bad.bin")
            .checksum_sha1(&bad)
            .body(ByteStream::from_static(payload))
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_644_s3_checksum_sha256_valid_and_mismatch_rejected() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ck-sha256");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let payload = b"rustack-sha256-verification";
    let good = sha256_b64(payload);
    let bad = sha256_b64(b"tampered");

    s3.put_object()
        .bucket(&bucket)
        .key("ok.bin")
        .checksum_sha256(&good)
        .body(ByteStream::from_static(payload))
        .send()
        .await
        .expect("valid SHA256 put");

    let got = s3
        .get_object()
        .bucket(&bucket)
        .key("ok.bin")
        .checksum_mode(ChecksumMode::Enabled)
        .send()
        .await
        .unwrap();
    assert_eq!(got.checksum_sha256(), Some(good.as_str()));

    assert!(
        s3.put_object()
            .bucket(&bucket)
            .key("bad.bin")
            .checksum_sha256(&bad)
            .body(ByteStream::from_static(payload))
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_645_s3_checksum_content_md5_valid_and_mismatch_rejected() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ck-md5");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    // Known MD5 of "hello world" = 5eb63bbbe01eeed093cb22bb8f5acdc3 => base64
    // XrY7u+Ae7tCTyyK7j1rNww==
    s3.put_object()
        .bucket(&bucket)
        .key("ok.txt")
        .content_md5("XrY7u+Ae7tCTyyK7j1rNww==")
        .body(ByteStream::from_static(b"hello world"))
        .send()
        .await
        .expect("valid Content-MD5 put");

    let err = s3
        .put_object()
        .bucket(&bucket)
        .key("bad.txt")
        .content_md5("AAAAAAAAAAAAAAAAAAAAAA==")
        .body(ByteStream::from_static(b"hello world"))
        .send()
        .await
        .expect_err("wrong Content-MD5 must fail");
    assert!(
        format!("{err:?}").contains("BadDigest"),
        "expected BadDigest, got {err:?}"
    );
}

#[tokio::test]
async fn e2e_646_s3_user_metadata_case_insensitivity_and_preservation() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("meta-case");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("m.txt")
        .metadata("MixedCase", "val1")
        .metadata("ALL_UPPER", "val2")
        .body(ByteStream::from_static(b"m"))
        .send()
        .await
        .unwrap();

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("m.txt")
        .send()
        .await
        .unwrap();
    let meta = head.metadata().unwrap();
    assert_eq!(meta.get("mixedcase").map(String::as_str), Some("val1"));
    assert_eq!(meta.get("all_upper").map(String::as_str), Some("val2"));

    let get = s3
        .get_object()
        .bucket(&bucket)
        .key("m.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(
        get.metadata().unwrap().get("mixedcase").map(String::as_str),
        Some("val1")
    );
}

#[tokio::test]
async fn e2e_647_s3_standard_headers_cache_encoding_language_expires() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("std-hdrs");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let exp = DateTime::from_secs(2_000_000_000);
    s3.put_object()
        .bucket(&bucket)
        .key("h.gz")
        .content_type("application/json")
        .cache_control("no-cache, max-age=60")
        .content_encoding("gzip")
        .content_language("fr-FR")
        .content_disposition("inline")
        .expires(exp)
        .body(ByteStream::from_static(b"{}"))
        .send()
        .await
        .unwrap();

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("h.gz")
        .send()
        .await
        .unwrap();
    assert_eq!(head.content_type(), Some("application/json"));
    assert_eq!(head.cache_control(), Some("no-cache, max-age=60"));
    assert_eq!(head.content_encoding(), Some("gzip"));
    assert_eq!(head.content_language(), Some("fr-FR"));
    assert_eq!(head.content_disposition(), Some("inline"));
    assert!(head.expires_string().is_some());
}

#[tokio::test]
async fn e2e_648_s3_copy_metadata_directive_copy_preserves_metadata() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cp-md-copy");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("src")
        .content_type("text/markdown")
        .cache_control("max-age=120")
        .metadata("author", "alice")
        .body(ByteStream::from_static(b"# Hi"))
        .send()
        .await
        .unwrap();

    s3.copy_object()
        .bucket(&bucket)
        .key("dst")
        .copy_source(format!("{bucket}/src"))
        .metadata_directive(MetadataDirective::Copy)
        .send()
        .await
        .unwrap();

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("dst")
        .send()
        .await
        .unwrap();
    assert_eq!(head.content_type(), Some("text/markdown"));
    assert_eq!(head.cache_control(), Some("max-age=120"));
    assert_eq!(
        head.metadata().unwrap().get("author").map(String::as_str),
        Some("alice")
    );
}

#[tokio::test]
async fn e2e_649_s3_copy_metadata_directive_replace_overwrites_metadata() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cp-md-rep");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("src")
        .content_type("text/plain")
        .metadata("old", "drop-me")
        .body(ByteStream::from_static(b"body"))
        .send()
        .await
        .unwrap();

    s3.copy_object()
        .bucket(&bucket)
        .key("dst")
        .copy_source(format!("{bucket}/src"))
        .metadata_directive(MetadataDirective::Replace)
        .content_type("application/json")
        .metadata("fresh", "kept")
        .send()
        .await
        .unwrap();

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("dst")
        .send()
        .await
        .unwrap();
    assert_eq!(head.content_type(), Some("application/json"));
    let meta = head.metadata().unwrap();
    assert!(!meta.contains_key("old"));
    assert_eq!(meta.get("fresh").map(String::as_str), Some("kept"));
}

#[tokio::test]
async fn e2e_650_s3_copy_tagging_directive_copy_vs_replace() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("cp-tag-dir");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("src")
        .tagging("env=prod&tier=gold")
        .body(ByteStream::from_static(b"tagged"))
        .send()
        .await
        .unwrap();

    // COPY directive preserves source tags
    s3.copy_object()
        .bucket(&bucket)
        .key("dst-copy")
        .copy_source(format!("{bucket}/src"))
        .tagging_directive(TaggingDirective::Copy)
        .send()
        .await
        .unwrap();

    let tags_copy = s3
        .get_object_tagging()
        .bucket(&bucket)
        .key("dst-copy")
        .send()
        .await
        .unwrap();
    let map_copy: std::collections::HashMap<_, _> = tags_copy
        .tag_set()
        .iter()
        .map(|t: &Tag| (t.key(), t.value()))
        .collect();
    assert_eq!(map_copy.get("env"), Some(&"prod"));
    assert_eq!(map_copy.get("tier"), Some(&"gold"));

    // REPLACE directive substitutes new tags
    s3.copy_object()
        .bucket(&bucket)
        .key("dst-rep")
        .copy_source(format!("{bucket}/src"))
        .tagging_directive(TaggingDirective::Replace)
        .tagging("stage=canary")
        .send()
        .await
        .unwrap();

    let tags_rep = s3
        .get_object_tagging()
        .bucket(&bucket)
        .key("dst-rep")
        .send()
        .await
        .unwrap();
    assert_eq!(tags_rep.tag_set().len(), 1);
    assert_eq!(tags_rep.tag_set()[0].key(), "stage");
    assert_eq!(tags_rep.tag_set()[0].value(), "canary");
}

#[tokio::test]
async fn e2e_651_s3_multipart_preserves_metadata_and_content_type() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("mp-meta");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let init = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key("video.mp4")
        .content_type("video/mp4")
        .cache_control("public, max-age=86400")
        .metadata("codec", "h265")
        .send()
        .await
        .unwrap();
    let upload_id = init.upload_id().unwrap().to_owned();

    let p1 = s3
        .upload_part()
        .bucket(&bucket)
        .key("video.mp4")
        .upload_id(&upload_id)
        .part_number(1)
        .body(ByteStream::from_static(b"mp4-bytes"))
        .send()
        .await
        .unwrap();

    s3.complete_multipart_upload()
        .bucket(&bucket)
        .key("video.mp4")
        .upload_id(&upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(
                    CompletedPart::builder()
                        .part_number(1)
                        .e_tag(p1.e_tag().unwrap())
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();

    let head = s3
        .head_object()
        .bucket(&bucket)
        .key("video.mp4")
        .send()
        .await
        .unwrap();
    assert_eq!(head.content_type(), Some("video/mp4"));
    assert_eq!(head.cache_control(), Some("public, max-age=86400"));
    assert_eq!(
        head.metadata().unwrap().get("codec").map(String::as_str),
        Some("h265")
    );
}
