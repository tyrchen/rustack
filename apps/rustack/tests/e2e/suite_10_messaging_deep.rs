//! Suite 10: Messaging Deep Coverage — SQS Batch/Visibility/Purge/Tags/FIFO Multi-Group,
//! SNS FIFO & PublishBatch & Body-Scope Filter & SNS→Lambda, EventBridge Custom Bus & Multi-Target
//! (10 tests).

use std::time::Duration;

use aws_sdk_lambda::{
    primitives::Blob as LambdaBlob,
    types::{Environment, FunctionCode, Runtime},
};
use aws_sdk_sqs::{
    primitives::Blob as SqsBlob,
    types::{
        DeleteMessageBatchRequestEntry, MessageAttributeValue, QueueAttributeName,
        SendMessageBatchRequestEntry,
    },
};
use http::StatusCode;
use serde_json::json;

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

#[tokio::test]
async fn e2e_73_sqs_batch_send_message_attributes_delete_batch_and_limit_error() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("batch"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let mut entries = Vec::new();
    for i in 0u8..10 {
        entries.push(
            SendMessageBatchRequestEntry::builder()
                .id(format!("m{i}"))
                .message_body(format!("payload-{i}"))
                .message_attributes(
                    "traceId",
                    MessageAttributeValue::builder()
                        .data_type("String")
                        .string_value(format!("tr-{i}"))
                        .build()
                        .unwrap(),
                )
                .message_attributes(
                    "rawBin",
                    MessageAttributeValue::builder()
                        .data_type("Binary")
                        .binary_value(SqsBlob::new(vec![i, 0xAB]))
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        );
    }
    let sent = sqs
        .send_message_batch()
        .queue_url(&q_url)
        .set_entries(Some(entries))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.successful().len(), 10);

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(10)
        .message_attribute_names("All")
        .send()
        .await
        .unwrap();
    assert_eq!(recv.messages().len(), 10);
    assert!(
        recv.messages()[0]
            .message_attributes()
            .unwrap()
            .contains_key("traceId")
    );
    assert!(
        recv.messages()[0]
            .message_attributes()
            .unwrap()
            .contains_key("rawBin")
    );

    let del_entries: Vec<_> = recv
        .messages()
        .iter()
        .enumerate()
        .map(|(i, m)| {
            DeleteMessageBatchRequestEntry::builder()
                .id(format!("d{i}"))
                .receipt_handle(m.receipt_handle().unwrap())
                .build()
                .unwrap()
        })
        .collect();
    let del = sqs
        .delete_message_batch()
        .queue_url(&q_url)
        .set_entries(Some(del_entries))
        .send()
        .await
        .unwrap();
    assert_eq!(del.successful().len(), 10);

    // Negative: >10 batch entries rejected
    let too_many: Vec<_> = (0..11)
        .map(|i| {
            SendMessageBatchRequestEntry::builder()
                .id(format!("x{i}"))
                .message_body("x")
                .build()
                .unwrap()
        })
        .collect();
    assert!(
        sqs.send_message_batch()
            .queue_url(&q_url)
            .set_entries(Some(too_many))
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_74_sqs_change_message_visibility_zero_requeue_and_extend() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("cmv"))
        .attributes(QueueAttributeName::VisibilityTimeout, "60")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("nack-me")
        .send()
        .await
        .unwrap();
    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    let rh1 = r1.messages()[0].receipt_handle().unwrap().to_owned();

    // ChangeMessageVisibility(0) immediately makes it visible again
    sqs.change_message_visibility()
        .queue_url(&q_url)
        .receipt_handle(&rh1)
        .visibility_timeout(0)
        .send()
        .await
        .unwrap();

    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 1);
    let rh2 = r2.messages()[0].receipt_handle().unwrap().to_owned();

    // Extend visibility to 300s -> still invisible after 100s, visible after 310s
    sqs.change_message_visibility()
        .queue_url(&q_url)
        .receipt_handle(&rh2)
        .visibility_timeout(300)
        .send()
        .await
        .unwrap();
    srv.advance_clock(100, false).await;
    assert_eq!(
        sqs.receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .len(),
        0
    );
    srv.advance_clock(210, false).await;
    assert_eq!(
        sqs.receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .len(),
        1
    );
}

