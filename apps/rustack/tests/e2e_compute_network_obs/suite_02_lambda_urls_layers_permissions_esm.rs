//! Suite 02: Lambda Function URLs, Event Invoke Configs, Concurrency, Layers,
//! Resource Policies, Tags & Event Source Mappings (21 tests: e2e_946..e2e_966).

use aws_sdk_lambda::{
    primitives::Blob,
    types::{
        Architecture, Cors, DestinationConfig, EventSourcePosition, Filter, FilterCriteria,
        FunctionCode, FunctionUrlAuthType, InvokeMode, LayerVersionContentInput, OnFailure,
        OnSuccess, Runtime,
    },
};
use aws_sdk_sqs::types::QueueAttributeName;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::{TestServer, minimal_lambda_zip, uid};

async fn create_fn(lambda: &aws_sdk_lambda::Client, name: &str) -> String {
    lambda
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
        .expect("create_function")
        .function_arn()
        .unwrap()
        .to_owned()
}

async fn create_sqs_arn(sqs: &aws_sdk_sqs::Client, prefix: &str) -> String {
    let url = sqs
        .create_queue()
        .queue_name(uid(prefix))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    sqs.get_queue_attributes()
        .queue_url(&url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone()
}

#[tokio::test]
async fn e2e_946_lambda_function_url_create_get_delete_auth_none() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("url-none");
    let fn_arn = create_fn(&lambda, &fn_name).await;

    let created = lambda
        .create_function_url_config()
        .function_name(&fn_name)
        .auth_type(FunctionUrlAuthType::None)
        .send()
        .await
        .unwrap();
    assert_eq!(created.auth_type(), &FunctionUrlAuthType::None);
    assert_eq!(created.function_arn(), fn_arn.as_str());
    assert!(created.function_url().starts_with("http"));
    assert!(!created.creation_time().is_empty());

    let fetched = lambda
        .get_function_url_config()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.function_url(), created.function_url());

    lambda
        .delete_function_url_config()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();

    let path = format!("/2021-10-31/functions/{fn_name}/url");
    let (st, _) = srv.rest_json("lambda", Method::GET, &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_947_lambda_function_url_cors_and_invoke_mode_response_stream() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("url-cors");
    let _ = create_fn(&lambda, &fn_name).await;

    let created = lambda
        .create_function_url_config()
        .function_name(&fn_name)
        .auth_type(FunctionUrlAuthType::AwsIam)
        .invoke_mode(InvokeMode::ResponseStream)
        .cors(
            Cors::builder()
                .allow_credentials(true)
                .allow_origins("https://app.example.test")
                .allow_methods("GET")
                .allow_methods("POST")
                .allow_headers("x-api-key")
                .expose_headers("x-req-id")
                .max_age(600)
                .build(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(created.auth_type(), &FunctionUrlAuthType::AwsIam);
    assert_eq!(created.invoke_mode(), Some(&InvokeMode::ResponseStream));
    let cors = created.cors().unwrap();
    assert_eq!(cors.allow_credentials(), Some(true));
    assert_eq!(cors.max_age(), Some(600));
    assert_eq!(cors.allow_origins(), &["https://app.example.test"]);
    assert_eq!(cors.expose_headers(), &["x-req-id"]);

    let updated = lambda
        .update_function_url_config()
        .function_name(&fn_name)
        .invoke_mode(InvokeMode::Buffered)
        .send()
        .await
        .unwrap();
    assert_eq!(updated.invoke_mode(), Some(&InvokeMode::Buffered));
}

#[tokio::test]
async fn e2e_948_lambda_function_url_list_with_alias_qualifier() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("url-list");
    let _ = create_fn(&lambda, &fn_name).await;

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

    lambda
        .create_function_url_config()
        .function_name(&fn_name)
        .auth_type(FunctionUrlAuthType::None)
        .send()
        .await
        .unwrap();
    lambda
        .create_function_url_config()
        .function_name(&fn_name)
        .qualifier("prod")
        .auth_type(FunctionUrlAuthType::AwsIam)
        .send()
        .await
        .unwrap();

    let listed = lambda
        .list_function_url_configs()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.function_url_configs().len(), 2);
}

