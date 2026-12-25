//! Suite 11: Compute, Streams, Observability & Workflows Deep Coverage (10 tests: e2e_83..e2e_92).
//!
//! Covers Lambda versions/aliases/tags/Function URLs/DryRun/404, SQS ESM
//! `ReportBatchItemFailures` partial batch retries, DynamoDB Streams → Lambda ESM
//! live trigger, Kinesis `PutRecords` batch + `ListShards` + stream tags +
//! `LATEST` vs `TRIM_HORIZON`, CloudWatch `GetMetricStatistics` + `ListMetrics`,
//! CloudWatch Logs retention/describe/delete, and Step Functions `Wait`/`StopExecution`/
//! `Retry`/`Fail`/`InvalidDefinition`/`UpdateStateMachine` + SNS/EventBridge optimized tasks.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType, StreamSpecification, StreamViewType,
};
use aws_sdk_lambda::{
    primitives::Blob,
    types::{
        Environment, EventSourcePosition, FunctionCode, FunctionResponseType, FunctionUrlAuthType,
        InvocationType, Runtime,
    },
};
use aws_sdk_sfn::types::{ExecutionStatus, StateMachineType};
use aws_sdk_sqs::types::QueueAttributeName;
use http::StatusCode;
use serde_json::{Value, json};

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

#[tokio::test]
async fn e2e_83_lambda_versions_aliases_tags_and_function_url() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("verfn");

    let created = lambda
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
    let fn_arn = created.function_arn().unwrap().to_owned();

    // UpdateFunctionConfiguration
    let updated = lambda
        .update_function_configuration()
        .function_name(&fn_name)
        .description("v1 description")
        .timeout(30)
        .memory_size(256)
        .send()
        .await
        .unwrap();
    assert_eq!(updated.description(), Some("v1 description"));
    assert_eq!(updated.timeout(), Some(30));
    assert_eq!(updated.memory_size(), Some(256));

    // PublishVersion -> "1"
    let v1 = lambda
        .publish_version()
        .function_name(&fn_name)
        .description("release-1")
        .send()
        .await
        .unwrap();
    let ver = v1.version().unwrap().to_owned();
    assert_ne!(ver, "$LATEST");

    // CreateAlias + UpdateAlias + GetAlias
    let alias = lambda
        .create_alias()
        .function_name(&fn_name)
        .name("prod")
        .function_version(&ver)
        .description("initial prod")
        .send()
        .await
        .unwrap();
    assert_eq!(alias.name(), Some("prod"));
    assert_eq!(alias.function_version(), Some(ver.as_str()));

    let updated_alias = lambda
        .update_alias()
        .function_name(&fn_name)
        .name("prod")
        .description("updated prod")
        .send()
        .await
        .unwrap();
    assert_eq!(updated_alias.description(), Some("updated prod"));

    // TagResource / ListTags
    lambda
        .tag_resource()
        .resource(&fn_arn)
        .tags("team", "platform")
        .tags("env", "staging")
        .send()
        .await
        .unwrap();
    let tags = lambda.list_tags().resource(&fn_arn).send().await.unwrap();
    let tag_map = tags.tags().unwrap();
    assert_eq!(tag_map.get("team").map(String::as_str), Some("platform"));
    assert_eq!(tag_map.get("env").map(String::as_str), Some("staging"));

    // Function URL Config create / get / delete
    let furl = lambda
        .create_function_url_config()
        .function_name(&fn_name)
        .auth_type(FunctionUrlAuthType::None)
        .send()
        .await
        .unwrap();
    assert!(!furl.function_url().is_empty());

    let fetched = lambda
        .get_function_url_config()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.function_url(), furl.function_url());

    lambda
        .delete_function_url_config()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert!(
        lambda
            .get_function_url_config()
            .function_name(&fn_name)
            .send()
            .await
            .is_err(),
        "deleted function URL config must return error"
    );
}