#[tokio::test]
async fn e2e_75_sqs_purge_queue_tags_and_list_queues_prefix() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let prefix = uid("pq");
    let q_name = format!("{prefix}-jobs");
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    for i in 0u8..5 {
        sqs.send_message()
            .queue_url(&q_url)
            .message_body(format!("m-{i}"))
            .send()
            .await
            .unwrap();
    }
    let attrs = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::ApproximateNumberOfMessages)
        .send()
        .await
        .unwrap();
    assert_eq!(
        attrs.attributes().unwrap()[&QueueAttributeName::ApproximateNumberOfMessages],
        "5"
    );

    sqs.purge_queue().queue_url(&q_url).send().await.unwrap();
    let after = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::ApproximateNumberOfMessages)
        .send()
        .await
        .unwrap();
    assert_eq!(
        after.attributes().unwrap()[&QueueAttributeName::ApproximateNumberOfMessages],
        "0"
    );

    sqs.tag_queue()
        .queue_url(&q_url)
        .tags("env", "staging")
        .send()
        .await
        .unwrap();
    let tags = sqs
        .list_queue_tags()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(tags.tags().unwrap()["env"], "staging");
    sqs.untag_queue()
        .queue_url(&q_url)
        .tag_keys("env")
        .send()
        .await
        .unwrap();

    let listed = sqs
        .list_queues()
        .queue_name_prefix(&prefix)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.queue_urls().len(), 1);
}

#[tokio::test]
async fn e2e_76_sqs_fifo_content_based_dedup_and_multi_group_parallel_receive() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_name = format!("{}.fifo", uid("cbd"));
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .attributes(QueueAttributeName::FifoQueue, "true")
        .attributes(QueueAttributeName::ContentBasedDeduplication, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // Identical body without explicit MessageDeduplicationId -> deduplicated automatically
    sqs.send_message()
        .queue_url(&q_url)
        .message_group_id("gA")
        .message_body("same")
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&q_url)
        .message_group_id("gA")
        .message_body("same")
        .send()
        .await
        .unwrap();
    // Different group gB with distinct body -> delivered in same receive batch alongside gA
    sqs.send_message()
        .queue_url(&q_url)
        .message_group_id("gB")
        .message_body("other")
        .send()
        .await
        .unwrap();

    let r = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(r.messages().len(), 2);
}

