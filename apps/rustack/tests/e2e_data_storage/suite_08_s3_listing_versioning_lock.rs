//! Suite 08: S3 Listing, Versioning & Object Lock (`e2e_652` – `e2e_672`, 21 tests).

use std::collections::HashSet;

use aws_sdk_s3::{
    primitives::{ByteStream, DateTime},
    types::{
        BucketVersioningStatus, DefaultRetention, Delete, EncodingType, ObjectIdentifier,
        ObjectLockConfiguration, ObjectLockEnabled, ObjectLockLegalHold, ObjectLockLegalHoldStatus,
        ObjectLockRetention, ObjectLockRetentionMode, ObjectLockRetentionMode as RetentionMode,
        VersioningConfiguration,
    },
};
use http::{Method, StatusCode};

use crate::harness::{TestServer, uid};

fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

async fn put_str(s3: &aws_sdk_s3::Client, bucket: &str, key: &str, body: &str) -> Option<String> {
    s3.put_object()
        .bucket(bucket)
        .key(key)
        .body(ByteStream::from(body.as_bytes().to_vec()))
        .send()
        .await
        .expect("put_object")
        .version_id()
        .map(str::to_owned)
}

async fn enable_versioning(s3: &aws_sdk_s3::Client, bucket: &str) {
    s3.put_bucket_versioning()
        .bucket(bucket)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Enabled)
                .build(),
        )
        .send()
        .await
        .expect("enable versioning");
}

#[tokio::test]
async fn e2e_652_s3_list_v1_prefix_delimiter_common_prefixes() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lv1-delim");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    for k in [
        "app/readme.md",
        "app/src/main.rs",
        "app/src/lib.rs",
        "app/tests/a.rs",
        "other/x.txt",
    ] {
        put_str(&s3, &bucket, k, "x").await;
    }

    #[allow(deprecated)]
    let out = s3
        .list_objects()
        .bucket(&bucket)
        .prefix("app/")
        .delimiter("/")
        .send()
        .await
        .expect("list_objects v1");

    let keys: Vec<&str> = out.contents().iter().filter_map(|o| o.key()).collect();
    assert_eq!(keys, vec!["app/readme.md"]);

    let mut prefixes: Vec<&str> = out
        .common_prefixes()
        .iter()
        .filter_map(|p| p.prefix())
        .collect();
    prefixes.sort_unstable();
    assert_eq!(prefixes, vec!["app/src/", "app/tests/"]);
}

#[tokio::test]
async fn e2e_653_s3_list_v1_max_keys_and_marker_pagination() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lv1-page");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    for i in 0..5 {
        put_str(&s3, &bucket, &format!("k-{i:02}.txt"), "v").await;
    }

    let mut collected = Vec::new();
    let mut marker: Option<String> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        #[allow(deprecated)]
        let mut req = s3.list_objects().bucket(&bucket).max_keys(2);
        if let Some(ref m) = marker {
            req = req.marker(m);
        }
        let resp = req.send().await.unwrap();
        for o in resp.contents() {
            collected.push(o.key().unwrap().to_owned());
        }
        if resp.is_truncated() == Some(true) {
            marker = resp
                .next_marker()
                .map(str::to_owned)
                .or_else(|| collected.last().cloned());
        } else {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(
        collected,
        vec!["k-00.txt", "k-01.txt", "k-02.txt", "k-03.txt", "k-04.txt"]
    );
}