#[tokio::test]
async fn e2e_949_lambda_function_url_duplicate_conflict_409() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("url-dup");
    let _ = create_fn(&lambda, &fn_name).await;

    lambda
        .create_function_url_config()
        .function_name(&fn_name)
        .auth_type(FunctionUrlAuthType::None)
        .send()
        .await
        .unwrap();

    let path = format!("/2021-10-31/functions/{fn_name}/url");
    let (st, _) = srv
        .rest_json(
            "lambda",
            Method::POST,
            &path,
            Some(&json!({ "AuthType": "NONE" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
}

#[tokio::test]
async fn e2e_950_lambda_event_invoke_config_put_get_update_delete() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("eic-crud");
    let _ = create_fn(&lambda, &fn_name).await;

    let ok_dest = "arn:aws:sqs:us-east-1:000000000000:ok-q";
    let err_dest = "arn:aws:sqs:us-east-1:000000000000:err-q";
    let put = lambda
        .put_function_event_invoke_config()
        .function_name(&fn_name)
        .maximum_retry_attempts(1)
        .maximum_event_age_in_seconds(120)
        .destination_config(
            DestinationConfig::builder()
                .on_success(OnSuccess::builder().destination(ok_dest).build())
                .on_failure(OnFailure::builder().destination(err_dest).build())
                .build(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(put.maximum_retry_attempts(), Some(1));
    assert_eq!(put.maximum_event_age_in_seconds(), Some(120));

    let got = lambda
        .get_function_event_invoke_config()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(
        got.destination_config()
            .unwrap()
            .on_success()
            .unwrap()
            .destination(),
        Some(ok_dest)
    );
    assert_eq!(
        got.destination_config()
            .unwrap()
            .on_failure()
            .unwrap()
            .destination(),
        Some(err_dest)
    );

    let updated = lambda
        .update_function_event_invoke_config()
        .function_name(&fn_name)
        .maximum_retry_attempts(0)
        .maximum_event_age_in_seconds(60)
        .send()
        .await
        .unwrap();
    assert_eq!(updated.maximum_retry_attempts(), Some(0));
    assert_eq!(updated.maximum_event_age_in_seconds(), Some(60));

    lambda
        .delete_function_event_invoke_config()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();

    let path = format!("/2019-09-25/functions/{fn_name}/event-invoke-config");
    let (st, _) = srv.rest_json("lambda", Method::GET, &path, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_951_lambda_event_invoke_config_list_across_qualifiers() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("eic-list");
    let _ = create_fn(&lambda, &fn_name).await;

    let _ = lambda
        .publish_version()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    lambda
        .create_alias()
        .function_name(&fn_name)
        .name("staging")
        .function_version("1")
        .send()
        .await
        .unwrap();

    lambda
        .put_function_event_invoke_config()
        .function_name(&fn_name)
        .maximum_retry_attempts(2)
        .send()
        .await
        .unwrap();
    lambda
        .put_function_event_invoke_config()
        .function_name(&fn_name)
        .qualifier("staging")
        .maximum_retry_attempts(0)
        .send()
        .await
        .unwrap();

    let listed = lambda
        .list_function_event_invoke_configs()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.function_event_invoke_configs().len(), 2);
}

#[tokio::test]
async fn e2e_952_lambda_concurrency_put_get_update_delete_lifecycle() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("conc-lc");
    let _ = create_fn(&lambda, &fn_name).await;

    let p1 = lambda
        .put_function_concurrency()
        .function_name(&fn_name)
        .reserved_concurrent_executions(25)
        .send()
        .await
        .unwrap();
    assert_eq!(p1.reserved_concurrent_executions(), Some(25));

    let g1 = lambda
        .get_function_concurrency()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(g1.reserved_concurrent_executions(), Some(25));

    let p2 = lambda
        .put_function_concurrency()
        .function_name(&fn_name)
        .reserved_concurrent_executions(0)
        .send()
        .await
        .unwrap();
    assert_eq!(p2.reserved_concurrent_executions(), Some(0));

    lambda
        .delete_function_concurrency()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    let g2 = lambda
        .get_function_concurrency()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(g2.reserved_concurrent_executions(), None);
}

#[tokio::test]
async fn e2e_953_lambda_layer_publish_get_by_version_and_by_arn() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let layer_name = uid("my-layer");
    let zip = minimal_lambda_zip();

    let pub_out = lambda
        .publish_layer_version()
        .layer_name(&layer_name)
        .description("shared utils")
        .compatible_runtimes(Runtime::Nodejs20x)
        .compatible_runtimes(Runtime::Python312)
        .compatible_architectures(Architecture::Arm64)
        .license_info("MIT")
        .content(
            LayerVersionContentInput::builder()
                .zip_file(Blob::new(zip.clone()))
                .build(),
        )
        .send()
        .await
        .unwrap();

    assert_eq!(pub_out.version(), 1);
    assert_eq!(pub_out.description(), Some("shared utils"));
    assert_eq!(pub_out.license_info(), Some("MIT"));
    assert_eq!(pub_out.content().unwrap().code_size(), zip.len() as i64);
    let lva = pub_out.layer_version_arn().unwrap().to_owned();

    let by_ver = lambda
        .get_layer_version()
        .layer_name(&layer_name)
        .version_number(1)
        .send()
        .await
        .unwrap();
    assert_eq!(by_ver.layer_version_arn(), Some(lva.as_str()));
    assert_eq!(by_ver.compatible_runtimes().len(), 2);
    assert_eq!(by_ver.compatible_architectures(), &[Architecture::Arm64]);

    let by_arn = lambda
        .get_layer_version_by_arn()
        .arn(&lva)
        .send()
        .await
        .unwrap();
    assert_eq!(by_arn.version(), 1);
    assert_eq!(by_arn.description(), Some("shared utils"));
}

#[tokio::test]
async fn e2e_954_lambda_layer_sequential_versions_and_list_layer_versions() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let layer_name = uid("seq-layer");

    for i in 1..=3 {
        let out = lambda
            .publish_layer_version()
            .layer_name(&layer_name)
            .description(format!("rev-{i}"))
            .content(
                LayerVersionContentInput::builder()
                    .zip_file(Blob::new(minimal_lambda_zip()))
                    .build(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(out.version(), i);
    }

    let mut versions = Vec::new();
    let mut marker: Option<String> = None;
    loop {
        let mut req = lambda
            .list_layer_versions()
            .layer_name(&layer_name)
            .max_items(2);
        if let Some(ref m) = marker {
            req = req.marker(m);
        }
        let resp = req.send().await.unwrap();
        for lv in resp.layer_versions() {
            versions.push(lv.version());
        }
        marker = resp.next_marker().map(str::to_owned);
        if marker.is_none() {
            break;
        }
    }
    versions.sort_unstable();
    assert_eq!(versions, vec![1, 2, 3]);
}

#[tokio::test]
async fn e2e_955_lambda_list_layers_across_multiple_layers_with_latest_version() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let l1 = uid("layer-a");
    let l2 = uid("layer-b");

    for _ in 0..2 {
        lambda
            .publish_layer_version()
            .layer_name(&l1)
            .content(
                LayerVersionContentInput::builder()
                    .zip_file(Blob::new(minimal_lambda_zip()))
                    .build(),
            )
            .send()
            .await
            .unwrap();
    }
    lambda
        .publish_layer_version()
        .layer_name(&l2)
        .content(
            LayerVersionContentInput::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();

    let listed = lambda.list_layers().send().await.unwrap();
    let item1 = listed
        .layers()
        .iter()
        .find(|l| l.layer_name() == Some(l1.as_str()))
        .expect("layer-a present");
    assert_eq!(item1.latest_matching_version().unwrap().version(), 2);

    let item2 = listed
        .layers()
        .iter()
        .find(|l| l.layer_name() == Some(l2.as_str()))
        .expect("layer-b present");
    assert_eq!(item2.latest_matching_version().unwrap().version(), 1);
}

#[tokio::test]
async fn e2e_956_lambda_delete_layer_version_and_idempotent_redelete() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let layer_name = uid("del-layer");

    for _ in 0..2 {
        lambda
            .publish_layer_version()
            .layer_name(&layer_name)
            .content(
                LayerVersionContentInput::builder()
                    .zip_file(Blob::new(minimal_lambda_zip()))
                    .build(),
            )
            .send()
            .await
            .unwrap();
    }

    lambda
        .delete_layer_version()
        .layer_name(&layer_name)
        .version_number(1)
        .send()
        .await
        .unwrap();

    assert!(
        lambda
            .get_layer_version()
            .layer_name(&layer_name)
            .version_number(1)
            .send()
            .await
            .is_err()
    );
    let v2 = lambda
        .get_layer_version()
        .layer_name(&layer_name)
        .version_number(2)
        .send()
        .await
        .unwrap();
    assert_eq!(v2.version(), 2);

    // AWS DeleteLayerVersion is idempotent on already-deleted versions.
    lambda
        .delete_layer_version()
        .layer_name(&layer_name)
        .version_number(1)
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn e2e_957_lambda_layer_version_permission_add_get_remove_lifecycle() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let layer_name = uid("perm-layer");

    lambda
        .publish_layer_version()
        .layer_name(&layer_name)
        .content(
            LayerVersionContentInput::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();

    let added = lambda
        .add_layer_version_permission()
        .layer_name(&layer_name)
        .version_number(1)
        .statement_id("allow-acct")
        .action("lambda:GetLayerVersion")
        .principal("111122223333")
        .send()
        .await
        .unwrap();
    assert!(added.statement().unwrap().contains("allow-acct"));

    let policy = lambda
        .get_layer_version_policy()
        .layer_name(&layer_name)
        .version_number(1)
        .send()
        .await
        .unwrap();
    let doc: Value = serde_json::from_str(policy.policy().unwrap()).unwrap();
    assert_eq!(doc["Statement"].as_array().unwrap().len(), 1);
    assert_eq!(doc["Statement"][0]["Sid"], "allow-acct");

    lambda
        .remove_layer_version_permission()
        .layer_name(&layer_name)
        .version_number(1)
        .statement_id("allow-acct")
        .send()
        .await
        .unwrap();

    assert!(
        lambda
            .get_layer_version_policy()
            .layer_name(&layer_name)
            .version_number(1)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_958_lambda_layer_version_permission_duplicate_conflict_and_missing_remove() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let layer_name = uid("perm-l-err");

    lambda
        .publish_layer_version()
        .layer_name(&layer_name)
        .content(
            LayerVersionContentInput::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();

    lambda
        .add_layer_version_permission()
        .layer_name(&layer_name)
        .version_number(1)
        .statement_id("dup-sid")
        .action("lambda:GetLayerVersion")
        .principal("*")
        .send()
        .await
        .unwrap();

    let path = format!("/2018-10-31/layers/{layer_name}/versions/1/policy");
    let (st_dup, _) = srv
        .rest_json(
            "lambda",
            Method::POST,
            &path,
            Some(&json!({
                "StatementId": "dup-sid",
                "Action": "lambda:GetLayerVersion",
                "Principal": "*"
            })),
        )
        .await;
    assert_eq!(st_dup, StatusCode::CONFLICT);

    let (st_miss, _) = srv
        .rest_json(
            "lambda",
            Method::DELETE,
            &format!("{path}/no-such-sid"),
            None,
        )
        .await;
    assert_eq!(st_miss, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_959_lambda_function_permission_add_multiple_get_policy_and_remove() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("perm-multi");
    let _ = create_fn(&lambda, &fn_name).await;

    lambda
        .add_permission()
        .function_name(&fn_name)
        .statement_id("s3-invoke")
        .action("lambda:InvokeFunction")
        .principal("s3.amazonaws.com")
        .source_arn("arn:aws:s3:::my-bucket")
        .send()
        .await
        .unwrap();
    lambda
        .add_permission()
        .function_name(&fn_name)
        .statement_id("apigw-invoke")
        .action("lambda:InvokeFunction")
        .principal("apigateway.amazonaws.com")
        .send()
        .await
        .unwrap();

    let pol = lambda
        .get_policy()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    let doc: Value = serde_json::from_str(pol.policy().unwrap()).unwrap();
    assert_eq!(doc["Statement"].as_array().unwrap().len(), 2);

    lambda
        .remove_permission()
        .function_name(&fn_name)
        .statement_id("s3-invoke")
        .send()
        .await
        .unwrap();

    let pol2 = lambda
        .get_policy()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    let doc2: Value = serde_json::from_str(pol2.policy().unwrap()).unwrap();
    let stmts = doc2["Statement"].as_array().unwrap();
    assert_eq!(stmts.len(), 1);
    assert_eq!(stmts[0]["Sid"], "apigw-invoke");
}

#[tokio::test]
async fn e2e_960_lambda_function_permission_duplicate_sid_409_and_missing_404() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("perm-409");
    let _ = create_fn(&lambda, &fn_name).await;

    lambda
        .add_permission()
        .function_name(&fn_name)
        .statement_id("sid-1")
        .action("lambda:InvokeFunction")
        .principal("events.amazonaws.com")
        .send()
        .await
        .unwrap();

    let path = format!("/2015-03-31/functions/{fn_name}/policy");
    let (st_dup, _) = srv
        .rest_json(
            "lambda",
            Method::POST,
            &path,
            Some(&json!({
                "StatementId": "sid-1",
                "Action": "lambda:InvokeFunction",
                "Principal": "events.amazonaws.com"
            })),
        )
        .await;
    assert_eq!(st_dup, StatusCode::CONFLICT);

    let (st_miss, _) = srv
        .rest_json(
            "lambda",
            Method::DELETE,
            &format!("{path}/absent-sid"),
            None,
        )
        .await;
    assert_eq!(st_miss, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_961_lambda_tags_create_tag_untag_list_merge_overwrite() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("tags-merge");

    let created = lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/exec")
        .handler("index.handler")
        .tags("env", "dev")
        .tags("owner", "alice")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();
    let arn = created.function_arn().unwrap().to_owned();

    lambda
        .tag_resource()
        .resource(&arn)
        .tags("env", "prod")
        .tags("cost", "cc-42")
        .send()
        .await
        .unwrap();

    lambda
        .untag_resource()
        .resource(&arn)
        .tag_keys("owner")
        .send()
        .await
        .unwrap();

    let tags = lambda
        .list_tags()
        .resource(&arn)
        .send()
        .await
        .unwrap()
        .tags()
        .cloned()
        .unwrap_or_default();
    assert_eq!(tags.len(), 2);
    assert_eq!(tags.get("env").map(String::as_str), Some("prod"));
    assert_eq!(tags.get("cost").map(String::as_str), Some("cc-42"));
    assert!(!tags.contains_key("owner"));
}

#[tokio::test]
async fn e2e_962_lambda_esm_create_get_update_delete_full_fields() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let sqs = srv.sqs();

    let q_arn = create_sqs_arn(&sqs, "esm-full-q").await;
    let fn_name = uid("esm-full-fn");
    let _ = create_fn(&lambda, &fn_name).await;

    let created = lambda
        .create_event_source_mapping()
        .event_source_arn(&q_arn)
        .function_name(&fn_name)
        .batch_size(5)
        .maximum_batching_window_in_seconds(3)
        .enabled(false)
        .filter_criteria(
            FilterCriteria::builder()
                .filters(
                    Filter::builder()
                        .pattern(r#"{"body":{"type":["order"]}}"#)
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();
    let uuid = created.uuid().unwrap().to_owned();
    assert_eq!(created.batch_size(), Some(5));
    assert_eq!(created.maximum_batching_window_in_seconds(), Some(3));
    assert_eq!(created.state(), Some("Disabled"));

    let fetched = lambda
        .get_event_source_mapping()
        .uuid(&uuid)
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.event_source_arn(), Some(q_arn.as_str()));
    assert_eq!(fetched.filter_criteria().unwrap().filters().len(), 1);

    let updated = lambda
        .update_event_source_mapping()
        .uuid(&uuid)
        .batch_size(8)
        .enabled(true)
        .filter_criteria(
            FilterCriteria::builder()
                .filters(
                    Filter::builder()
                        .pattern(r#"{"body":{"type":["refund"]}}"#)
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(updated.batch_size(), Some(8));
    assert_eq!(updated.state(), Some("Enabled"));

    let deleted = lambda
        .delete_event_source_mapping()
        .uuid(&uuid)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.state(), Some("Deleting"));

    assert!(
        lambda
            .get_event_source_mapping()
            .uuid(&uuid)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_963_lambda_esm_kinesis_starting_position_and_retry_fields() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let stream_name = uid("esm-kin");
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream_name, "ShardCount": 1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": stream_name }),
        )
        .await;
    let stream_arn = desc["StreamDescriptionSummary"]["StreamARN"]
        .as_str()
        .unwrap()
        .to_owned();

    let fn_name = uid("esm-kin-fn");
    let _ = create_fn(&lambda, &fn_name).await;

    let created = lambda
        .create_event_source_mapping()
        .event_source_arn(&stream_arn)
        .function_name(&fn_name)
        .starting_position(EventSourcePosition::TrimHorizon)
        .batch_size(50)
        .enabled(false)
        .maximum_record_age_in_seconds(3600)
        .bisect_batch_on_function_error(true)
        .maximum_retry_attempts(3)
        .parallelization_factor(2)
        .send()
        .await
        .unwrap();

    assert_eq!(created.batch_size(), Some(50));
    assert_eq!(created.maximum_record_age_in_seconds(), Some(3600));
    assert_eq!(created.bisect_batch_on_function_error(), Some(true));
    assert_eq!(created.maximum_retry_attempts(), Some(3));
    assert_eq!(created.parallelization_factor(), Some(2));
}

#[tokio::test]
async fn e2e_964_lambda_esm_list_filter_by_function_and_event_source_arn() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let sqs = srv.sqs();

    let q1 = create_sqs_arn(&sqs, "esm-f1").await;
    let q2 = create_sqs_arn(&sqs, "esm-f2").await;
    let f1 = uid("esm-fn1");
    let f2 = uid("esm-fn2");
    let _ = create_fn(&lambda, &f1).await;
    let _ = create_fn(&lambda, &f2).await;

    lambda
        .create_event_source_mapping()
        .event_source_arn(&q1)
        .function_name(&f1)
        .enabled(false)
        .send()
        .await
        .unwrap();
    lambda
        .create_event_source_mapping()
        .event_source_arn(&q2)
        .function_name(&f2)
        .enabled(false)
        .send()
        .await
        .unwrap();

    let by_fn = lambda
        .list_event_source_mappings()
        .function_name(&f1)
        .send()
        .await
        .unwrap();
    assert_eq!(by_fn.event_source_mappings().len(), 1);
    assert_eq!(
        by_fn.event_source_mappings()[0].event_source_arn(),
        Some(q1.as_str())
    );

    let by_src = lambda
        .list_event_source_mappings()
        .event_source_arn(&q2)
        .send()
        .await
        .unwrap();
    assert_eq!(by_src.event_source_mappings().len(), 1);
    assert!(
        by_src.event_source_mappings()[0]
            .function_arn()
            .unwrap()
            .ends_with(&f2)
    );
}

#[tokio::test]
async fn e2e_965_lambda_esm_missing_function_and_missing_uuid_404() {
    let srv = TestServer::spawn().await;
    let (st_fn, _) = srv
        .rest_json(
            "lambda",
            Method::POST,
            "/2015-03-31/event-source-mappings",
            Some(&json!({
                "EventSourceArn": "arn:aws:sqs:us-east-1:000000000000:ghost-q",
                "FunctionName": "nonexistent-lambda-fn"
            })),
        )
        .await;
    assert_eq!(st_fn, StatusCode::NOT_FOUND);

    let bogus_path = "/2015-03-31/event-source-mappings/00000000-0000-0000-0000-000000000099";
    let (st_get, _) = srv.rest_json("lambda", Method::GET, bogus_path, None).await;
    assert_eq!(st_get, StatusCode::NOT_FOUND);

    let (st_upd, _) = srv
        .rest_json(
            "lambda",
            Method::PUT,
            bogus_path,
            Some(&json!({ "BatchSize": 5 })),
        )
        .await;
    assert_eq!(st_upd, StatusCode::NOT_FOUND);

    let (st_del, _) = srv
        .rest_json("lambda", Method::DELETE, bogus_path, None)
        .await;
    assert_eq!(st_del, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_966_lambda_attach_published_layer_to_function_configuration() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let layer_name = uid("attach-layer");

    let lv1 = lambda
        .publish_layer_version()
        .layer_name(&layer_name)
        .content(
            LayerVersionContentInput::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap()
        .layer_version_arn()
        .unwrap()
        .to_owned();
    let lv2 = lambda
        .publish_layer_version()
        .layer_name(&layer_name)
        .content(
            LayerVersionContentInput::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap()
        .layer_version_arn()
        .unwrap()
        .to_owned();

    let fn_name = uid("fn-layer-upd");
    let created = lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/exec")
        .handler("index.handler")
        .layers(&lv1)
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(created.layers()[0].arn(), Some(lv1.as_str()));

    let updated = lambda
        .update_function_configuration()
        .function_name(&fn_name)
        .layers(&lv2)
        .send()
        .await
        .unwrap();
    assert_eq!(updated.layers().len(), 1);
    assert_eq!(updated.layers()[0].arn(), Some(lv2.as_str()));
}
