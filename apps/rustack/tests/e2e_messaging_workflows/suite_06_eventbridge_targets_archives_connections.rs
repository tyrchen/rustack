//! Suite 06: EventBridge Transforms, Multi-Target Fanout, Archives, Replays,
//! Connections, API Destinations, Endpoints & Tags (21 tests: e2e_820..e2e_840).

use std::time::Duration;

use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, Runtime},
};
use aws_sdk_sqs::types::{MessageSystemAttributeName, QueueAttributeName};
use http::StatusCode;
use serde_json::{Value, json};

use crate::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

async fn eb(srv: &TestServer, op: &str, payload: &Value) -> (StatusCode, Value) {
    srv.json_rpc(&format!("AWSEvents.{op}"), payload).await
}

fn enc(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_owned())
}

async fn create_sqs(srv: &TestServer, name: &str, fifo: bool) -> (String, String) {
    let sqs = srv.sqs();
    let mut req = sqs.create_queue().queue_name(name);
    if fifo {
        req = req
            .attributes(QueueAttributeName::FifoQueue, "true")
            .attributes(QueueAttributeName::ContentBasedDeduplication, "true");
    }
    let url = req.send().await.unwrap().queue_url().unwrap().to_owned();
    let arn = sqs
        .get_queue_attributes()
        .queue_url(&url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();
    (url, arn)
}

#[tokio::test]
async fn e2e_820_eb_target_static_input_overrides_event_envelope() {
    let srv = TestServer::spawn().await;
    let (q_url, q_arn) = create_sqs(&srv, &uid("eb-static"), false).await;
    let rule = uid("static-r");

    eb(
        &srv,
        "PutRule",
        &json!({ "Name": rule, "EventPattern": json!({"source":["s.static"]}).to_string() }),
    )
    .await;
    let static_json = json!({"mode": "constant", "priority": 9}).to_string();
    let (st, _) = eb(
        &srv,
        "PutTargets",
        &json!({
            "Rule": rule,
            "Targets": [{ "Id": "t1", "Arn": q_arn, "Input": static_json }]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [{
                "Source": "s.static",
                "DetailType": "ev",
                "Detail": r#"{"ignored":true}"#
            }]
        }),
    )
    .await;

    let r = srv
        .sqs()
        .receive_message()
        .queue_url(&q_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    let parsed: Value = serde_json::from_str(r.messages()[0].body().unwrap()).unwrap();
    assert_eq!(parsed, json!({"mode": "constant", "priority": 9}));
}

#[tokio::test]
async fn e2e_821_eb_target_input_path_extracts_nested_subobject() {
    let srv = TestServer::spawn().await;
    let (q_url, q_arn) = create_sqs(&srv, &uid("eb-ipath"), false).await;
    let rule = uid("ipath-r");

    eb(
        &srv,
        "PutRule",
        &json!({ "Name": rule, "EventPattern": json!({"source":["s.ipath"]}).to_string() }),
    )
    .await;
    eb(
        &srv,
        "PutTargets",
        &json!({
            "Rule": rule,
            "Targets": [{ "Id": "t1", "Arn": q_arn, "InputPath": "$.detail.order" }]
        }),
    )
    .await;

    eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [{
                "Source": "s.ipath",
                "DetailType": "ev",
                "Detail": json!({"order": {"id": "o-77", "total": 499}, "meta": "x"}).to_string()
            }]
        }),
    )
    .await;

    let r = srv
        .sqs()
        .receive_message()
        .queue_url(&q_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    let parsed: Value = serde_json::from_str(r.messages()[0].body().unwrap()).unwrap();
    assert_eq!(parsed, json!({"id": "o-77", "total": 499}));
}

