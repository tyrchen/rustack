//! Suite 01: Lambda Function CRUD, RevisionId Optimistic Locking, Code Updates,
//! Versioning, Aliases & Account Settings (21 tests: e2e_925..e2e_945).

use std::io::{Cursor, Write};

use aws_sdk_lambda::{
    primitives::Blob,
    types::{
        AliasRoutingConfiguration, Architecture, DeadLetterConfig, Environment, EphemeralStorage,
        FunctionCode, LayerVersionContentInput, Runtime, TracingConfig, TracingMode,
    },
};
use aws_sdk_s3::primitives::ByteStream;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use http::{Method, StatusCode};
use serde_json::json;
use zip::{ZipWriter, write::SimpleFileOptions};

use crate::harness::{TestServer, minimal_lambda_zip, uid};

fn custom_lambda_zip(body: &str) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    writer
        .start_file(
            "index.js",
            SimpleFileOptions::default().unix_permissions(0o755),
        )
        .expect("start zip file");
    writer.write_all(body.as_bytes()).expect("write zip body");
    writer.finish().expect("finish zip").into_inner()
}

async fn create_basic_function(lambda: &aws_sdk_lambda::Client, name: &str) -> (String, String) {
    let out = lambda
        .create_function()
        .function_name(name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/exec")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .expect("create_function");
    (
        out.function_arn().unwrap().to_owned(),
        out.revision_id().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn e2e_925_lambda_create_function_full_configuration_fields() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let layer = lambda
        .publish_layer_version()
        .layer_name(uid("cfg-layer"))
        .content(
            LayerVersionContentInput::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();
    let layer_arn = layer.layer_version_arn().unwrap().to_owned();

    let fn_name = uid("full-cfg");
    let dlq_arn = "arn:aws:sqs:us-east-1:000000000000:my-dlq";
    let created = lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Python312)
        .role("arn:aws:iam::000000000000:role/lambda-full")
        .handler("app.main")
        .description("full configuration test")
        .timeout(45)
        .memory_size(512)
        .architectures(Architecture::Arm64)
        .ephemeral_storage(EphemeralStorage::builder().size(1024).build().unwrap())
        .tracing_config(TracingConfig::builder().mode(TracingMode::Active).build())
        .dead_letter_config(DeadLetterConfig::builder().target_arn(dlq_arn).build())
        .environment(
            Environment::builder()
                .variables("STAGE", "prod")
                .variables("LOG_LEVEL", "info")
                .build(),
        )
        .layers(&layer_arn)
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();

    assert_eq!(created.description(), Some("full configuration test"));
    assert_eq!(created.timeout(), Some(45));
    assert_eq!(created.memory_size(), Some(512));
    assert_eq!(created.architectures(), &[Architecture::Arm64]);
    assert_eq!(created.ephemeral_storage().unwrap().size(), 1024);
    assert_eq!(
        created.tracing_config().unwrap().mode(),
        Some(&TracingMode::Active)
    );
    assert_eq!(
        created.dead_letter_config().unwrap().target_arn(),
        Some(dlq_arn)
    );
    let env_vars = created.environment().unwrap().variables().unwrap();
    assert_eq!(env_vars.get("STAGE").map(String::as_str), Some("prod"));
    assert_eq!(env_vars.get("LOG_LEVEL").map(String::as_str), Some("info"));
    assert_eq!(created.layers().len(), 1);
    assert_eq!(created.layers()[0].arn(), Some(layer_arn.as_str()));

    let fetched = lambda
        .get_function()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    let cfg = fetched.configuration().unwrap();
    assert_eq!(cfg.timeout(), Some(45));
    assert_eq!(cfg.memory_size(), Some(512));
    assert_eq!(cfg.ephemeral_storage().unwrap().size(), 1024);

    let cfg_only = lambda
        .get_function_configuration()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(cfg_only.handler(), Some("app.main"));
    assert_eq!(cfg_only.runtime(), Some(&Runtime::Python312));
}

#[tokio::test]
async fn e2e_926_lambda_create_function_from_s3_bucket_and_key() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let lambda = srv.lambda();

    let bucket = uid("code-bkt");
    let key = "releases/app-v1.zip";
    let zip_bytes = custom_lambda_zip("exports.handler = async () => ({ ok: true });\n");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key(key)
        .body(ByteStream::from(zip_bytes.clone()))
        .send()
        .await
        .unwrap();

    let fn_name = uid("s3-fn");
    let created = lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/exec")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .s3_bucket(&bucket)
                .s3_key(key)
                .build(),
        )
        .send()
        .await
        .unwrap();

    assert_eq!(created.code_size(), zip_bytes.len() as i64);
    assert!(!created.code_sha256().unwrap_or_default().is_empty());
}