#[tokio::test]
async fn e2e_654_s3_list_v2_prefix_delimiter_deep_hierarchy() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lv2-deep");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    for k in [
        "a/b/c/d1.txt",
        "a/b/c/d2.txt",
        "a/b/x.txt",
        "a/top.txt",
        "root.txt",
    ] {
        put_str(&s3, &bucket, k, "d").await;
    }

    let l0 = s3
        .list_objects_v2()
        .bucket(&bucket)
        .delimiter("/")
        .send()
        .await
        .unwrap();
    assert_eq!(l0.contents().len(), 1);
    assert_eq!(l0.common_prefixes()[0].prefix(), Some("a/"));

    let l2 = s3
        .list_objects_v2()
        .bucket(&bucket)
        .prefix("a/b/")
        .delimiter("/")
        .send()
        .await
        .unwrap();
    let keys: Vec<&str> = l2.contents().iter().filter_map(|o| o.key()).collect();
    assert_eq!(keys, vec!["a/b/x.txt"]);
    assert_eq!(l2.common_prefixes()[0].prefix(), Some("a/b/c/"));
}

#[tokio::test]
async fn e2e_655_s3_list_v2_continuation_token_and_key_count() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lv2-cont");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    for i in 0..7 {
        put_str(&s3, &bucket, &format!("item-{i:02}"), "v").await;
    }

    let mut all = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        let mut req = s3.list_objects_v2().bucket(&bucket).max_keys(2);
        if let Some(ref t) = token {
            req = req.continuation_token(t);
        }
        let resp = req.send().await.unwrap();
        assert_eq!(resp.key_count(), Some(resp.contents().len() as i32));
        for o in resp.contents() {
            all.push(o.key().unwrap().to_owned());
        }
        if resp.is_truncated() == Some(true) {
            token = resp.next_continuation_token().map(str::to_owned);
            assert!(token.is_some());
        } else {
            break;
        }
    }
    assert_eq!(pages, 4);
    assert_eq!(all.len(), 7);
}

#[tokio::test]
async fn e2e_656_s3_list_v2_start_after_and_fetch_owner() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lv2-sa");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    for k in ["a", "b", "c", "d"] {
        put_str(&s3, &bucket, k, "v").await;
    }

    let without_owner = s3
        .list_objects_v2()
        .bucket(&bucket)
        .start_after("b")
        .send()
        .await
        .unwrap();
    let keys: Vec<&str> = without_owner
        .contents()
        .iter()
        .filter_map(|o| o.key())
        .collect();
    assert_eq!(keys, vec!["c", "d"]);
    assert!(without_owner.contents()[0].owner().is_none());

    let with_owner = s3
        .list_objects_v2()
        .bucket(&bucket)
        .start_after("b")
        .fetch_owner(true)
        .send()
        .await
        .unwrap();
    assert!(with_owner.contents()[0].owner().is_some());
}

#[tokio::test]
async fn e2e_657_s3_list_v1_and_v2_encoding_type_url() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lv-enc");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    put_str(&s3, &bucket, "dir name/file+1.txt", "hello").await;

    let v2 = s3
        .list_objects_v2()
        .bucket(&bucket)
        .encoding_type(EncodingType::Url)
        .send()
        .await
        .expect("v2 encoding-type=url");
    assert_eq!(v2.encoding_type(), Some(&EncodingType::Url));
    assert_eq!(v2.contents().len(), 1);
    let k = v2.contents()[0].key().unwrap();
    assert!(
        k.contains("dir") && k.contains("file"),
        "unexpected encoded key: {k}"
    );

    #[allow(deprecated)]
    let v1 = s3
        .list_objects()
        .bucket(&bucket)
        .encoding_type(EncodingType::Url)
        .send()
        .await
        .expect("v1 encoding-type=url");
    assert_eq!(v1.encoding_type(), Some(&EncodingType::Url));
    assert_eq!(v1.contents().len(), 1);
}

#[tokio::test]
async fn e2e_658_s3_list_empty_bucket_v1_v2_versions() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lv-empty");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    #[allow(deprecated)]
    let v1 = s3.list_objects().bucket(&bucket).send().await.unwrap();
    assert!(v1.contents().is_empty());
    assert_eq!(v1.is_truncated(), Some(false));

    let v2 = s3.list_objects_v2().bucket(&bucket).send().await.unwrap();
    assert!(v2.contents().is_empty());
    assert_eq!(v2.key_count(), Some(0));
    assert_eq!(v2.is_truncated(), Some(false));

    let vers = s3
        .list_object_versions()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert!(vers.versions().is_empty());
    assert!(vers.delete_markers().is_empty());
    assert_eq!(vers.is_truncated(), Some(false));
}