#[tokio::test]
async fn e2e_84_lambda_dry_run_and_missing_function_404() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, captured, _task) =
        spawn_mock_http_server(|_req| (200, vec![], json!({"ran": true}).to_string())).await;

    let fn_name = uid("dryfn");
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

    // DryRun returns 204 without calling the handler
    let dry = lambda
        .invoke()
        .function_name(&fn_name)
        .invocation_type(InvocationType::DryRun)
        .payload(Blob::new(br#"{"probe":1}"#.to_vec()))
        .send()
        .await
        .unwrap();
    assert_eq!(dry.status_code(), 204);
    assert!(
        captured.lock().await.is_empty(),
        "DryRun must NOT execute handler"
    );

    // Negative: invoking missing function fails with 404
    let missing = lambda
        .invoke()
        .function_name("does-not-exist-fn-999")
        .send()
        .await;
    assert!(missing.is_err());
}

#[tokio::test]
async fn e2e_85_lambda_esm_sqs_partial_batch_item_failures() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let lambda = srv.lambda();

    let q_url = sqs
        .create_queue()
        .queue_name(uid("partial-esm-q"))
        .attributes(QueueAttributeName::VisibilityTimeout, "30")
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
        .unwrap()
        .get(&QueueAttributeName::QueueArn)
        .unwrap()
        .clone();

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_bg = Arc::clone(&calls);
    let (dev_url, captured, _task) = spawn_mock_http_server(move |req| {
        let attempt = calls_bg.fetch_add(1, Ordering::SeqCst);
        let parsed: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let records = parsed["Records"].as_array().cloned().unwrap_or_default();
        // Fail only records whose body contains "poison" on first attempt
        let mut failures = Vec::new();
        if attempt == 0 {
            for r in &records {
                if r["body"].as_str().unwrap_or("").contains("poison")
                    && let Some(mid) = r["messageId"].as_str()
                {
                    failures.push(json!({ "itemIdentifier": mid }));
                }
            }
        }
        (
            200,
            vec![],
            json!({ "batchItemFailures": failures }).to_string(),
        )
    })
    .await;

    let fn_name = uid("partial-fn");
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

    // Send 2 messages before attaching ESM so both arrive in one batch
    sqs.send_message()
        .queue_url(&q_url)
        .message_body("ok-item-1")
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&q_url)
        .message_body("poison-item-2")
        .send()
        .await
        .unwrap();

    lambda
        .create_event_source_mapping()
        .event_source_arn(&q_arn)
        .function_name(&fn_name)
        .batch_size(10)
        .function_response_types(FunctionResponseType::ReportBatchItemFailures)
        .send()
        .await
        .unwrap();

    // Wait for first batch delivery
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while captured.lock().await.is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !captured.lock().await.is_empty(),
        "ESM must deliver initial batch"
    );

    // Advance SimClock past 30s visibility timeout so only the failed poison message reappears
    srv.advance_clock(35, false).await;

    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut redelivered_poison = false;
    while tokio::time::Instant::now() < deadline2 {
        let cap = captured.lock().await;
        if cap.len() >= 2 && cap[1..].iter().any(|r| r.body.contains("poison-item-2")) {
            redelivered_poison = true;
            assert!(
                !cap[1..].iter().any(|r| r.body.contains("ok-item-1")),
                "succeeded item in partial batch must be deleted and NOT redelivered"
            );
            break;
        }
        drop(cap);
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert!(
        redelivered_poison,
        "poison item reported in batchItemFailures must be redelivered"
    );
}