#[tokio::test]
async fn e2e_927_lambda_create_function_publish_true_creates_version_one() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("pub-on-create");

    let created = lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/exec")
        .handler("index.handler")
        .publish(true)
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(created.version(), Some("1"));

    let versions = lambda
        .list_versions_by_function()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    let ver_nums: Vec<&str> = versions
        .versions()
        .iter()
        .filter_map(|v| v.version())
        .collect();
    assert!(ver_nums.contains(&"$LATEST"));
    assert!(ver_nums.contains(&"1"));
}

#[tokio::test]
async fn e2e_928_lambda_get_function_with_qualifier_latest_version_and_alias() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("qual-fn");
    let _ = create_basic_function(&lambda, &fn_name).await;

    let v1 = lambda
        .publish_version()
        .function_name(&fn_name)
        .description("release-1")
        .send()
        .await
        .unwrap();
    assert_eq!(v1.version(), Some("1"));

    lambda
        .create_alias()
        .function_name(&fn_name)
        .name("live")
        .function_version("1")
        .send()
        .await
        .unwrap();

    let latest = lambda
        .get_function()
        .function_name(&fn_name)
        .qualifier("$LATEST")
        .send()
        .await
        .unwrap();
    assert_eq!(latest.configuration().unwrap().version(), Some("$LATEST"));

    let by_ver = lambda
        .get_function()
        .function_name(&fn_name)
        .qualifier("1")
        .send()
        .await
        .unwrap();
    assert_eq!(by_ver.configuration().unwrap().version(), Some("1"));
    assert_eq!(
        by_ver.configuration().unwrap().description(),
        Some("release-1")
    );

    let by_alias = lambda
        .get_function()
        .function_name(&fn_name)
        .qualifier("live")
        .send()
        .await
        .unwrap();
    assert_eq!(by_alias.configuration().unwrap().version(), Some("1"));
}

#[tokio::test]
async fn e2e_929_lambda_update_function_configuration_with_matching_revision_id() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("rev-match");
    let (_, rev1) = create_basic_function(&lambda, &fn_name).await;

    let updated = lambda
        .update_function_configuration()
        .function_name(&fn_name)
        .revision_id(&rev1)
        .description("updated desc")
        .timeout(30)
        .memory_size(256)
        .ephemeral_storage(EphemeralStorage::builder().size(768).build().unwrap())
        .tracing_config(TracingConfig::builder().mode(TracingMode::Active).build())
        .dead_letter_config(
            DeadLetterConfig::builder()
                .target_arn("arn:aws:sns:us-east-1:000000000000:dlq-topic")
                .build(),
        )
        .environment(Environment::builder().variables("MY_KEY", "V2").build())
        .send()
        .await
        .unwrap();

    let rev2 = updated.revision_id().unwrap().to_owned();
    assert_ne!(rev1, rev2);
    assert_eq!(updated.description(), Some("updated desc"));
    assert_eq!(updated.timeout(), Some(30));
    assert_eq!(updated.memory_size(), Some(256));
    assert_eq!(updated.ephemeral_storage().unwrap().size(), 768);
    assert_eq!(
        updated.environment().unwrap().variables().unwrap()["MY_KEY"],
        "V2"
    );
}