#[tokio::test]
async fn e2e_659_s3_versioning_multi_version_get_and_head_by_version_id() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ver-multi");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    enable_versioning(&s3, &bucket).await;

    let v1 = put_str(&s3, &bucket, "doc.txt", "version-1").await.unwrap();
    let v2 = put_str(&s3, &bucket, "doc.txt", "version-22")
        .await
        .unwrap();
    let v3 = put_str(&s3, &bucket, "doc.txt", "version-333")
        .await
        .unwrap();
    assert_ne!(v1, v2);
    assert_ne!(v2, v3);

    for (vid, expected) in [
        (&v1, "version-1"),
        (&v2, "version-22"),
        (&v3, "version-333"),
    ] {
        let g = s3
            .get_object()
            .bucket(&bucket)
            .key("doc.txt")
            .version_id(vid)
            .send()
            .await
            .unwrap();
        assert_eq!(g.version_id(), Some(vid.as_str()));
        let bytes = g.body.collect().await.unwrap().into_bytes();
        assert_eq!(bytes.as_ref(), expected.as_bytes());

        let h = s3
            .head_object()
            .bucket(&bucket)
            .key("doc.txt")
            .version_id(vid)
            .send()
            .await
            .unwrap();
        assert_eq!(h.content_length(), Some(expected.len() as i64));
        assert_eq!(h.version_id(), Some(vid.as_str()));
    }
}

#[tokio::test]
async fn e2e_660_s3_versioning_delete_creates_delete_marker_and_headers() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ver-dm");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    enable_versioning(&s3, &bucket).await;

    put_str(&s3, &bucket, "k.txt", "alive").await;

    let del = s3
        .delete_object()
        .bucket(&bucket)
        .key("k.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(del.delete_marker(), Some(true));
    assert!(del.version_id().is_some());

    // Raw GET and HEAD after delete marker return 404 with x-amz-delete-marker: true
    let (st_g, h_g, _) = srv
        .raw_http_with_headers(Method::GET, &format!("/{bucket}/k.txt"), &[], None)
        .await
        .unwrap();
    assert_eq!(st_g, StatusCode::NOT_FOUND);
    assert_eq!(
        h_g.get("x-amz-delete-marker").and_then(|v| v.to_str().ok()),
        Some("true")
    );

    let (st_h, h_h, _) = srv
        .raw_http_with_headers(Method::HEAD, &format!("/{bucket}/k.txt"), &[], None)
        .await
        .unwrap();
    assert!(st_h == StatusCode::NOT_FOUND || st_h == StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        h_h.get("x-amz-delete-marker").and_then(|v| v.to_str().ok()),
        Some("true")
    );
}

#[tokio::test]
async fn e2e_661_s3_versioning_delete_specific_version_vs_delete_marker() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ver-restore");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    enable_versioning(&s3, &bucket).await;

    let v1 = put_str(&s3, &bucket, "r.txt", "first").await.unwrap();
    let v2 = put_str(&s3, &bucket, "r.txt", "second").await.unwrap();

    // Insert delete marker
    let dm = s3
        .delete_object()
        .bucket(&bucket)
        .key("r.txt")
        .send()
        .await
        .unwrap();
    let dm_id = dm.version_id().unwrap().to_owned();

    // Delete the delete marker -> v2 becomes current again
    s3.delete_object()
        .bucket(&bucket)
        .key("r.txt")
        .version_id(&dm_id)
        .send()
        .await
        .unwrap();

    let restored = s3
        .get_object()
        .bucket(&bucket)
        .key("r.txt")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(restored.as_ref(), b"second");

    // Permanently delete v1 -> v1 is gone while v2 remains
    s3.delete_object()
        .bucket(&bucket)
        .key("r.txt")
        .version_id(&v1)
        .send()
        .await
        .unwrap();
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("r.txt")
            .version_id(&v1)
            .send()
            .await
            .is_err()
    );
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("r.txt")
            .version_id(&v2)
            .send()
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn e2e_662_s3_versioning_suspended_produces_null_version() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ver-susp");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    enable_versioning(&s3, &bucket).await;

    let v1 = put_str(&s3, &bucket, "s.txt", "before-suspend")
        .await
        .unwrap();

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

    let v_susp = put_str(&s3, &bucket, "s.txt", "while-suspended").await;
    assert!(
        v_susp.is_none() || v_susp.as_deref() == Some("null"),
        "suspended put should yield None or null, got {v_susp:?}"
    );

    // Original v1 is still retrievable by its VersionId
    let got_v1 = s3
        .get_object()
        .bucket(&bucket)
        .key("s.txt")
        .version_id(&v1)
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(got_v1.as_ref(), b"before-suspend");
}