#[tokio::test]
async fn e2e_86_lambda_ddb_streams_esm_live_trigger() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let lambda = srv.lambda();
    let table = uid("ddb-esm");

    let created = ddb
        .create_table()
        .table_name(&table)
        .billing_mode(BillingMode::PayPerRequest)
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("pk")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .key_schema(
            KeySchemaElement::builder()
                .attribute_name("pk")
                .key_type(KeyType::Hash)
                .build()
                .unwrap(),
        )
        .stream_specification(
            StreamSpecification::builder()
                .stream_enabled(true)
                .stream_view_type(StreamViewType::NewAndOldImages)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let stream_arn = created
        .table_description()
        .unwrap()
        .latest_stream_arn()
        .unwrap()
        .to_owned();

    let (dev_url, captured, _task) =
        spawn_mock_http_server(|_req| (200, vec![], json!({"ok": true}).to_string())).await;

    let fn_name = uid("ddb-stream-fn");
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
        .create_event_source_mapping()
        .event_source_arn(&stream_arn)
        .function_name(&fn_name)
        .starting_position(EventSourcePosition::TrimHorizon)
        .send()
        .await
        .unwrap();

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("order-77".into()))
        .item("status", AttributeValue::S("CREATED".into()))
        .send()
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut delivered = false;
    while tokio::time::Instant::now() < deadline {
        if captured
            .lock()
            .await
            .iter()
            .any(|r| r.body.contains("aws:dynamodb") && r.body.contains("order-77"))
        {
            delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert!(
        delivered,
        "DynamoDB Streams ESM must deliver aws:dynamodb record to Lambda"
    );
}

#[tokio::test]
async fn e2e_87_kinesis_put_records_batch_list_shards_and_tags() {
    let srv = TestServer::spawn().await;
    let stream = uid("kin-batch");

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 2 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // ListShards returns 2 shards
    let (st, shards_out) = srv
        .json_rpc(
            "Kinesis_20131202.ListShards",
            &json!({ "StreamName": stream }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let shards = shards_out["Shards"].as_array().unwrap();
    assert_eq!(shards.len(), 2);

    // AddTagsToStream + ListTagsForStream
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.AddTagsToStream",
            &json!({
                "StreamName": stream,
                "Tags": { "service": "analytics", "tier": "gold" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, tags_out) = srv
        .json_rpc(
            "Kinesis_20131202.ListTagsForStream",
            &json!({ "StreamName": stream }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let tags = tags_out["Tags"].as_array().unwrap();
    assert!(
        tags.iter()
            .any(|t| t["Key"] == "service" && t["Value"] == "analytics")
    );

    // PutRecords batch (3 records)
    let (st, put_out) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecords",
            &json!({
                "StreamName": stream,
                "Records": [
                    { "Data": "cmVjMQ==", "PartitionKey": "pk-a" },
                    { "Data": "cmVjMg==", "PartitionKey": "pk-b" },
                    { "Data": "cmVjMw==", "PartitionKey": "pk-c" }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(put_out["FailedRecordCount"], 0);
    assert_eq!(put_out["Records"].as_array().unwrap().len(), 3);

    // Sum records across all shards using TRIM_HORIZON == 3
    let mut total = 0usize;
    for shard in shards {
        let shard_id = shard["ShardId"].as_str().unwrap();
        let (st, it) = srv
            .json_rpc(
                "Kinesis_20131202.GetShardIterator",
                &json!({
                    "StreamName": stream,
                    "ShardId": shard_id,
                    "ShardIteratorType": "TRIM_HORIZON"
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
        total += recs["Records"].as_array().unwrap().len();
    }
    assert_eq!(total, 3);

    // LATEST iterator sees 0 existing records
    let first_shard = shards[0]["ShardId"].as_str().unwrap();
    let (st, latest_it) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": stream,
                "ShardId": first_shard,
                "ShardIteratorType": "LATEST"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, latest_recs) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": latest_it["ShardIterator"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(latest_recs["Records"].as_array().unwrap().is_empty());

    // Negative: nonexistent stream returns 400
    let (st_err, _) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": "no-such-stream-999" }),
        )
        .await;
    assert_eq!(st_err, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_88_cloudwatch_metrics_statistics_and_list_metrics() {
    let srv = TestServer::spawn().await;
    let ns = uid("AppNS");

    // PutMetricData with 5 data points: 10, 20, 30, 40, 50
    for val in [10, 20, 30, 40, 50] {
        let body = format!(
            "Action=PutMetricData&Version=2010-08-01&Namespace={ns}&MetricData.member.1.\
             MetricName=LatencyMs&MetricData.member.1.Value={val}&MetricData.member.1.\
             Unit=Milliseconds"
        );
        let (st, xml) = srv.form_rpc("monitoring", &body).await;
        assert_eq!(st, StatusCode::OK, "PutMetricData failed: {xml}");
    }

    // ListMetrics finds our metric
    let (st, list_xml) = srv
        .form_rpc(
            "monitoring",
            &format!("Action=ListMetrics&Version=2010-08-01&Namespace={ns}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "ListMetrics failed: {list_xml}");
    assert!(list_xml.contains("LatencyMs"));

    // GetMetricStatistics over wide window covering now
    let (st, stats_xml) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=GetMetricStatistics&Version=2010-08-01&Namespace={ns}&\
                 MetricName=LatencyMs&StartTime=2020-01-01T00:00:00Z&EndTime=2035-01-01T00:00:00Z&\
                 Period=3600&Statistics.member.1=Sum&Statistics.member.2=Average&Statistics.\
                 member.3=Minimum&Statistics.member.4=Maximum&Statistics.member.5=SampleCount"
            ),
        )
        .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "GetMetricStatistics failed: {stats_xml}"
    );
    assert!(stats_xml.contains("<Sum>150") || stats_xml.contains("150.0"));
    assert!(stats_xml.contains("<Average>30") || stats_xml.contains("30.0"));
    assert!(stats_xml.contains("<Minimum>10") || stats_xml.contains("10.0"));
    assert!(stats_xml.contains("<Maximum>50") || stats_xml.contains("50.0"));
    assert!(stats_xml.contains("<SampleCount>5") || stats_xml.contains("5.0"));
}

#[tokio::test]
async fn e2e_89_cloudwatch_logs_retention_delete_and_describe_streams() {
    let srv = TestServer::spawn().await;
    let group = format!("/app/{}", uid("logs"));
    let stream = "worker-1";

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Negative: duplicate log group rejected
    let (st_dup, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST);

    // PutRetentionPolicy -> reflected in DescribeLogGroups
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.PutRetentionPolicy",
            &json!({ "logGroupName": group, "retentionInDays": 14 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, groups) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogGroups",
            &json!({ "logGroupNamePrefix": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(groups["logGroups"][0]["retentionInDays"], 14);

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogStream",
            &json!({ "logGroupName": group, "logStreamName": stream }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [
                    { "timestamp": now_ms - 100, "message": "boot sequence" },
                    { "timestamp": now_ms, "message": "ready to serve" }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, streams) = srv
        .json_rpc(
            "Logs_20140328.DescribeLogStreams",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(streams["logStreams"][0]["logStreamName"], stream);

    let (st, events) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({ "logGroupName": group, "logStreamName": stream }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(events["events"].as_array().unwrap().len(), 2);

    // DeleteLogStream & DeleteLogGroup
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteLogStream",
            &json!({ "logGroupName": group, "logStreamName": stream }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_90_sfn_wait_state_and_stop_execution_aborted() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    // 1. Short Wait(Seconds=1) succeeds
    let short_def = json!({
        "StartAt": "BriefWait",
        "States": {
            "BriefWait": { "Type": "Wait", "Seconds": 1, "Next": "Done" },
            "Done": { "Type": "Pass", "Result": { "waited": true }, "End": true }
        }
    })
    .to_string();
    let sm1 = sfn
        .create_state_machine()
        .name(uid("wait-ok"))
        .definition(short_def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .r#type(StateMachineType::Standard)
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();
    let exec1 = sfn
        .start_execution()
        .state_machine_arn(&sm1)
        .input("{}")
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let d = sfn
            .describe_execution()
            .execution_arn(&exec1)
            .send()
            .await
            .unwrap();
        if *d.status() == ExecutionStatus::Succeeded {
            assert!(d.output().unwrap().contains("\"waited\":true"));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Wait did not finish"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    // 2. Long Wait(Seconds=3600) stopped via StopExecution -> ABORTED
    let long_def = json!({
        "StartAt": "LongWait",
        "States": {
            "LongWait": { "Type": "Wait", "Seconds": 3600, "End": true }
        }
    })
    .to_string();
    let sm2 = sfn
        .create_state_machine()
        .name(uid("wait-abort"))
        .definition(long_def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .r#type(StateMachineType::Standard)
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();
    let exec2 = sfn
        .start_execution()
        .state_machine_arn(&sm2)
        .input("{}")
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();

    sfn.stop_execution()
        .execution_arn(&exec2)
        .error("ManualCancel")
        .cause("operator requested stop")
        .send()
        .await
        .unwrap();

    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let d = sfn
            .describe_execution()
            .execution_arn(&exec2)
            .send()
            .await
            .unwrap();
        if *d.status() == ExecutionStatus::Aborted {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline2,
            "StopExecution did not reach ABORTED (status={:?})",
            d.status()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn e2e_91_sfn_fail_state_and_invalid_asl_rejection() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    // Fail state -> FAILED with Error and Cause
    let fail_def = json!({
        "StartAt": "Explode",
        "States": {
            "Explode": {
                "Type": "Fail",
                "Error": "OrderValidationError",
                "Cause": "missing payment method"
            }
        }
    })
    .to_string();
    let sm = sfn
        .create_state_machine()
        .name(uid("fail-sm"))
        .definition(fail_def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .r#type(StateMachineType::Standard)
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();
    let exec = sfn
        .start_execution()
        .state_machine_arn(&sm)
        .input("{}")
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let d = sfn
            .describe_execution()
            .execution_arn(&exec)
            .send()
            .await
            .unwrap();
        if *d.status() == ExecutionStatus::Failed {
            assert_eq!(d.error(), Some("OrderValidationError"));
            assert_eq!(d.cause(), Some("missing payment method"));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Negative: invalid ASL missing StartAt target is rejected
    let invalid = sfn
        .create_state_machine()
        .name(uid("bad-asl"))
        .definition(r#"{"StartAt":"GhostState","States":{}}"#)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await;
    assert!(invalid.is_err(), "invalid ASL must be rejected");
}

#[tokio::test]
async fn e2e_92_sfn_update_state_machine_and_optimized_sns_events_tasks() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    let sqs = srv.sqs();

    // Downstream SQS queue wired to SNS topic AND EventBridge rule
    let q_url = sqs
        .create_queue()
        .queue_name(uid("sfn-fanout-q"))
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
        .unwrap()
        .get(&QueueAttributeName::QueueArn)
        .unwrap()
        .clone();

    let (st, topic_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Version=2010-03-31&Name={}",
                uid("sfn-top")
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let topic_arn = topic_xml
        .split("<TopicArn>")
        .nth(1)
        .unwrap()
        .split("</TopicArn>")
        .next()
        .unwrap()
        .to_owned();
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&Version=2010-03-31&TopicArn={topic_arn}&Protocol=sqs&\
                 Endpoint={q_arn}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let rule = uid("sfn-eb-rule");
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({
                "Name": rule,
                "EventPattern": "{\"source\":[\"sfn.workflow\"]}",
                "State": "ENABLED"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({
                "Rule": rule,
                "Targets": [{ "Id": "t1", "Arn": q_arn }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Create simple v1 state machine, then UpdateStateMachine to v2 with sns:publish +
    // events:putEvents
    let v1_def = json!({
        "StartAt": "Pass",
        "States": { "Pass": { "Type": "Pass", "End": true } }
    })
    .to_string();
    let sm_arn = sfn
        .create_state_machine()
        .name(uid("sfn-opt-upd"))
        .definition(v1_def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .r#type(StateMachineType::Standard)
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let v2_def = json!({
        "StartAt": "NotifySns",
        "States": {
            "NotifySns": {
                "Type": "Task",
                "Resource": "arn:aws:states:::sns:publish",
                "Parameters": {
                    "TopicArn": topic_arn,
                    "Message": "hello-from-sfn-sns"
                },
                "Next": "EmitEvent"
            },
            "EmitEvent": {
                "Type": "Task",
                "Resource": "arn:aws:states:::events:putEvents",
                "Parameters": {
                    "Entries": [{
                        "Source": "sfn.workflow",
                        "DetailType": "OrderShipped",
                        "Detail": "{\"orderId\":\"sfn-92\"}"
                    }]
                },
                "End": true
            }
        }
    })
    .to_string();

    sfn.update_state_machine()
        .state_machine_arn(&sm_arn)
        .definition(v2_def)
        .send()
        .await
        .unwrap();

    let exec_arn = sfn
        .start_execution()
        .state_machine_arn(&sm_arn)
        .input("{}")
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let d = sfn
            .describe_execution()
            .execution_arn(&exec_arn)
            .send()
            .await
            .unwrap();
        if *d.status() == ExecutionStatus::Succeeded {
            break;
        }
        assert_ne!(*d.status(), ExecutionStatus::Failed, "sfn failed: {d:?}");
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Drain SQS and confirm both SNS and EventBridge messages arrived
    let mut seen: HashMap<&str, bool> = HashMap::from([("sns", false), ("eb", false)]);
    let q_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < q_deadline && seen.values().any(|v| !*v) {
        let recv = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        for m in recv.messages() {
            let body = m.body().unwrap_or("");
            if body.contains("hello-from-sfn-sns") {
                seen.insert("sns", true);
            }
            if body.contains("sfn-92") {
                seen.insert("eb", true);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(seen["sns"], "sns:publish task must reach SQS subscriber");
    assert!(seen["eb"], "events:putEvents task must reach SQS target");
}
