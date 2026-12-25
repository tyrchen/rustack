//! Suite 17: Lambda Lifecycle/Permissions/Concurrency/Destinations/Logs Sink,
//! Kinesis Split/Merge/Retention & CloudWatch Dimensions/Alarms/Log Filters (18 tests:
//! e2e_163..e2e_180).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_sdk_lambda::{
    primitives::Blob,
    types::{
        DestinationConfig, Environment, FunctionCode, InvocationType, OnFailure, OnSuccess, Runtime,
    },
};
use aws_sdk_sqs::types::QueueAttributeName;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use http::StatusCode;
use serde_json::json;

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

#[tokio::test]
async fn e2e_163_lambda_update_code_list_functions_versions_and_aliases() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("updcode");

    let c = lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();
    let sha1 = c.code_sha256().unwrap().to_owned();

    // Publish version 1 + alias
    let v1 = lambda
        .publish_version()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    lambda
        .create_alias()
        .function_name(&fn_name)
        .name("v1")
        .function_version(v1.version().unwrap())
        .send()
        .await
        .unwrap();

    // UpdateFunctionCode with altered bytes changes CodeSha256
    let mut modified_zip = minimal_lambda_zip();
    modified_zip.extend_from_slice(b"extra-comment");
    let u = lambda
        .update_function_code()
        .function_name(&fn_name)
        .zip_file(Blob::new(modified_zip))
        .send()
        .await
        .unwrap();
    assert_ne!(u.code_sha256().unwrap(), sha1);

    let fns = lambda.list_functions().send().await.unwrap();
    assert!(
        fns.functions()
            .iter()
            .any(|f| f.function_name() == Some(fn_name.as_str()))
    );
    let vers = lambda
        .list_versions_by_function()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert!(vers.versions().len() >= 2);
    let aliases = lambda
        .list_aliases()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(aliases.aliases().len(), 1);
}

#[tokio::test]
async fn e2e_164_lambda_add_get_remove_permission_resource_policy() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("permfn");

    lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();

    lambda
        .add_permission()
        .function_name(&fn_name)
        .statement_id("allow-s3")
        .action("lambda:InvokeFunction")
        .principal("s3.amazonaws.com")
        .send()
        .await
        .unwrap();

    let pol = lambda
        .get_policy()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert!(pol.policy().unwrap().contains("allow-s3"));

    lambda
        .remove_permission()
        .function_name(&fn_name)
        .statement_id("allow-s3")
        .send()
        .await
        .unwrap();

    let pol_after = lambda.get_policy().function_name(&fn_name).send().await;
    assert!(
        pol_after.is_err()
            || !pol_after
                .unwrap()
                .policy()
                .unwrap_or("")
                .contains("allow-s3")
    );
}

#[tokio::test]
async fn e2e_165_lambda_reserved_concurrency_put_get_delete() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("concfn");

    lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();

    let put = lambda
        .put_function_concurrency()
        .function_name(&fn_name)
        .reserved_concurrent_executions(15)
        .send()
        .await
        .unwrap();
    assert_eq!(put.reserved_concurrent_executions(), Some(15));

    let got = lambda
        .get_function_concurrency()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(got.reserved_concurrent_executions(), Some(15));

    lambda
        .delete_function_concurrency()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    let cleared = lambda
        .get_function_concurrency()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(cleared.reserved_concurrent_executions(), None);
}