#[tokio::test]
async fn e2e_663_s3_list_object_versions_prefix_and_delimiter() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lov-pd");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    enable_versioning(&s3, &bucket).await;

    put_str(&s3, &bucket, "docs/a.txt", "v1").await;
    put_str(&s3, &bucket, "docs/a.txt", "v2").await;
    s3.delete_object()
        .bucket(&bucket)
        .key("docs/a.txt")
        .send()
        .await
        .unwrap();
    put_str(&s3, &bucket, "docs/sub/b.txt", "sub").await;
    put_str(&s3, &bucket, "other/c.txt", "other").await;

    let out = s3
        .list_object_versions()
        .bucket(&bucket)
        .prefix("docs/")
        .delimiter("/")
        .send()
        .await
        .expect("list_object_versions");
    assert_eq!(out.versions().len(), 2);
    assert_eq!(out.delete_markers().len(), 1);
    assert_eq!(out.common_prefixes().len(), 1);
    assert_eq!(out.common_prefixes()[0].prefix(), Some("docs/sub/"));
}

#[tokio::test]
async fn e2e_664_s3_list_object_versions_pagination_key_and_version_markers() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lov-page");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    enable_versioning(&s3, &bucket).await;

    for key in ["a", "b", "c"] {
        put_str(&s3, &bucket, key, "v1").await;
        put_str(&s3, &bucket, key, "v2").await;
    }

    let mut total_versions = 0;
    let mut key_marker: Option<String> = None;
    let mut ver_marker: Option<String> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        let mut req = s3.list_object_versions().bucket(&bucket).max_keys(2);
        if let Some(ref km) = key_marker {
            req = req.key_marker(km);
        }
        if let Some(ref vm) = ver_marker {
            req = req.version_id_marker(vm);
        }
        let resp = req.send().await.unwrap();
        total_versions += resp.versions().len();
        if resp.is_truncated() == Some(true) {
            key_marker = resp.next_key_marker().map(str::to_owned);
            ver_marker = resp.next_version_id_marker().map(str::to_owned);
        } else {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(total_versions, 6);
}