#[tokio::test]
async fn e2e_930_lambda_update_function_configuration_stale_revision_id_412() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("rev-stale");
    let (_, rev1) = create_basic_function(&lambda, &fn_name).await;

    // Mutate once so rev1 becomes stale.
    lambda
        .update_function_configuration()
        .function_name(&fn_name)
        .description("first-change")
        .send()
        .await
        .unwrap();

    let path = format!("/2015-03-31/functions/{fn_name}/configuration");
    let (st, body) = srv
        .rest_json(
            "lambda",
            Method::PUT,
            &path,
            Some(&json!({
                "Description": "should-fail",
                "RevisionId": rev1
            })),
        )
        .await;
    assert_eq!(st, StatusCode::PRECONDITION_FAILED, "body: {body}");

    let cfg = lambda
        .get_function_configuration()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(cfg.description(), Some("first-change"));
}

#[tokio::test]
async fn e2e_931_lambda_update_function_code_zip_changes_sha256_and_revision() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("code-zip");
    let (_, rev1) = create_basic_function(&lambda, &fn_name).await;
    let before = lambda
        .get_function_configuration()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();

    let new_zip = custom_lambda_zip("exports.handler = async () => 'v2-body-content';\n");
    let updated = lambda
        .update_function_code()
        .function_name(&fn_name)
        .zip_file(Blob::new(new_zip.clone()))
        .send()
        .await
        .unwrap();

    assert_ne!(updated.code_sha256(), before.code_sha256());
    assert_eq!(updated.code_size(), new_zip.len() as i64);
    assert_ne!(updated.revision_id(), Some(rev1.as_str()));
}

#[tokio::test]
async fn e2e_932_lambda_update_function_code_from_s3_bucket() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let lambda = srv.lambda();
    let fn_name = uid("code-s3");
    let _ = create_basic_function(&lambda, &fn_name).await;
    let before = lambda
        .get_function_configuration()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();

    let bucket = uid("upd-bkt");
    let key = "code/v2.zip";
    let new_zip = custom_lambda_zip("exports.handler = async () => ({ version: 2 });\n");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key(key)
        .body(ByteStream::from(new_zip.clone()))
        .send()
        .await
        .unwrap();

    let updated = lambda
        .update_function_code()
        .function_name(&fn_name)
        .s3_bucket(&bucket)
        .s3_key(key)
        .send()
        .await
        .unwrap();
    assert_eq!(updated.code_size(), new_zip.len() as i64);
    assert_ne!(updated.code_sha256(), before.code_sha256());
}

#[tokio::test]
async fn e2e_933_lambda_update_function_code_dry_run_preserves_state() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("code-dry");
    let (_, rev1) = create_basic_function(&lambda, &fn_name).await;
    let before = lambda
        .get_function_configuration()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();

    let candidate_zip = custom_lambda_zip("exports.handler = async () => 'dry-run-only';\n");
    let dry = lambda
        .update_function_code()
        .function_name(&fn_name)
        .zip_file(Blob::new(candidate_zip))
        .dry_run(true)
        .send()
        .await
        .unwrap();
    assert_eq!(dry.code_sha256(), before.code_sha256());
    assert_eq!(dry.revision_id(), Some(rev1.as_str()));

    let after = lambda
        .get_function_configuration()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(after.code_sha256(), before.code_sha256());
    assert_eq!(after.revision_id(), Some(rev1.as_str()));
}

#[tokio::test]
async fn e2e_934_lambda_update_function_code_publish_true_increments_version() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("code-pub");
    let _ = create_basic_function(&lambda, &fn_name).await;

    let z1 = custom_lambda_zip("exports.handler = async () => 1;\n");
    let u1 = lambda
        .update_function_code()
        .function_name(&fn_name)
        .zip_file(Blob::new(z1))
        .publish(true)
        .send()
        .await
        .unwrap();
    assert_eq!(u1.version(), Some("1"));

    let z2 = custom_lambda_zip("exports.handler = async () => 222;\n");
    let u2 = lambda
        .update_function_code()
        .function_name(&fn_name)
        .zip_file(Blob::new(z2))
        .publish(true)
        .send()
        .await
        .unwrap();
    assert_eq!(u2.version(), Some("2"));
    assert_ne!(u1.code_sha256(), u2.code_sha256());
}