#[tokio::test]
async fn e2e_822_eb_target_input_transformer_multi_variable_template() {
    let srv = TestServer::spawn().await;
    let (q_url, q_arn) = create_sqs(&srv, &uid("eb-xform"), false).await;
    let rule = uid("xform-r");

    eb(
        &srv,
        "PutRule",
        &json!({ "Name": rule, "EventPattern": json!({"source":["s.xform"]}).to_string() }),
    )
    .await;
    let (st, out) = eb(
        &srv,
        "PutTargets",
        &json!({
            "Rule": rule,
            "Targets": [{
                "Id": "t1",
                "Arn": q_arn,
                "InputTransformer": {
                    "InputPathsMap": {
                        "src": "$.source",
                        "oid": "$.detail.orderId",
                        "amt": "$.detail.amount",
                        "city": "$.detail.ship.city"
                    },
                    "InputTemplate":
                        r#"{"from":"<src>","order":"<oid>","cents":<amt>,"dest":"<city>"}"#
                }
            }]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{out}");

    eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [{
                "Source": "s.xform",
                "DetailType": "Order",
                "Detail": json!({
                    "orderId": "ORD-9",
                    "amount": 2500,
                    "ship": { "city": "Seattle" }
                }).to_string()
            }]
        }),
    )
    .await;

    let r = srv
        .sqs()
        .receive_message()
        .queue_url(&q_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    let parsed: Value = serde_json::from_str(r.messages()[0].body().unwrap()).unwrap();
    assert_eq!(
        parsed,
        json!({"from": "s.xform", "order": "ORD-9", "cents": 2500, "dest": "Seattle"})
    );
}

#[tokio::test]
async fn e2e_823_eb_target_mutually_exclusive_input_options_rejected() {
    let srv = TestServer::spawn().await;
    let (_q_url, q_arn) = create_sqs(&srv, &uid("eb-mutex"), false).await;
    let rule = uid("mutex-r");

    eb(
        &srv,
        "PutRule",
        &json!({ "Name": rule, "EventPattern": json!({"source":["s.m"]}).to_string() }),
    )
    .await;

    let (st1, out1) = eb(
        &srv,
        "PutTargets",
        &json!({
            "Rule": rule,
            "Targets": [{
                "Id": "bad1",
                "Arn": q_arn,
                "Input": "{}",
                "InputPath": "$.detail"
            }]
        }),
    )
    .await;
    assert!(
        st1 == StatusCode::BAD_REQUEST || out1["FailedEntryCount"].as_i64().unwrap_or(0) == 1,
        "Input + InputPath must be rejected: {st1} {out1}"
    );
}

#[tokio::test]
async fn e2e_824_eb_multi_target_fanout_sqs_sns_kinesis_stepfunctions() {
    let srv = TestServer::spawn().await;
    let (sqs_url, sqs_arn) = create_sqs(&srv, &uid("fan-sqs"), false).await;
    let (sns_q_url, sns_q_arn) = create_sqs(&srv, &uid("fan-sns-q"), false).await;

    // Create SNS topic subscribed to sns_q
    let (_, t_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={}", enc(&uid("fan-t"))),
        )
        .await;
    let topic_arn = xml_tag(&t_xml, "TopicArn").unwrap();
    srv.form_rpc(
        "sns",
        &format!(
            "Action=Subscribe&TopicArn={}&Protocol=sqs&Endpoint={}&Attributes.entry.1.\
             key=RawMessageDelivery&Attributes.entry.1.value=true",
            enc(&topic_arn),
            enc(&sns_q_arn)
        ),
    )
    .await;

    // Create Kinesis stream
    let stream_name = uid("fan-kin");
    let (kst, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream_name, "ShardCount": 1 }),
        )
        .await;
    assert_eq!(kst, StatusCode::OK);
    let (_, kdesc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": stream_name }),
        )
        .await;
    let stream_arn = kdesc["StreamDescription"]["StreamARN"]
        .as_str()
        .unwrap()
        .to_owned();
    let shard_id = kdesc["StreamDescription"]["Shards"][0]["ShardId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Create Step Functions state machine
    let sm_arn = srv
        .sfn()
        .create_state_machine()
        .name(uid("fan-sfn"))
        .definition(
            json!({
                "StartAt": "Done",
                "States": { "Done": { "Type": "Pass", "End": true } }
            })
            .to_string(),
        )
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let rule = uid("fan-rule");
    eb(
        &srv,
        "PutRule",
        &json!({ "Name": rule, "EventPattern": json!({"source":["fanout.src"]}).to_string() }),
    )
    .await;
    let (pt_st, pt_out) = eb(
        &srv,
        "PutTargets",
        &json!({
            "Rule": rule,
            "Targets": [
                { "Id": "t-sqs", "Arn": sqs_arn },
                { "Id": "t-sns", "Arn": topic_arn },
                { "Id": "t-kin", "Arn": stream_arn },
                { "Id": "t-sfn", "Arn": sm_arn }
            ]
        }),
    )
    .await;
    assert_eq!(pt_st, StatusCode::OK, "{pt_out}");
    assert_eq!(pt_out["FailedEntryCount"], 0);

    let (pe_st, pe_out) = eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [{
                "Source": "fanout.src",
                "DetailType": "Broadcast",
                "Detail": r#"{"event":"hello-4-targets"}"#
            }]
        }),
    )
    .await;
    assert_eq!(pe_st, StatusCode::OK);
    assert_eq!(pe_out["FailedEntryCount"], 0);

    // 1. SQS target
    let r1 = srv
        .sqs()
        .receive_message()
        .queue_url(&sqs_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages().len(), 1);
    assert!(r1.messages()[0].body().unwrap().contains("hello-4-targets"));

    // 2. SNS -> SQS target
    let r2 = srv
        .sqs()
        .receive_message()
        .queue_url(&sns_q_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 1);
    assert!(r2.messages()[0].body().unwrap().contains("hello-4-targets"));

    // 3. Kinesis target
    let (_, iter_out) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": stream_name,
                "ShardId": shard_id,
                "ShardIteratorType": "TRIM_HORIZON"
            }),
        )
        .await;
    let shard_iter = iter_out["ShardIterator"].as_str().unwrap();
    let (_, recs) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": shard_iter }),
        )
        .await;
    assert_eq!(recs["Records"].as_array().unwrap().len(), 1);

    // 4. Step Functions target
    let mut found_exec = false;
    for _ in 0..30 {
        let exs = srv
            .sfn()
            .list_executions()
            .state_machine_arn(&sm_arn)
            .send()
            .await
            .unwrap();
        if !exs.executions().is_empty() {
            found_exec = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        found_exec,
        "Step Functions execution should be started by EventBridge"
    );
}