#[tokio::test]
async fn e2e_665_s3_object_lock_config_put_and_get() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ol-cfg");
    s3.create_bucket()
        .bucket(&bucket)
        .object_lock_enabled_for_bucket(true)
        .send()
        .await
        .expect("create object lock bucket");

    s3.put_object_lock_configuration()
        .bucket(&bucket)
        .object_lock_configuration(
            ObjectLockConfiguration::builder()
                .object_lock_enabled(ObjectLockEnabled::Enabled)
                .rule(
                    aws_sdk_s3::types::ObjectLockRule::builder()
                        .default_retention(
                            DefaultRetention::builder()
                                .mode(RetentionMode::Governance)
                                .days(30)
                                .build(),
                        )
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .expect("put_object_lock_configuration");

    let got = s3
        .get_object_lock_configuration()
        .bucket(&bucket)
        .send()
        .await
        .expect("get_object_lock_configuration");
    let cfg = got.object_lock_configuration().unwrap();
    assert_eq!(cfg.object_lock_enabled(), Some(&ObjectLockEnabled::Enabled));
    let def = cfg.rule().unwrap().default_retention().unwrap();
    assert_eq!(def.mode(), Some(&RetentionMode::Governance));
    assert_eq!(def.days(), Some(30));
}

#[tokio::test]
async fn e2e_666_s3_object_retention_governance_reject_and_bypass() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ol-gov");
    s3.create_bucket()
        .bucket(&bucket)
        .object_lock_enabled_for_bucket(true)
        .send()
        .await
        .unwrap();

    let vid = put_str(&s3, &bucket, "rec.txt", "protected").await.unwrap();
    let future = DateTime::from_secs(now_epoch_secs() + 86_400);

    s3.put_object_retention()
        .bucket(&bucket)
        .key("rec.txt")
        .version_id(&vid)
        .retention(
            ObjectLockRetention::builder()
                .mode(ObjectLockRetentionMode::Governance)
                .retain_until_date(future)
                .build(),
        )
        .send()
        .await
        .expect("put governance retention");

    let got = s3
        .get_object_retention()
        .bucket(&bucket)
        .key("rec.txt")
        .version_id(&vid)
        .send()
        .await
        .unwrap();
    assert_eq!(
        got.retention().unwrap().mode(),
        Some(&ObjectLockRetentionMode::Governance)
    );

    // Delete without bypass fails
    let err = s3
        .delete_object()
        .bucket(&bucket)
        .key("rec.txt")
        .version_id(&vid)
        .send()
        .await
        .expect_err("governance delete without bypass must fail");
    assert!(format!("{err:?}").contains("AccessDenied"));

    // Delete with bypass succeeds
    s3.delete_object()
        .bucket(&bucket)
        .key("rec.txt")
        .version_id(&vid)
        .bypass_governance_retention(true)
        .send()
        .await
        .expect("governance delete with bypass succeeds");
}

#[tokio::test]
async fn e2e_667_s3_object_retention_compliance_blocks_even_with_bypass() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ol-comp");
    s3.create_bucket()
        .bucket(&bucket)
        .object_lock_enabled_for_bucket(true)
        .send()
        .await
        .unwrap();

    let vid = put_str(&s3, &bucket, "audit.log", "immutable")
        .await
        .unwrap();
    let now = now_epoch_secs();
    let future = DateTime::from_secs(now + 86_400 * 10);

    s3.put_object_retention()
        .bucket(&bucket)
        .key("audit.log")
        .version_id(&vid)
        .retention(
            ObjectLockRetention::builder()
                .mode(ObjectLockRetentionMode::Compliance)
                .retain_until_date(future)
                .build(),
        )
        .send()
        .await
        .expect("put compliance retention");

    // Delete blocked even with bypass_governance_retention=true
    let err = s3
        .delete_object()
        .bucket(&bucket)
        .key("audit.log")
        .version_id(&vid)
        .bypass_governance_retention(true)
        .send()
        .await
        .expect_err("COMPLIANCE delete must fail even with bypass");
    assert!(format!("{err:?}").contains("AccessDenied"));

    // Shortening COMPLIANCE retention date must also be rejected
    let shorter = DateTime::from_secs(now + 3600);
    let shorten_err = s3
        .put_object_retention()
        .bucket(&bucket)
        .key("audit.log")
        .version_id(&vid)
        .bypass_governance_retention(true)
        .retention(
            ObjectLockRetention::builder()
                .mode(ObjectLockRetentionMode::Compliance)
                .retain_until_date(shorter)
                .build(),
        )
        .send()
        .await
        .expect_err("shortening COMPLIANCE retention must fail");
    assert!(format!("{shorten_err:?}").contains("AccessDenied"));
}