#[tokio::test]
async fn e2e_935_lambda_update_function_code_stale_revision_id_rejected() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("code-stale");
    let _ = create_basic_function(&lambda, &fn_name).await;

    let b64_zip = B64.encode(custom_lambda_zip("exports.handler = async () => 99;\n"));
    let path = format!("/2015-03-31/functions/{fn_name}/code");
    let (st, body) = srv
        .rest_json(
            "lambda",
            Method::PUT,
            &path,
            Some(&json!({
                "ZipFile": b64_zip,
                "RevisionId": "00000000-0000-0000-0000-000000000000"
            })),
        )
        .await;
    assert_eq!(st, StatusCode::PRECONDITION_FAILED, "body: {body}");
}

#[tokio::test]
async fn e2e_936_lambda_publish_version_sequential_and_immutable_description() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("ver-immut");
    let _ = create_basic_function(&lambda, &fn_name).await;

    lambda
        .update_function_configuration()
        .function_name(&fn_name)
        .environment(Environment::builder().variables("VER", "one").build())
        .send()
        .await
        .unwrap();
    let v1 = lambda
        .publish_version()
        .function_name(&fn_name)
        .description("snapshot-v1")
        .send()
        .await
        .unwrap();
    assert_eq!(v1.version(), Some("1"));
    assert_eq!(v1.description(), Some("snapshot-v1"));

    lambda
        .update_function_configuration()
        .function_name(&fn_name)
        .environment(Environment::builder().variables("VER", "two").build())
        .send()
        .await
        .unwrap();
    let v2 = lambda
        .publish_version()
        .function_name(&fn_name)
        .description("snapshot-v2")
        .send()
        .await
        .unwrap();
    assert_eq!(v2.version(), Some("2"));

    let fetch_v1 = lambda
        .get_function_configuration()
        .function_name(&fn_name)
        .qualifier("1")
        .send()
        .await
        .unwrap();
    assert_eq!(fetch_v1.description(), Some("snapshot-v1"));
    assert_eq!(
        fetch_v1.environment().unwrap().variables().unwrap()["VER"],
        "one"
    );

    let fetch_v2 = lambda
        .get_function_configuration()
        .function_name(&fn_name)
        .qualifier("2")
        .send()
        .await
        .unwrap();
    assert_eq!(fetch_v2.description(), Some("snapshot-v2"));
    assert_eq!(
        fetch_v2.environment().unwrap().variables().unwrap()["VER"],
        "two"
    );
}

#[tokio::test]
async fn e2e_937_lambda_publish_version_with_matching_and_stale_revision_id() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("pub-rev");
    let (_, rev1) = create_basic_function(&lambda, &fn_name).await;

    let path = format!("/2015-03-31/functions/{fn_name}/versions");
    let (st_bad, _) = srv
        .rest_json(
            "lambda",
            Method::POST,
            &path,
            Some(&json!({ "RevisionId": "wrong-revision-id" })),
        )
        .await;
    assert_eq!(st_bad, StatusCode::PRECONDITION_FAILED);

    let v1 = lambda
        .publish_version()
        .function_name(&fn_name)
        .revision_id(&rev1)
        .send()
        .await
        .unwrap();
    assert_eq!(v1.version(), Some("1"));
}