#[tokio::test]
async fn e2e_825_eb_target_lambda_delivery_via_dev_endpoint() {
    let srv = TestServer::spawn().await;
    let (dev_url, captured, _task) =
        spawn_mock_http_server(|_req| (200, vec![], json!({"ok": true}).to_string())).await;

    let fn_arn = srv
        .lambda()
        .create_function()
        .function_name(uid("eb-lam"))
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
        .unwrap()
        .function_arn()
        .unwrap()
        .to_owned();

    let rule = uid("eb-lam-r");
    eb(
        &srv,
        "PutRule",
        &json!({ "Name": rule, "EventPattern": json!({"source":["lam.src"]}).to_string() }),
    )
    .await;
    eb(
        &srv,
        "PutTargets",
        &json!({
            "Rule": rule,
            "Targets": [{ "Id": "l1", "Arn": fn_arn, "InputPath": "$.detail" }]
        }),
    )
    .await;
    eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [{
                "Source": "lam.src",
                "DetailType": "Run",
                "Detail": r#"{"task":"sync"}"#
            }]
        }),
    )
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let cap = captured.lock().await;
        if !cap.is_empty() {
            assert!(cap[0].body.contains("sync"));
            break;
        }
        drop(cap);
        assert!(
            tokio::time::Instant::now() < deadline,
            "Lambda was not invoked"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test]