#[tokio::test]
async fn e2e_166_lambda_duplicate_create_conflict_and_delete_cleanup() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("dupfn");

    lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();

    // Duplicate create rejected
    let dup = lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await;
    assert!(dup.is_err());

    // Delete -> GetFunction returns 404
    lambda
        .delete_function()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert!(
        lambda
            .get_function()
            .function_name(&fn_name)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_167_lambda_esm_update_disable_enable_and_delete() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let lambda = srv.lambda();

    let q_url = sqs
        .create_queue()
        .queue_name(uid("esmtog"))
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

    let (dev_url, captured, _task) =
        spawn_mock_http_server(|_req| (200, vec![], json!({"ok": true}).to_string())).await;

    let fn_name = uid("esmtog-fn");
    lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", &dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap();

    // Create ESM disabled -> messages stay in queue
    let esm = lambda
        .create_event_source_mapping()
        .event_source_arn(&q_arn)
        .function_name(&fn_name)
        .enabled(false)
        .send()
        .await
        .unwrap();
    let esm_uuid = esm.uuid().unwrap().to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("wait-for-enable")
        .send()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        captured.lock().await.is_empty(),
        "disabled ESM must not consume messages"
    );

    // Enable ESM -> message is immediately polled and delivered
    lambda
        .update_event_source_mapping()
        .uuid(&esm_uuid)
        .enabled(true)
        .send()
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while captured.lock().await.is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        captured
            .lock()
            .await
            .iter()
            .any(|r| r.body.contains("wait-for-enable"))
    );

    lambda
        .delete_event_source_mapping()
        .uuid(&esm_uuid)
        .send()
        .await
        .unwrap();
    assert!(
        lambda
            .get_event_source_mapping()
            .uuid(&esm_uuid)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_168_lambda_invoke_by_alias_qualifier_and_client_context() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (dev_url, captured, _task) = spawn_mock_http_server(|req| {
        (
            200,
            vec![],
            json!({ "echo": req.body, "headerCount": req.headers.len() }).to_string(),
        )
    })
    .await;

    let fn_name = uid("qualfn");
    lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", &dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap();
    let v1 = lambda
        .publish_version()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    lambda
        .create_alias()
        .function_name(&fn_name)
        .name("live")
        .function_version(v1.version().unwrap())
        .send()
        .await
        .unwrap();

    let ctx_b64 = B64.encode(r#"{"client":{"app_title":"demo"}}"#);
    let resp = lambda
        .invoke()
        .function_name(&fn_name)
        .qualifier("live")
        .client_context(&ctx_b64)
        .payload(Blob::new(br#"{"hi":"alias"}"#.to_vec()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status_code(), 200);
    assert_eq!(captured.lock().await.len(), 1);
}

#[tokio::test]
async fn e2e_169_lambda_async_invoke_on_failure_destination_to_sqs() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let lambda = srv.lambda();

    let dlq_url = sqs
        .create_queue()
        .queue_name(uid("lam-fail-dst"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let dlq_arn = sqs
        .get_queue_attributes()
        .queue_url(&dlq_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let (dev_url, _cap, _task) = spawn_mock_http_server(|_req| {
        (
            500,
            vec![("x-amz-function-error".to_owned(), "Unhandled".to_owned())],
            json!({ "errorMessage": "boom-async-fail" }).to_string(),
        )
    })
    .await;

    let fn_name = uid("fail-dst-fn");
    lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", &dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap();

    lambda
        .put_function_event_invoke_config()
        .function_name(&fn_name)
        .maximum_retry_attempts(0)
        .destination_config(
            DestinationConfig::builder()
                .on_failure(OnFailure::builder().destination(&dlq_arn).build())
                .build(),
        )
        .send()
        .await
        .unwrap();

    let inv = lambda
        .invoke()
        .function_name(&fn_name)
        .invocation_type(InvocationType::Event)
        .payload(Blob::new(br#"{"order":"bad-1"}"#.to_vec()))
        .send()
        .await
        .unwrap();
    assert_eq!(inv.status_code(), 202);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut received = false;
    while tokio::time::Instant::now() < deadline {
        let r = sqs
            .receive_message()
            .queue_url(&dlq_url)
            .send()
            .await
            .unwrap();
        if let Some(m) = r.messages().first()
            && m.body().unwrap_or("").contains("bad-1")
        {
            received = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        received,
        "OnFailure destination SQS must receive failed async payload"
    );
}

#[tokio::test]
async fn e2e_170_lambda_async_invoke_on_success_destination_to_sqs() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let lambda = srv.lambda();

    let ok_url = sqs
        .create_queue()
        .queue_name(uid("lam-ok-dst"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let ok_arn = sqs
        .get_queue_attributes()
        .queue_url(&ok_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let (dev_url, _cap, _task) = spawn_mock_http_server(|_req| {
        (200, vec![], json!({ "computed": "success-42" }).to_string())
    })
    .await;

    let fn_name = uid("ok-dst-fn");
    lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", &dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap();

    lambda
        .put_function_event_invoke_config()
        .function_name(&fn_name)
        .destination_config(
            DestinationConfig::builder()
                .on_success(OnSuccess::builder().destination(&ok_arn).build())
                .build(),
        )
        .send()
        .await
        .unwrap();

    lambda
        .invoke()
        .function_name(&fn_name)
        .invocation_type(InvocationType::Event)
        .payload(Blob::new(br#"{"job":"ok-1"}"#.to_vec()))
        .send()
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut received = false;
    while tokio::time::Instant::now() < deadline {
        let r = sqs
            .receive_message()
            .queue_url(&ok_url)
            .send()
            .await
            .unwrap();
        if let Some(m) = r.messages().first()
            && m.body().unwrap_or("").contains("success-42")
        {
            received = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        received,
        "OnSuccess destination SQS must receive async responsePayload"
    );
}

#[tokio::test]
async fn e2e_171_kinesis_split_shard_and_describe_stream_summary() {
    let srv = TestServer::spawn().await;
    let stream = uid("ksplit");

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, shards) = srv
        .json_rpc(
            "Kinesis_20131202.ListShards",
            &json!({ "StreamName": stream }),
        )
        .await;
    let shard0 = shards["Shards"][0]["ShardId"].as_str().unwrap().to_owned();

    // Split shard0 at midpoint hash key
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.SplitShard",
            &json!({
                "StreamName": stream,
                "ShardToSplit": shard0,
                "NewStartingHashKey": "170141183460469231731687303715884105728"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, summary) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": stream }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(summary["StreamDescriptionSummary"]["OpenShardCount"], 2);
}

#[tokio::test]
async fn e2e_172_kinesis_merge_shards_and_sequence_number_iterators() {
    let srv = TestServer::spawn().await;
    let stream = uid("kmerge");

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 2 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Put 2 records to same partition key -> land in same shard
    let (st, p1) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({ "StreamName": stream, "Data": "cmVjMQ==", "PartitionKey": "fixed" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let seq1 = p1["SequenceNumber"].as_str().unwrap().to_owned();
    let shard_id = p1["ShardId"].as_str().unwrap().to_owned();

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({ "StreamName": stream, "Data": "cmVjMg==", "PartitionKey": "fixed" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // AFTER_SEQUENCE_NUMBER skips seq1 and reads only rec2
    let (st, it) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": stream,
                "ShardId": shard_id,
                "ShardIteratorType": "AFTER_SEQUENCE_NUMBER",
                "StartingSequenceNumber": seq1
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, recs) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": it["ShardIterator"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(recs["Records"].as_array().unwrap().len(), 1);
    assert_eq!(recs["Records"][0]["Data"], "cmVjMg==");

    // Merge the 2 shards into 1 open shard
    let (_, shards) = srv
        .json_rpc(
            "Kinesis_20131202.ListShards",
            &json!({ "StreamName": stream }),
        )
        .await;
    let s0 = shards["Shards"][0]["ShardId"].as_str().unwrap();
    let s1 = shards["Shards"][1]["ShardId"].as_str().unwrap();
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.MergeShards",
            &json!({ "StreamName": stream, "ShardToMerge": s0, "AdjacentShardToMerge": s1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, summary) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": stream }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(summary["StreamDescriptionSummary"]["OpenShardCount"], 1);
}

#[tokio::test]
async fn e2e_173_kinesis_retention_period_increase_decrease_and_bounds() {
    let srv = TestServer::spawn().await;
    let stream = uid("kret");

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.IncreaseStreamRetentionPeriod",
            &json!({ "StreamName": stream, "RetentionPeriodHours": 72 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": stream }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(desc["StreamDescriptionSummary"]["RetentionPeriodHours"], 72);

    // Negative: decrease below 24h rejected
    let (st_bad, _) = srv
        .json_rpc(
            "Kinesis_20131202.DecreaseStreamRetentionPeriod",
            &json!({ "StreamName": stream, "RetentionPeriodHours": 12 }),
        )
        .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    // Valid decrease back to 24h
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.DecreaseStreamRetentionPeriod",
            &json!({ "StreamName": stream, "RetentionPeriodHours": 24 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_174_kinesis_list_streams_remove_tags_and_delete_stream() {
    let srv = TestServer::spawn().await;
    let s1 = uid("kls-a");
    let s2 = uid("kls-b");
    for s in [&s1, &s2] {
        let (st, _) = srv
            .json_rpc(
                "Kinesis_20131202.CreateStream",
                &json!({ "StreamName": s, "ShardCount": 1 }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.AddTagsToStream",
            &json!({ "StreamName": s1, "Tags": { "k1": "v1", "k2": "v2" } }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.RemoveTagsFromStream",
            &json!({ "StreamName": s1, "TagKeys": ["k1"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, tags) = srv
        .json_rpc(
            "Kinesis_20131202.ListTagsForStream",
            &json!({ "StreamName": s1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(tags["Tags"].as_array().unwrap().len(), 1);

    let (st, listed) = srv
        .json_rpc("Kinesis_20131202.ListStreams", &json!({ "Limit": 1 }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(listed["StreamNames"].as_array().unwrap().len(), 1);
    assert_eq!(listed["HasMoreStreams"], true);

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.DeleteStream",
            &json!({ "StreamName": s1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st_gone, _) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": s1 }),
        )
        .await;
    assert_eq!(st_gone, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_175_cloudwatch_metrics_dimension_isolation_and_statistic_values() {
    let srv = TestServer::spawn().await;
    let ns = uid("DimNS");

    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricData&Version=2010-08-01&Namespace={ns}&MetricData.member.1.\
                 MetricName=Req&MetricData.member.1.Dimensions.member.1.Name=Env&MetricData.\
                 member.1.Dimensions.member.1.Value=prod&MetricData.member.1.StatisticValues.\
                 SampleCount=4&MetricData.member.1.StatisticValues.Sum=200&MetricData.member.1.\
                 StatisticValues.Minimum=20&MetricData.member.1.StatisticValues.Maximum=80"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricData&Version=2010-08-01&Namespace={ns}&MetricData.member.1.\
                 MetricName=Req&MetricData.member.1.Dimensions.member.1.Name=Env&MetricData.\
                 member.1.Dimensions.member.1.Value=dev&MetricData.member.1.Value=999"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Query only Env=prod -> must see Sum=200 (isolated from dev's 999)
    let (st, prod_xml) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=GetMetricStatistics&Version=2010-08-01&Namespace={ns}&MetricName=Req&\
                 Dimensions.member.1.Name=Env&Dimensions.member.1.Value=prod&\
                 StartTime=2020-01-01T00:00:00Z&EndTime=2035-01-01T00:00:00Z&Period=3600&\
                 Statistics.member.1=Sum&Statistics.member.2=Maximum"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(prod_xml.contains("<Sum>200") || prod_xml.contains("200.0"));
    assert!(!prod_xml.contains("999"));
}

#[tokio::test]
async fn e2e_176_cloudwatch_alarms_describe_set_state_and_delete() {
    let srv = TestServer::spawn().await;
    let alarm = uid("cpu-high");

    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&Version=2010-08-01&AlarmName={alarm}&Namespace=Sys&\
                 MetricName=CPU&Statistic=Average&Period=60&EvaluationPeriods=1&Threshold=80&\
                 ComparisonOperator=GreaterThanThreshold"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=SetAlarmState&Version=2010-08-01&AlarmName={alarm}&StateValue=ALARM&\
                 StateReason=manual-drill"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, desc_xml) = srv
        .form_rpc(
            "monitoring",
            "Action=DescribeAlarms&Version=2010-08-01&StateValue=ALARM",
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(desc_xml.contains(&alarm));

    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!("Action=DeleteAlarms&Version=2010-08-01&AlarmNames.member.1={alarm}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, after_xml) = srv
        .form_rpc(
            "monitoring",
            &format!("Action=DescribeAlarms&Version=2010-08-01&AlarmNames.member.1={alarm}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!after_xml.contains(&alarm));
}

#[tokio::test]
async fn e2e_177_cloudwatch_alarm_recovery_triggers_ok_action_to_sns_sqs() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("cw-ok-q"))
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
                uid("cw-ok-top")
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

    let alarm = uid("rec-alarm");
    let ns = uid("RecNS");
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&Version=2010-08-01&AlarmName={alarm}&Namespace={ns}&\
                 MetricName=Errors&Statistic=Maximum&Period=60&EvaluationPeriods=1&Threshold=5&\
                 ComparisonOperator=GreaterThanThreshold&AlarmActions.member.1={topic_arn}&\
                 OKActions.member.1={topic_arn}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Trigger ALARM then transition back to OK
    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=SetAlarmState&Version=2010-08-01&AlarmName={alarm}&StateValue=ALARM&\
                 StateReason=spike"
            ),
        )
        .await;
    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=SetAlarmState&Version=2010-08-01&AlarmName={alarm}&StateValue=OK&\
                 StateReason=recovered"
            ),
        )
        .await;

    let mut bodies = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline && bodies.len() < 2 {
        let r = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        for m in r.messages() {
            bodies.push(m.body().unwrap_or("").to_owned());
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let unwrapped: Vec<String> = bodies
        .iter()
        .map(|b| {
            serde_json::from_str::<serde_json::Value>(b)
                .ok()
                .and_then(|v| v["Message"].as_str().map(str::to_owned))
                .unwrap_or_else(|| b.clone())
        })
        .collect();
    assert!(
        unwrapped
            .iter()
            .any(|m| m.contains("\"NewStateValue\":\"ALARM\"")),
        "expected ALARM transition notification: {unwrapped:?}"
    );
    assert!(
        unwrapped
            .iter()
            .any(|m| m.contains("\"NewStateValue\":\"OK\"")),
        "expected OK recovery notification: {unwrapped:?}"
    );
}

#[tokio::test]
async fn e2e_178_cloudwatch_logs_filter_time_window_and_multi_stream() {
    let srv = TestServer::spawn().await;
    let group = format!("/svc/{}", uid("flt"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    for s in ["s1", "s2"] {
        let _ = srv
            .json_rpc(
                "Logs_20140328.CreateLogStream",
                &json!({ "logGroupName": group, "logStreamName": s }),
            )
            .await;
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": "s1",
                "logEvents": [
                    { "timestamp": now - 5000, "message": "ERROR old timeout" },
                    { "timestamp": now - 100, "message": "ERROR fresh db" }
                ]
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": "s2",
                "logEvents": [
                    { "timestamp": now - 50, "message": "INFO healthy" },
                    { "timestamp": now - 20, "message": "ERROR fresh cache" }
                ]
            }),
        )
        .await;

    let (st, out) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({
                "logGroupName": group,
                "startTime": now - 1000,
                "endTime": now + 1000,
                "filterPattern": "ERROR"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let evs = out["events"].as_array().unwrap();
    assert_eq!(evs.len(), 2);
}

#[tokio::test]
async fn e2e_179_cloudwatch_logs_tags_and_delete_retention_policy() {
    let srv = TestServer::spawn().await;
    let group = format!("/tag/{}", uid("lg"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.TagLogGroup",
            &json!({ "logGroupName": group, "tags": { "env": "qa", "owner": "sre" } }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, listed) = srv
        .json_rpc(
            "Logs_20140328.ListTagsLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(listed["tags"]["env"], "qa");

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.UntagLogGroup",
            &json!({ "logGroupName": group, "tags": ["env"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, listed2) = srv
        .json_rpc(
            "Logs_20140328.ListTagsLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(listed2["tags"].get("env").is_none());

    let _ = srv
        .json_rpc(
            "Logs_20140328.PutRetentionPolicy",
            &json!({ "logGroupName": group, "retentionInDays": 7 }),
        )
        .await;
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteRetentionPolicy",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(desc["logGroups"][0].get("retentionInDays").is_none());
}

#[tokio::test]
async fn e2e_180_lambda_invocation_auto_writes_cloudwatch_logs_sink() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, _cap, _task) =
        spawn_mock_http_server(|_req| (200, vec![], json!({"logged": true}).to_string())).await;

    let fn_name = uid("logsink-fn");
    lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", &dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap();

    lambda
        .invoke()
        .function_name(&fn_name)
        .payload(Blob::new(br#"{"ping":1}"#.to_vec()))
        .send()
        .await
        .unwrap();

    let log_group = format!("/aws/lambda/{fn_name}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut found = false;
    while tokio::time::Instant::now() < deadline {
        let (st, out) = srv
            .json_rpc(
                "Logs_20140328.FilterLogEvents",
                &json!({ "logGroupName": log_group }),
            )
            .await;
        if st == StatusCode::OK && !out["events"].as_array().is_none_or(Vec::is_empty) {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        found,
        "Lambda invocation must emit execution logs into /aws/lambda/{{fn}}"
    );
}