#[tokio::test]
async fn e2e_938_lambda_list_versions_by_function_pagination_marker() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("ver-page");
    let _ = create_basic_function(&lambda, &fn_name).await;

    for i in 1..=4 {
        lambda
            .publish_version()
            .function_name(&fn_name)
            .description(format!("v{i}"))
            .send()
            .await
            .unwrap();
    }

    let mut all_versions = Vec::new();
    let mut marker: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut req = lambda
            .list_versions_by_function()
            .function_name(&fn_name)
            .max_items(2);
        if let Some(ref m) = marker {
            req = req.marker(m);
        }
        let resp = req.send().await.unwrap();
        pages += 1;
        for v in resp.versions() {
            if let Some(num) = v.version() {
                all_versions.push(num.to_owned());
            }
        }
        marker = resp.next_marker().map(str::to_owned);
        if marker.is_none() {
            break;
        }
    }

    assert!(pages >= 3, "expected paginated responses, got {pages}");
    assert_eq!(all_versions.len(), 5);
    for expected in ["$LATEST", "1", "2", "3", "4"] {
        assert!(all_versions.contains(&expected.to_owned()));
    }
}

#[tokio::test]
async fn e2e_939_lambda_list_functions_pagination_marker() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let mut expected_names = Vec::new();
    for i in 0..5 {
        let name = uid(&format!("lfn-{i}"));
        let _ = create_basic_function(&lambda, &name).await;
        expected_names.push(name);
    }

    let mut seen = Vec::new();
    let mut marker: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut req = lambda.list_functions().max_items(2);
        if let Some(ref m) = marker {
            req = req.marker(m);
        }
        let resp = req.send().await.unwrap();
        pages += 1;
        for f in resp.functions() {
            if let Some(n) = f.function_name() {
                seen.push(n.to_owned());
            }
        }
        marker = resp.next_marker().map(str::to_owned);
        if marker.is_none() {
            break;
        }
    }

    assert!(pages >= 3);
    assert_eq!(seen.len(), 5);
    for name in &expected_names {
        assert!(seen.contains(name), "missing {name} in {seen:?}");
    }
}