async fn e2e_826_eb_target_sqs_fifo_requires_and_preserves_message_group_id() {
    let srv = TestServer::spawn().await;
    let (fq_url, fq_arn) = create_sqs(&srv, &format!("{}.fifo", uid("eb-fifo")), true).await;
    let (_sq_url, sq_arn) = create_sqs(&srv, &uid("eb-std"), false).await;

    let rule = uid("fifo-r");
    eb(
        &srv,
        "PutRule",
        &json!({ "Name": rule, "EventPattern": json!({"source":["fifo.src"]}).to_string() }),
    )
    .await;

    // Valid FIFO target with SqsParameters.MessageGroupId
    let (st1, out1) = eb(
        &srv,
        "PutTargets",
        &json!({
            "Rule": rule,
            "Targets": [{
                "Id": "f1",
                "Arn": fq_arn,
                "SqsParameters": { "MessageGroupId": "orders-grp" }
            }]
        }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{out1}");

    let (st2, pe) = eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [{ "Source": "fifo.src", "DetailType": "Order", "Detail": r#"{"seq":1}"# }]
        }),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(pe["FailedEntryCount"], 0);

    let r = srv
        .sqs()
        .receive_message()
        .queue_url(&fq_url)
        .message_system_attribute_names(MessageSystemAttributeName::All)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    assert_eq!(r.messages().len(), 1);
    assert_eq!(
        r.messages()[0]
            .attributes()
            .unwrap()
            .get(&MessageSystemAttributeName::MessageGroupId)
            .map(String::as_str),
        Some("orders-grp")
    );

    // FIFO target missing SqsParameters -> PutEvents reports InvalidTarget
    let bad_rule = uid("fifo-missing-grp");
    eb(
        &srv,
        "PutRule",
        &json!({ "Name": bad_rule, "EventPattern": json!({"source":["bad.fifo"]}).to_string() }),
    )
    .await;
    eb(
        &srv,
        "PutTargets",
        &json!({ "Rule": bad_rule, "Targets": [{ "Id": "b1", "Arn": fq_arn }] }),
    )
    .await;
    let (_, pe_bad1) = eb(
        &srv,
        "PutEvents",
        &json!({ "Entries": [{ "Source": "bad.fifo", "DetailType": "x", "Detail": "{}" }] }),
    )
    .await;
    assert_eq!(pe_bad1["FailedEntryCount"], 1);

    // Standard SQS with SqsParameters -> PutEvents reports InvalidTarget
    let bad_rule2 = uid("std-with-grp");
    eb(
        &srv,
        "PutRule",
        &json!({ "Name": bad_rule2, "EventPattern": json!({"source":["bad.std"]}).to_string() }),
    )
    .await;
    eb(
        &srv,
        "PutTargets",
        &json!({
            "Rule": bad_rule2,
            "Targets": [{
                "Id": "b2",
                "Arn": sq_arn,
                "SqsParameters": { "MessageGroupId": "illegal" }
            }]
        }),
    )
    .await;
    let (_, pe_bad2) = eb(
        &srv,
        "PutEvents",
        &json!({ "Entries": [{ "Source": "bad.std", "DetailType": "x", "Detail": "{}" }] }),
    )
    .await;
    assert_eq!(pe_bad2["FailedEntryCount"], 1);
}

#[tokio::test]
async fn e2e_827_eb_target_dead_letter_config_captures_failed_delivery() {
    let srv = TestServer::spawn().await;
    let (dlq_url, dlq_arn) = create_sqs(&srv, &uid("eb-dlq"), false).await;

    let rule = uid("dlq-r");
    eb(
        &srv,
        "PutRule",
        &json!({ "Name": rule, "EventPattern": json!({"source":["dlq.src"]}).to_string() }),
    )
    .await;
    let missing_lambda = "arn:aws:lambda:us-east-1:000000000000:function:does-not-exist-fn";
    eb(
        &srv,
        "PutTargets",
        &json!({
            "Rule": rule,
            "Targets": [{
                "Id": "bad-lam",
                "Arn": missing_lambda,
                "DeadLetterConfig": { "Arn": dlq_arn }
            }]
        }),
    )
    .await;

    eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [{ "Source": "dlq.src", "DetailType": "Fail", "Detail": r#"{"k":"v"}"# }]
        }),
    )
    .await;

    let r = srv
        .sqs()
        .receive_message()
        .queue_url(&dlq_url)
        .message_attribute_names("All")
        .wait_time_seconds(3)
        .send()
        .await
        .unwrap();
    assert_eq!(r.messages().len(), 1);
    let attrs = r.messages()[0].message_attributes().unwrap();
    assert_eq!(attrs["TARGET_ARN"].string_value(), Some(missing_lambda));
    assert!(attrs.contains_key("ERROR_MESSAGE"));
}

#[tokio::test]
async fn e2e_828_eb_archive_full_crud_and_prefix_list() {
    let srv = TestServer::spawn().await;
    let name = uid("arch");
    let bus_arn = "arn:aws:events:us-east-1:000000000000:event-bus/default";

    let (st1, c_out) = eb(
        &srv,
        "CreateArchive",
        &json!({
            "ArchiveName": name,
            "EventSourceArn": bus_arn,
            "Description": "orders archive",
            "RetentionDays": 30
        }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{c_out}");
    assert_eq!(c_out["State"], "ENABLED");

    let (st2, d_out) = eb(&srv, "DescribeArchive", &json!({ "ArchiveName": name })).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(d_out["Description"], "orders archive");
    assert_eq!(d_out["RetentionDays"], 30);

    let (st3, _) = eb(
        &srv,
        "UpdateArchive",
        &json!({ "ArchiveName": name, "Description": "updated archive", "RetentionDays": 90 }),
    )
    .await;
    assert_eq!(st3, StatusCode::OK);

    let (_, d2) = eb(&srv, "DescribeArchive", &json!({ "ArchiveName": name })).await;
    assert_eq!(d2["Description"], "updated archive");
    assert_eq!(d2["RetentionDays"], 90);

    let (st4, list) = eb(&srv, "ListArchives", &json!({ "NamePrefix": name })).await;
    assert_eq!(st4, StatusCode::OK);
    assert_eq!(list["Archives"].as_array().unwrap().len(), 1);

    let (st5, _) = eb(&srv, "DeleteArchive", &json!({ "ArchiveName": name })).await;
    assert_eq!(st5, StatusCode::OK);

    let (st6, _) = eb(&srv, "DescribeArchive", &json!({ "ArchiveName": name })).await;
    assert_eq!(st6, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_829_eb_archive_duplicate_name_rejected() {
    let srv = TestServer::spawn().await;
    let name = uid("arch-dup");
    let req = json!({
        "ArchiveName": name,
        "EventSourceArn": "arn:aws:events:us-east-1:000000000000:event-bus/default"
    });
    assert_eq!(eb(&srv, "CreateArchive", &req).await.0, StatusCode::OK);
    assert_eq!(
        eb(&srv, "CreateArchive", &req).await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_830_eb_replay_start_describe_list_and_cancel() {
    let srv = TestServer::spawn().await;
    let arch = uid("rep-arch");
    let (_, a_out) = eb(
        &srv,
        "CreateArchive",
        &json!({
            "ArchiveName": arch,
            "EventSourceArn": "arn:aws:events:us-east-1:000000000000:event-bus/default"
        }),
    )
    .await;
    let arch_arn = a_out["ArchiveArn"].as_str().unwrap();

    let replay = uid("replay");
    let (st1, s_out) = eb(
        &srv,
        "StartReplay",
        &json!({
            "ReplayName": replay,
            "EventSourceArn": arch_arn,
            "EventStartTime": 1_700_000_000,
            "EventEndTime": 1_700_003_600,
            "Destination": {
                "Arn": "arn:aws:events:us-east-1:000000000000:event-bus/default"
            }
        }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{s_out}");
    assert_eq!(s_out["State"], "STARTING");

    let (st2, d1) = eb(&srv, "DescribeReplay", &json!({ "ReplayName": replay })).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(d1["State"], "RUNNING");

    let (st3, list) = eb(&srv, "ListReplays", &json!({ "NamePrefix": replay })).await;
    assert_eq!(st3, StatusCode::OK);
    assert_eq!(list["Replays"].as_array().unwrap().len(), 1);

    let (st4, c_out) = eb(&srv, "CancelReplay", &json!({ "ReplayName": replay })).await;
    assert_eq!(st4, StatusCode::OK);
    assert_eq!(c_out["State"], "CANCELLING");

    let (_, d2) = eb(&srv, "DescribeReplay", &json!({ "ReplayName": replay })).await;
    assert_eq!(d2["State"], "CANCELLED");
}

#[tokio::test]
async fn e2e_831_eb_replay_nonexistent_describe_and_cancel_errors() {
    let srv = TestServer::spawn().await;
    let missing = uid("no-replay");
    assert_eq!(
        eb(&srv, "DescribeReplay", &json!({ "ReplayName": missing }))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        eb(&srv, "CancelReplay", &json!({ "ReplayName": missing }))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_832_eb_connection_full_crud_and_deauthorize() {
    let srv = TestServer::spawn().await;
    let name = uid("conn");

    let (st1, c_out) = eb(
        &srv,
        "CreateConnection",
        &json!({
            "Name": name,
            "Description": "partner api",
            "AuthorizationType": "API_KEY",
            "AuthParameters": {
                "ApiKeyAuthParameters": { "ApiKeyName": "X-Api-Key", "ApiKeyValue": "secret" }
            }
        }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{c_out}");
    assert_eq!(c_out["ConnectionState"], "AUTHORIZED");

    let (st2, d1) = eb(&srv, "DescribeConnection", &json!({ "Name": name })).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(d1["AuthorizationType"], "API_KEY");
    assert_eq!(d1["ConnectionState"], "AUTHORIZED");

    let (st3, _) = eb(
        &srv,
        "UpdateConnection",
        &json!({ "Name": name, "Description": "updated partner" }),
    )
    .await;
    assert_eq!(st3, StatusCode::OK);

    let (st4, list) = eb(&srv, "ListConnections", &json!({ "NamePrefix": name })).await;
    assert_eq!(st4, StatusCode::OK);
    assert_eq!(list["Connections"].as_array().unwrap().len(), 1);

    let (st5, deauth) = eb(&srv, "DeauthorizeConnection", &json!({ "Name": name })).await;
    assert_eq!(st5, StatusCode::OK);
    assert_eq!(deauth["ConnectionState"], "DEAUTHORIZING");

    let (st6, del) = eb(&srv, "DeleteConnection", &json!({ "Name": name })).await;
    assert_eq!(st6, StatusCode::OK);
    assert_eq!(del["ConnectionState"], "DELETING");
}

#[tokio::test]
async fn e2e_833_eb_connection_duplicate_and_missing_errors() {
    let srv = TestServer::spawn().await;
    let name = uid("conn-dup");
    let req = json!({
        "Name": name,
        "AuthorizationType": "BASIC",
        "AuthParameters": {
            "BasicAuthParameters": { "Username": "u", "Password": "p" }
        }
    });
    assert_eq!(eb(&srv, "CreateConnection", &req).await.0, StatusCode::OK);
    assert_eq!(
        eb(&srv, "CreateConnection", &req).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        eb(
            &srv,
            "DescribeConnection",
            &json!({ "Name": uid("missing") })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        eb(&srv, "DeleteConnection", &json!({ "Name": uid("missing") }))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_834_eb_api_destination_full_crud_and_update() {
    let srv = TestServer::spawn().await;
    let conn = uid("ad-conn");
    let (_, c_out) = eb(
        &srv,
        "CreateConnection",
        &json!({ "Name": conn, "AuthorizationType": "API_KEY" }),
    )
    .await;
    let conn_arn = c_out["ConnectionArn"].as_str().unwrap();

    let name = uid("api-dest");
    let (st1, a_out) = eb(
        &srv,
        "CreateApiDestination",
        &json!({
            "Name": name,
            "ConnectionArn": conn_arn,
            "InvocationEndpoint": "https://api.example.com/v1/hook",
            "HttpMethod": "POST",
            "InvocationRateLimitPerSecond": 25
        }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{a_out}");
    assert_eq!(a_out["ApiDestinationState"], "ACTIVE");

    let (st2, d1) = eb(&srv, "DescribeApiDestination", &json!({ "Name": name })).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(d1["HttpMethod"], "POST");
    assert_eq!(d1["InvocationRateLimitPerSecond"], 25);

    let (st3, _) = eb(
        &srv,
        "UpdateApiDestination",
        &json!({
            "Name": name,
            "HttpMethod": "PUT",
            "InvocationRateLimitPerSecond": 50
        }),
    )
    .await;
    assert_eq!(st3, StatusCode::OK);

    let (_, d2) = eb(&srv, "DescribeApiDestination", &json!({ "Name": name })).await;
    assert_eq!(d2["HttpMethod"], "PUT");
    assert_eq!(d2["InvocationRateLimitPerSecond"], 50);

    let (st4, list) = eb(&srv, "ListApiDestinations", &json!({ "NamePrefix": name })).await;
    assert_eq!(st4, StatusCode::OK);
    assert_eq!(list["ApiDestinations"].as_array().unwrap().len(), 1);

    let (st5, _) = eb(&srv, "DeleteApiDestination", &json!({ "Name": name })).await;
    assert_eq!(st5, StatusCode::OK);
}

#[tokio::test]
async fn e2e_835_eb_api_destination_duplicate_and_missing_errors() {
    let srv = TestServer::spawn().await;
    let name = uid("ad-dup");
    let req = json!({
        "Name": name,
        "ConnectionArn": "arn:aws:events:us-east-1:000000000000:connection/c1",
        "InvocationEndpoint": "https://example.com/hook",
        "HttpMethod": "POST"
    });
    assert_eq!(
        eb(&srv, "CreateApiDestination", &req).await.0,
        StatusCode::OK
    );
    assert_eq!(
        eb(&srv, "CreateApiDestination", &req).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        eb(
            &srv,
            "DescribeApiDestination",
            &json!({ "Name": uid("missing") })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        eb(
            &srv,
            "DeleteApiDestination",
            &json!({ "Name": uid("missing") })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_836_eb_endpoint_full_crud_and_update() {
    let srv = TestServer::spawn().await;
    let name = uid("global-ep");

    let (st1, c_out) = eb(
        &srv,
        "CreateEndpoint",
        &json!({
            "Name": name,
            "Description": "primary-failover",
            "EventBuses": [
                { "EventBusArn": "arn:aws:events:us-east-1:000000000000:event-bus/default" }
            ],
            "RoutingConfig": {
                "FailoverConfig": {
                    "Primary": { "HealthCheck": "arn:aws:route53:::healthcheck/hc1" },
                    "Secondary": { "Route": "us-west-2" }
                }
            }
        }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{c_out}");
    assert!(c_out["Arn"].as_str().unwrap().contains(&name));

    let (st2, d_out) = eb(&srv, "DescribeEndpoint", &json!({ "Name": name })).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(d_out["Description"], "primary-failover");

    let (st3, u_out) = eb(
        &srv,
        "UpdateEndpoint",
        &json!({ "Name": name, "Description": "updated-failover" }),
    )
    .await;
    assert_eq!(st3, StatusCode::OK);
    assert_eq!(u_out["State"], "UPDATING");

    let (st4, list) = eb(&srv, "ListEndpoints", &json!({ "NamePrefix": name })).await;
    assert_eq!(st4, StatusCode::OK);
    assert_eq!(list["Endpoints"].as_array().unwrap().len(), 1);

    let (st5, _) = eb(&srv, "DeleteEndpoint", &json!({ "Name": name })).await;
    assert_eq!(st5, StatusCode::OK);
    assert_eq!(
        eb(&srv, "DescribeEndpoint", &json!({ "Name": name }))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_837_eb_tags_crud_on_rule_and_custom_bus() {
    let srv = TestServer::spawn().await;
    let bus_name = uid("tag-bus");
    let (_, b_out) = eb(&srv, "CreateEventBus", &json!({ "Name": bus_name })).await;
    let bus_arn = b_out["EventBusArn"].as_str().unwrap().to_owned();

    let rule_name = uid("tag-rule");
    let (_, r_out) = eb(
        &srv,
        "PutRule",
        &json!({
            "Name": rule_name,
            "EventBusName": bus_name,
            "EventPattern": json!({"source":["s"]}).to_string()
        }),
    )
    .await;
    let rule_arn = r_out["RuleArn"].as_str().unwrap().to_owned();

    for arn in [&bus_arn, &rule_arn] {
        let (st1, _) = eb(
            &srv,
            "TagResource",
            &json!({
                "ResourceARN": arn,
                "Tags": [
                    { "Key": "env", "Value": "dev" },
                    { "Key": "cost", "Value": "100" }
                ]
            }),
        )
        .await;
        assert_eq!(st1, StatusCode::OK);

        // Overwrite env and untag cost
        eb(
            &srv,
            "TagResource",
            &json!({ "ResourceARN": arn, "Tags": [{ "Key": "env", "Value": "prod" }] }),
        )
        .await;
        eb(
            &srv,
            "UntagResource",
            &json!({ "ResourceARN": arn, "TagKeys": ["cost"] }),
        )
        .await;

        let (st2, list) = eb(&srv, "ListTagsForResource", &json!({ "ResourceARN": arn })).await;
        assert_eq!(st2, StatusCode::OK);
        let tags = list["Tags"].as_array().unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0]["Key"], "env");
        assert_eq!(tags[0]["Value"], "prod");
    }
}

#[tokio::test]
async fn e2e_838_eb_put_events_malformed_detail_partial_failure() {
    let srv = TestServer::spawn().await;
    let (q_url, q_arn) = create_sqs(&srv, &uid("eb-malf"), false).await;
    let rule = uid("malf-r");

    eb(
        &srv,
        "PutRule",
        &json!({ "Name": rule, "EventPattern": json!({"source":["malf.src"]}).to_string() }),
    )
    .await;
    eb(
        &srv,
        "PutTargets",
        &json!({ "Rule": rule, "Targets": [{ "Id": "t1", "Arn": q_arn }] }),
    )
    .await;

    let (st, out) = eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [
                { "Source": "malf.src", "DetailType": "ev", "Detail": r#"{"n":1}"# },
                { "Source": "malf.src", "DetailType": "ev", "Detail": "{broken-json" },
                { "Source": "malf.src", "DetailType": "ev", "Detail": r#"{"n":3}"# }
            ]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(out["FailedEntryCount"], 1);
    let entries = out["Entries"].as_array().unwrap();
    assert!(entries[0]["EventId"].is_string());
    assert_eq!(entries[1]["ErrorCode"], "MalformedDetail");
    assert!(entries[2]["EventId"].is_string());

    let mut received = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while received < 2 && tokio::time::Instant::now() < deadline {
        let r = srv
            .sqs()
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(5)
            .send()
            .await
            .unwrap();
        received += r.messages().len();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(received, 2);
}

#[tokio::test]
async fn e2e_839_eb_put_events_oversized_detail_entry_failure() {
    let srv = TestServer::spawn().await;
    let huge = format!(r#"{{"pad":"{}"}}"#, "x".repeat(262_200));

    let (st, out) = eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [
                { "Source": "sz.src", "DetailType": "Big", "Detail": huge },
                { "Source": "sz.src", "DetailType": "Small", "Detail": r#"{"ok":true}"# }
            ]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(out["FailedEntryCount"], 1);
    assert_eq!(out["Entries"][0]["ErrorCode"], "ValidationException");
    assert!(out["Entries"][1]["EventId"].is_string());
}

#[tokio::test]
async fn e2e_840_eb_custom_bus_isolation_prevents_cross_bus_leakage() {
    let srv = TestServer::spawn().await;
    let custom_bus = uid("iso-bus");
    eb(&srv, "CreateEventBus", &json!({ "Name": custom_bus })).await;

    let (q_def_url, q_def_arn) = create_sqs(&srv, &uid("iso-def-q"), false).await;
    let (q_cus_url, q_cus_arn) = create_sqs(&srv, &uid("iso-cus-q"), false).await;

    let pat = json!({ "source": ["shared.src"] }).to_string();
    let r_def = uid("r-def");
    let r_cus = uid("r-cus");
    eb(
        &srv,
        "PutRule",
        &json!({ "Name": r_def, "EventPattern": pat }),
    )
    .await;
    eb(
        &srv,
        "PutTargets",
        &json!({ "Rule": r_def, "Targets": [{ "Id": "t", "Arn": q_def_arn }] }),
    )
    .await;

    eb(
        &srv,
        "PutRule",
        &json!({ "Name": r_cus, "EventBusName": custom_bus, "EventPattern": pat }),
    )
    .await;
    eb(
        &srv,
        "PutTargets",
        &json!({
            "Rule": r_cus,
            "EventBusName": custom_bus,
            "Targets": [{ "Id": "t", "Arn": q_cus_arn }]
        }),
    )
    .await;

    eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [{
                "EventBusName": custom_bus,
                "Source": "shared.src",
                "DetailType": "OnlyCustom",
                "Detail": r#"{"bus":"custom"}"#
            }]
        }),
    )
    .await;

    let r_cus_msg = srv
        .sqs()
        .receive_message()
        .queue_url(&q_cus_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    assert_eq!(r_cus_msg.messages().len(), 1);

    tokio::time::sleep(Duration::from_millis(120)).await;
    let r_def_msg = srv
        .sqs()
        .receive_message()
        .queue_url(&q_def_url)
        .send()
        .await
        .unwrap();
    assert!(
        r_def_msg.messages().is_empty(),
        "event must not leak to default bus"
    );
}