#[tokio::test]
async fn e2e_668_s3_object_legal_hold_on_blocks_delete_off_allows() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ol-lh");
    s3.create_bucket()
        .bucket(&bucket)
        .object_lock_enabled_for_bucket(true)
        .send()
        .await
        .unwrap();

    let vid = put_str(&s3, &bucket, "case.pdf", "evidence").await.unwrap();

    s3.put_object_legal_hold()
        .bucket(&bucket)
        .key("case.pdf")
        .version_id(&vid)
        .legal_hold(
            ObjectLockLegalHold::builder()
                .status(ObjectLockLegalHoldStatus::On)
                .build(),
        )
        .send()
        .await
        .expect("legal hold ON");

    let got = s3
        .get_object_legal_hold()
        .bucket(&bucket)
        .key("case.pdf")
        .version_id(&vid)
        .send()
        .await
        .unwrap();
    assert_eq!(
        got.legal_hold().unwrap().status(),
        Some(&ObjectLockLegalHoldStatus::On)
    );

    assert!(
        s3.delete_object()
            .bucket(&bucket)
            .key("case.pdf")
            .version_id(&vid)
            .bypass_governance_retention(true)
            .send()
            .await
            .is_err()
    );

    // Turn legal hold OFF -> delete now succeeds
    s3.put_object_legal_hold()
        .bucket(&bucket)
        .key("case.pdf")
        .version_id(&vid)
        .legal_hold(
            ObjectLockLegalHold::builder()
                .status(ObjectLockLegalHoldStatus::Off)
                .build(),
        )
        .send()
        .await
        .expect("legal hold OFF");

    s3.delete_object()
        .bucket(&bucket)
        .key("case.pdf")
        .version_id(&vid)
        .send()
        .await
        .expect("delete succeeds after legal hold OFF");
}

#[tokio::test]
async fn e2e_669_s3_object_lock_combined_retention_and_legal_hold() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("ol-both");
    s3.create_bucket()
        .bucket(&bucket)
        .object_lock_enabled_for_bucket(true)
        .send()
        .await
        .unwrap();

    let vid = put_str(&s3, &bucket, "dual.bin", "locked").await.unwrap();
    let future = DateTime::from_secs(now_epoch_secs() + 86_400);

    s3.put_object_retention()
        .bucket(&bucket)
        .key("dual.bin")
        .version_id(&vid)
        .retention(
            ObjectLockRetention::builder()
                .mode(ObjectLockRetentionMode::Governance)
                .retain_until_date(future)
                .build(),
        )
        .send()
        .await
        .unwrap();
    s3.put_object_legal_hold()
        .bucket(&bucket)
        .key("dual.bin")
        .version_id(&vid)
        .legal_hold(
            ObjectLockLegalHold::builder()
                .status(ObjectLockLegalHoldStatus::On)
                .build(),
        )
        .send()
        .await
        .unwrap();

    // Bypass governance alone is insufficient while legal hold is ON
    assert!(
        s3.delete_object()
            .bucket(&bucket)
            .key("dual.bin")
            .version_id(&vid)
            .bypass_governance_retention(true)
            .send()
            .await
            .is_err()
    );

    // Clear legal hold, then bypass governance succeeds
    s3.put_object_legal_hold()
        .bucket(&bucket)
        .key("dual.bin")
        .version_id(&vid)
        .legal_hold(
            ObjectLockLegalHold::builder()
                .status(ObjectLockLegalHoldStatus::Off)
                .build(),
        )
        .send()
        .await
        .unwrap();

    s3.delete_object()
        .bucket(&bucket)
        .key("dual.bin")
        .version_id(&vid)
        .bypass_governance_retention(true)
        .send()
        .await
        .expect("delete succeeds once legal hold off and governance bypassed");
}