#[tokio::test]
async fn e2e_940_lambda_alias_crud_with_routing_config_weights() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("alias-rc");
    let _ = create_basic_function(&lambda, &fn_name).await;

    let _ = lambda
        .publish_version()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    let _ = lambda
        .publish_version()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();

    let created = lambda
        .create_alias()
        .function_name(&fn_name)
        .name("canary")
        .function_version("1")
        .description("25% traffic to v2")
        .routing_config(
            AliasRoutingConfiguration::builder()
                .additional_version_weights("2", 0.25)
                .build(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(created.name(), Some("canary"));
    assert_eq!(created.function_version(), Some("1"));
    let w = created
        .routing_config()
        .unwrap()
        .additional_version_weights()
        .unwrap();
    assert_eq!(w.get("2"), Some(&0.25));

    let fetched = lambda
        .get_alias()
        .function_name(&fn_name)
        .name("canary")
        .send()
        .await
        .unwrap();
    assert_eq!(
        fetched
            .routing_config()
            .unwrap()
            .additional_version_weights()
            .unwrap()
            .get("2"),
        Some(&0.25)
    );

    let updated = lambda
        .update_alias()
        .function_name(&fn_name)
        .name("canary")
        .function_version("2")
        .description("10% back to v1")
        .routing_config(
            AliasRoutingConfiguration::builder()
                .additional_version_weights("1", 0.1)
                .build(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(updated.function_version(), Some("2"));
    assert_eq!(
        updated
            .routing_config()
            .unwrap()
            .additional_version_weights()
            .unwrap()
            .get("1"),
        Some(&0.1)
    );

    let listed = lambda
        .list_aliases()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.aliases().len(), 1);
    assert_eq!(listed.aliases()[0].name(), Some("canary"));

    lambda
        .delete_alias()
        .function_name(&fn_name)
        .name("canary")
        .send()
        .await
        .unwrap();
    let listed_after = lambda
        .list_aliases()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert!(listed_after.aliases().is_empty());
}

#[tokio::test]
async fn e2e_941_lambda_alias_duplicate_name_conflict_and_missing_version_404() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("alias-err");
    let _ = create_basic_function(&lambda, &fn_name).await;
    let _ = lambda
        .publish_version()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();

    lambda
        .create_alias()
        .function_name(&fn_name)
        .name("prod")
        .function_version("1")
        .send()
        .await
        .unwrap();

    let path = format!("/2015-03-31/functions/{fn_name}/aliases");
    let (st_dup, _) = srv
        .rest_json(
            "lambda",
            Method::POST,
            &path,
            Some(&json!({ "Name": "prod", "FunctionVersion": "1" })),
        )
        .await;
    assert_eq!(st_dup, StatusCode::CONFLICT);

    let (st_missing_ver, _) = srv
        .rest_json(
            "lambda",
            Method::POST,
            &path,
            Some(&json!({ "Name": "bad-target", "FunctionVersion": "99" })),
        )
        .await;
    assert_eq!(st_missing_ver, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_942_lambda_delete_specific_version_by_qualifier_preserves_latest() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("del-ver");
    let _ = create_basic_function(&lambda, &fn_name).await;

    let _ = lambda
        .publish_version()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    let _ = lambda
        .publish_version()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();

    lambda
        .delete_function()
        .function_name(&fn_name)
        .qualifier("1")
        .send()
        .await
        .unwrap();

    assert!(
        lambda
            .get_function()
            .function_name(&fn_name)
            .qualifier("1")
            .send()
            .await
            .is_err()
    );
    let v2 = lambda
        .get_function()
        .function_name(&fn_name)
        .qualifier("2")
        .send()
        .await
        .unwrap();
    assert_eq!(v2.configuration().unwrap().version(), Some("2"));
    let latest = lambda
        .get_function()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(latest.configuration().unwrap().version(), Some("$LATEST"));
}

#[tokio::test]
async fn e2e_943_lambda_get_account_settings_reflects_function_count_and_limits() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let before = lambda.get_account_settings().send().await.unwrap();
    let limit = before.account_limit().unwrap();
    assert!(limit.total_code_size() > 0);
    assert!(limit.concurrent_executions() > 0);
    let initial_count = before.account_usage().unwrap().function_count();

    let _ = create_basic_function(&lambda, &uid("acct-a")).await;
    let _ = create_basic_function(&lambda, &uid("acct-b")).await;

    let after = lambda.get_account_settings().send().await.unwrap();
    let usage = after.account_usage().unwrap();
    assert_eq!(usage.function_count(), initial_count + 2);
    assert!(usage.total_code_size() > 0);
}

#[tokio::test]
async fn e2e_944_lambda_get_function_code_signing_config_and_arn_lookup() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("arn-lookup");
    let (fn_arn, _) = create_basic_function(&lambda, &fn_name).await;

    let csc = lambda
        .get_function_code_signing_config()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(csc.function_name(), fn_name.as_str());

    let by_arn = lambda
        .get_function()
        .function_name(&fn_arn)
        .send()
        .await
        .unwrap();
    assert_eq!(
        by_arn.configuration().unwrap().function_arn(),
        Some(fn_arn.as_str())
    );
}

#[tokio::test]
async fn e2e_945_lambda_delete_function_404_on_subsequent_reads_and_updates() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("del-404");
    let _ = create_basic_function(&lambda, &fn_name).await;

    lambda
        .delete_function()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();

    let base = format!("/2015-03-31/functions/{fn_name}");
    let (st_get, _) = srv.rest_json("lambda", Method::GET, &base, None).await;
    assert_eq!(st_get, StatusCode::NOT_FOUND);

    let (st_cfg, _) = srv
        .rest_json(
            "lambda",
            Method::GET,
            &format!("{base}/configuration"),
            None,
        )
        .await;
    assert_eq!(st_cfg, StatusCode::NOT_FOUND);

    let (st_upd, _) = srv
        .rest_json(
            "lambda",
            Method::PUT,
            &format!("{base}/configuration"),
            Some(&json!({ "Timeout": 10 })),
        )
        .await;
    assert_eq!(st_upd, StatusCode::NOT_FOUND);

    let (st_del2, _) = srv.rest_json("lambda", Method::DELETE, &base, None).await;
    assert_eq!(st_del2, StatusCode::NOT_FOUND);
}