#[tokio::test]
async fn e2e_77_sqs_move_task_empty_source_and_missing_arn_negative() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let src = uid("esrc");
    let dst = uid("edst");
    sqs.create_queue().queue_name(&src).send().await.unwrap();
    sqs.create_queue().queue_name(&dst).send().await.unwrap();

    let (st, mv) = srv
        .json_rpc(
            "AmazonSQS.StartMessageMoveTask",
            &json!({
                "SourceArn": format!("arn:aws:sqs:us-east-1:000000000000:{src}"),
                "DestinationArn": format!("arn:aws:sqs:us-east-1:000000000000:{dst}")
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(mv["TaskHandle"].as_str().is_some());

    // Negative: nonexistent source ARN returns 400
    let (st_err, _) = srv
        .json_rpc(
            "AmazonSQS.StartMessageMoveTask",
            &json!({ "SourceArn": "arn:aws:sqs:us-east-1:000000000000:no-such-q" }),
        )
        .await;
    assert_eq!(st_err, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_78_sns_fifo_topic_publish_batch_and_standard_to_fifo_rejection() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_fifo = format!("{}.fifo", uid("snsfq"));
    let q_url = sqs
        .create_queue()
        .queue_name(&q_fifo)
        .attributes(QueueAttributeName::FifoQueue, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // Create FIFO SNS topic
    let t_fifo = format!("{}.fifo", uid("snsft"));
    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Name={t_fifo}&Attributes.entry.1.key=FifoTopic&Attributes.\
                 entry.1.value=true&Attributes.entry.2.key=ContentBasedDeduplication&Attributes.\
                 entry.2.value=true&Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t_arn = extract_xml(&xml, "TopicArn").unwrap();

    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={t_arn}&Protocol=sqs&Endpoint=arn:aws:sqs:us-east-1:\
                 000000000000:{q_fifo}&Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // PublishBatch with 2 entries in same group
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=PublishBatch&TopicArn={t_arn}&PublishBatchRequestEntries.member.1.Id=e1&\
                 PublishBatchRequestEntries.member.1.Message=m1&PublishBatchRequestEntries.member.\
                 1.MessageGroupId=g1&PublishBatchRequestEntries.member.2.Id=e2&\
                 PublishBatchRequestEntries.member.2.Message=m2&PublishBatchRequestEntries.member.\
                 2.MessageGroupId=g1&Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages().len(), 1);
    assert!(r1.messages()[0].body().unwrap().contains("m1"));

    // Negative: standard SNS topic subscribing to a FIFO SQS queue must be rejected
    let t_std = uid("snsstd");
    let (_, std_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={t_std}&Version=2010-03-31"),
        )
        .await;
    let std_arn = extract_xml(&std_xml, "TopicArn").unwrap();
    let (st_bad, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={std_arn}&Protocol=sqs&Endpoint=arn:aws:sqs:us-east-1:\
                 000000000000:{q_fifo}&Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_79_sns_filter_policy_message_body_scope_numeric_range() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_name = uid("bodyf");
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let t_name = uid("bodyft");
    let (_, xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={t_name}&Version=2010-03-31"),
        )
        .await;
    let t_arn = extract_xml(&xml, "TopicArn").unwrap();

    let fp = url_enc(r#"{"price":[{"numeric":[">=",100,"<",500]}],"region":[{"prefix":"us-"}]}"#);
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={t_arn}&Protocol=sqs&Endpoint=arn:aws:sqs:us-east-1:\
                 000000000000:{q_name}&Attributes.entry.1.key=FilterPolicy&Attributes.entry.1.\
                 value={fp}&Attributes.entry.2.key=FilterPolicyScope&Attributes.entry.2.\
                 value=MessageBody&Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Non-matching (price too low)
    let m1 = url_enc(r#"{"price":50,"region":"us-east-1"}"#);
    srv.form_rpc(
        "sns",
        &format!("Action=Publish&TopicArn={t_arn}&Message={m1}&Version=2010-03-31"),
    )
    .await;
    // Matching
    let m2 = url_enc(r#"{"price":250,"region":"us-west-2"}"#);
    srv.form_rpc(
        "sns",
        &format!("Action=Publish&TopicArn={t_arn}&Message={m2}&Version=2010-03-31"),
    )
    .await;

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(recv.messages().len(), 1);
    assert!(recv.messages()[0].body().unwrap().contains("250"));
}

#[tokio::test]
async fn e2e_80_sns_fanout_to_lambda_hot_reload_standard_event_format() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, captured, _task) =
        spawn_mock_http_server(|_| (200, vec![], json!({"ack": true}).to_string())).await;

    let fn_name = uid("snslam");
    let created = lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(LambdaBlob::new(minimal_lambda_zip()))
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
    let fn_arn = url_enc(created.function_arn().unwrap());

    let t_name = uid("snslamt");
    let (_, xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={t_name}&Version=2010-03-31"),
        )
        .await;
    let t_arn = extract_xml(&xml, "TopicArn").unwrap();

    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={t_arn}&Protocol=lambda&Endpoint={fn_arn}&\
                 Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&TopicArn={t_arn}&Subject=Alert&Message=hello-lambda&\
                 Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    for _ in 0..30 {
        if !captured.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 1);
    let ev: serde_json::Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(ev["Records"][0]["EventSource"], "aws:sns");
    assert_eq!(ev["Records"][0]["Sns"]["Message"], "hello-lambda");
    assert_eq!(ev["Records"][0]["Sns"]["Subject"], "Alert");
}

#[tokio::test]
async fn e2e_81_eventbridge_custom_bus_disable_enable_and_test_pattern() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let bus = uid("custombus");
    let q_name = uid("cbq");
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let (st, _) = srv
        .json_rpc("AWSEvents.CreateEventBus", &json!({"Name": bus}))
        .await;
    assert_eq!(st, StatusCode::OK);

    let rule = uid("cbrule");
    let pattern = r#"{"source":["payments"],"detail":{"amount":[{"numeric":[">",10]}]}}"#;
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({"Name": rule, "EventBusName": bus, "EventPattern": pattern}),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({
                "Rule": rule,
                "EventBusName": bus,
                "Targets": [{"Id": "q1", "Arn": format!("arn:aws:sqs:us-east-1:000000000000:{q_name}")}]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // TestEventPattern true vs false
    let (st, tp_yes) = srv
        .json_rpc(
            "AWSEvents.TestEventPattern",
            &json!({
                "EventPattern": pattern,
                "Event": "{\"source\":\"payments\",\"detail\":{\"amount\":50}}"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(tp_yes["Result"], true);
    let (_, tp_no) = srv
        .json_rpc(
            "AWSEvents.TestEventPattern",
            &json!({
                "EventPattern": pattern,
                "Event": "{\"source\":\"payments\",\"detail\":{\"amount\":5}}"
            }),
        )
        .await;
    assert_eq!(tp_no["Result"], false);

    // Disable rule -> event is NOT delivered
    srv.json_rpc(
        "AWSEvents.DisableRule",
        &json!({"Name": rule, "EventBusName": bus}),
    )
    .await;
    srv.json_rpc(
        "AWSEvents.PutEvents",
        &json!({"Entries":[{"EventBusName": bus, "Source": "payments", "DetailType": "Paid", "Detail": "{\"amount\":99}"}]}),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        sqs.receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .len(),
        0
    );

    // Re-enable rule -> event IS delivered
    srv.json_rpc(
        "AWSEvents.EnableRule",
        &json!({"Name": rule, "EventBusName": bus}),
    )
    .await;
    srv.json_rpc(
        "AWSEvents.PutEvents",
        &json!({"Entries":[{"EventBusName": bus, "Source": "payments", "DetailType": "Paid", "Detail": "{\"amount\":99}"}]}),
    )
    .await;
    let mut got = false;
    for _ in 0..30 {
        if !sqs
            .receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
        {
            got = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(got);
}

#[tokio::test]
async fn e2e_82_eventbridge_multi_target_fanout_to_sns_and_kinesis() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_name = uid("ebsnsq");
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // SNS -> SQS
    let t_name = uid("ebsnst");
    let (_, xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={t_name}&Version=2010-03-31"),
        )
        .await;
    let t_arn = extract_xml(&xml, "TopicArn").unwrap();
    srv.form_rpc(
        "sns",
        &format!(
            "Action=Subscribe&TopicArn={t_arn}&Protocol=sqs&Endpoint=arn:aws:sqs:us-east-1:\
             000000000000:{q_name}&Version=2010-03-31"
        ),
    )
    .await;

    // Kinesis stream
    let stream = uid("ebkin");
    srv.json_rpc(
        "Kinesis_20131202.CreateStream",
        &json!({"StreamName": stream, "ShardCount": 1}),
    )
    .await;
    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({"StreamName": stream}),
        )
        .await;
    let stream_arn = desc["StreamDescription"]["StreamARN"]
        .as_str()
        .unwrap()
        .to_owned();
    let shard_id = desc["StreamDescription"]["Shards"][0]["ShardId"]
        .as_str()
        .unwrap()
        .to_owned();

    let rule = uid("fanrule");
    srv.json_rpc(
        "AWSEvents.PutRule",
        &json!({"Name": rule, "EventPattern": "{\"source\":[\"mesh\"]}"}),
    )
    .await;
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({
                "Rule": rule,
                "Targets": [
                    {"Id": "sns-tgt", "Arn": t_arn},
                    {"Id": "kin-tgt", "Arn": stream_arn}
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, pe) = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({"Entries":[{"Source": "mesh", "DetailType": "Ping", "Detail": "{\"v\":123}"}]}),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(pe["FailedEntryCount"], 0);

    // Check SNS -> SQS received it
    let mut sqs_ok = false;
    for _ in 0..30 {
        if !sqs
            .receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
        {
            sqs_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        sqs_ok,
        "EventBridge -> SNS -> SQS target should receive event"
    );

    // Check Kinesis stream received it
    let (_, it) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({"StreamName": stream, "ShardId": shard_id, "ShardIteratorType": "TRIM_HORIZON"}),
        )
        .await;
    let (_, recs) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({"ShardIterator": it["ShardIterator"]}),
        )
        .await;
    assert!(
        !recs["Records"].as_array().unwrap().is_empty(),
        "EventBridge -> Kinesis should receive record"
    );
}

fn extract_xml(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_owned())
}

fn url_enc(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}