#[tokio::test]
async fn e2e_670_s3_delete_objects_batch_normal_vs_quiet_mode() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("del-batch");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    for k in ["a", "b", "c", "d"] {
        put_str(&s3, &bucket, k, "v").await;
    }

    // Normal mode returns deleted keys
    let normal = s3
        .delete_objects()
        .bucket(&bucket)
        .delete(
            Delete::builder()
                .objects(ObjectIdentifier::builder().key("a").build().unwrap())
                .objects(ObjectIdentifier::builder().key("b").build().unwrap())
                .quiet(false)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let del_keys: HashSet<&str> = normal.deleted().iter().filter_map(|d| d.key()).collect();
    assert_eq!(del_keys, HashSet::from(["a", "b"]));

    // Quiet mode omits deleted list on success
    let quiet = s3
        .delete_objects()
        .bucket(&bucket)
        .delete(
            Delete::builder()
                .objects(ObjectIdentifier::builder().key("c").build().unwrap())
                .objects(ObjectIdentifier::builder().key("d").build().unwrap())
                .quiet(true)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert!(quiet.deleted().is_empty());
    assert!(quiet.errors().is_empty());

    let rem = s3.list_objects_v2().bucket(&bucket).send().await.unwrap();
    assert!(rem.contents().is_empty());
}

#[tokio::test]
async fn e2e_671_s3_delete_objects_versioned_specific_and_markers() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("del-ver");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    enable_versioning(&s3, &bucket).await;

    let v1 = put_str(&s3, &bucket, "x.txt", "v1").await.unwrap();
    let _v2 = put_str(&s3, &bucket, "x.txt", "v2").await.unwrap();
    put_str(&s3, &bucket, "y.txt", "y1").await;

    let out = s3
        .delete_objects()
        .bucket(&bucket)
        .delete(
            Delete::builder()
                .objects(
                    ObjectIdentifier::builder()
                        .key("x.txt")
                        .version_id(&v1)
                        .build()
                        .unwrap(),
                )
                .objects(ObjectIdentifier::builder().key("y.txt").build().unwrap())
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(out.deleted().len(), 2);

    let y_entry = out
        .deleted()
        .iter()
        .find(|d| d.key() == Some("y.txt"))
        .unwrap();
    assert_eq!(y_entry.delete_marker(), Some(true));

    // x.txt v1 permanently gone, latest x.txt still readable
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("x.txt")
            .version_id(&v1)
            .send()
            .await
            .is_err()
    );
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("x.txt")
            .send()
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn e2e_672_s3_delete_objects_nonexistent_and_protected_partial_errors() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("del-part");
    s3.create_bucket()
        .bucket(&bucket)
        .object_lock_enabled_for_bucket(true)
        .send()
        .await
        .unwrap();

    let protected_vid = put_str(&s3, &bucket, "locked.txt", "keep").await.unwrap();
    let free_vid = put_str(&s3, &bucket, "free.txt", "drop").await.unwrap();

    s3.put_object_legal_hold()
        .bucket(&bucket)
        .key("locked.txt")
        .version_id(&protected_vid)
        .legal_hold(
            ObjectLockLegalHold::builder()
                .status(ObjectLockLegalHoldStatus::On)
                .build(),
        )
        .send()
        .await
        .unwrap();

    let resp = s3
        .delete_objects()
        .bucket(&bucket)
        .delete(
            Delete::builder()
                .objects(
                    ObjectIdentifier::builder()
                        .key("locked.txt")
                        .version_id(&protected_vid)
                        .build()
                        .unwrap(),
                )
                .objects(
                    ObjectIdentifier::builder()
                        .key("free.txt")
                        .version_id(&free_vid)
                        .build()
                        .unwrap(),
                )
                .objects(
                    ObjectIdentifier::builder()
                        .key("ghost.txt")
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .expect("partial batch delete returns 200 with errors list");

    assert_eq!(resp.errors().len(), 1);
    assert_eq!(resp.errors()[0].key(), Some("locked.txt"));
    assert_eq!(resp.errors()[0].code(), Some("AccessDenied"));
    assert_eq!(resp.deleted().len(), 2);
}
