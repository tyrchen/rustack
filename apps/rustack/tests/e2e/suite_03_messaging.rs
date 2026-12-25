//! Suite 03: SQS (Visibility/Delay/FIFO/DLQ Move), SNS (Filter/Raw/HTTP Webhook),
//! EventBridge (Pattern/Transform/DLQ/SimClock Schedule) (8 tests).

use std::time::Duration;

use aws_sdk_sqs::types::QueueAttributeName;
use http::StatusCode;
use serde_json::json;

use super::harness::{TestServer, spawn_mock_http_server, uid};

#[tokio::test]
async fn e2e_16_sqs_sdk_visibility_timeout_and_sim_clock_redelivery() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("vis"))
        .attributes(QueueAttributeName::VisibilityTimeout, "60")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("job-vis")
        .send()
        .await
        .unwrap();

    // 1st receive makes message invisible
    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(1)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages().len(), 1);

    // Immediate 2nd receive sees 0 messages
    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(1)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 0);

    // Advance SimClock +65s -> message reappears immediately
    srv.advance_clock(65, false).await;
    let r3 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(1)
        .send()
        .await
        .unwrap();
    assert_eq!(r3.messages().len(), 1);
    assert_eq!(r3.messages()[0].body(), Some("job-vis"));
}

#[tokio::test]
async fn e2e_17_sqs_sdk_delay_seconds_with_sim_clock() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("delay"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("future-msg")
        .delay_seconds(120)
        .send()
        .await
        .unwrap();

    let early = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(early.messages().len(), 0);

    srv.advance_clock(125, false).await;
    let ready = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(ready.messages().len(), 1);
    assert_eq!(ready.messages()[0].body(), Some("future-msg"));
}

#[tokio::test]
async fn e2e_18_sqs_sdk_fifo_ordering_and_dedup_window_expiry() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_name = format!("{}.fifo", uid("ord"));
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .attributes(QueueAttributeName::FifoQueue, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // Send 2 messages with same dedup ID -> 2nd deduplicated
    sqs.send_message()
        .queue_url(&q_url)
        .message_body("first")
        .message_group_id("g1")
        .message_deduplication_id("dup-1")
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&q_url)
        .message_body("first-duplicate")
        .message_group_id("g1")
        .message_deduplication_id("dup-1")
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&q_url)
        .message_body("second")
        .message_group_id("g1")
        .message_deduplication_id("dup-2")
        .send()
        .await
        .unwrap();

    // FIFO guarantees strict ordering per MessageGroupId: receive & delete 1st, then 2nd.
    let m1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(m1.messages().len(), 1);
    assert_eq!(m1.messages()[0].body(), Some("first"));
    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(m1.messages()[0].receipt_handle().unwrap())
        .send()
        .await
        .unwrap();

    let m2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(m2.messages().len(), 1);
    assert_eq!(m2.messages()[0].body(), Some("second"));
    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(m2.messages()[0].receipt_handle().unwrap())
        .send()
        .await
        .unwrap();

    // No 3rd message (duplicate was suppressed)
    let m3 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(m3.messages().len(), 0);

    // Advance SimClock past 5-minute dedup window (305s) -> same dedup ID now accepted again
    srv.advance_clock(305, false).await;
    sqs.send_message()
        .queue_url(&q_url)
        .message_body("reaccepted")
        .message_group_id("g1")
        .message_deduplication_id("dup-1")
        .send()
        .await
        .unwrap();
    let after = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(after.messages().len(), 1);
    assert_eq!(after.messages()[0].body(), Some("reaccepted"));
}

#[tokio::test]
async fn e2e_19_sqs_dlq_redrive_and_start_message_move_task() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let main_name = uid("mainq");
    let dlq_name = uid("dlq");
    let dlq_url = sqs
        .create_queue()
        .queue_name(&dlq_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let dlq_arn = format!("arn:aws:sqs:us-east-1:000000000000:{dlq_name}");
    let main_arn = format!("arn:aws:sqs:us-east-1:000000000000:{main_name}");
    let main_url = sqs
        .create_queue()
        .queue_name(&main_name)
        .attributes(
            QueueAttributeName::RedrivePolicy,
            json!({"deadLetterTargetArn": dlq_arn, "maxReceiveCount": "1"}).to_string(),
        )
        .attributes(QueueAttributeName::VisibilityTimeout, "10")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&main_url)
        .message_body("poison-pill")
        .send()
        .await
        .unwrap();

    // Receive once without deleting, then let visibility expire -> next receive moves it to DLQ
    let r1 = sqs
        .receive_message()
        .queue_url(&main_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages().len(), 1);
    srv.advance_clock(15, false).await;
    let r2 = sqs
        .receive_message()
        .queue_url(&main_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 0);

    // Move message back from DLQ to main queue via StartMessageMoveTask
    let (st, mv) = srv
        .json_rpc(
            "AmazonSQS.StartMessageMoveTask",
            &json!({ "SourceArn": dlq_arn, "DestinationArn": main_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(mv["TaskHandle"].as_str().is_some());

    let (st, list) = srv
        .json_rpc(
            "AmazonSQS.ListMessageMoveTasks",
            &json!({ "SourceArn": dlq_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list["Results"][0]["Status"], "COMPLETED");

    // Verify message returned to main queue and DLQ is empty
    let recovered = sqs
        .receive_message()
        .queue_url(&main_url)
        .send()
        .await
        .unwrap();
    assert_eq!(recovered.messages().len(), 1);
    assert_eq!(recovered.messages()[0].body(), Some("poison-pill"));
    let dlq_left = sqs
        .receive_message()
        .queue_url(&dlq_url)
        .send()
        .await
        .unwrap();
    assert_eq!(dlq_left.messages().len(), 0);
}

#[tokio::test]
async fn e2e_20_sns_fanout_to_sqs_with_filter_policy_and_raw_delivery() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_raw_name = uid("snsraw");
    let q_env_name = uid("snsenv");
    let q_raw_url = sqs
        .create_queue()
        .queue_name(&q_raw_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_env_url = sqs
        .create_queue()
        .queue_name(&q_env_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let topic_name = uid("fanout");
    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={topic_name}&Version=2010-03-31"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let topic_arn = extract_xml_tag(&xml, "TopicArn").expect("TopicArn");

    // Sub 1: Raw delivery without attribute filter
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={topic_arn}&Protocol=sqs&Endpoint=arn:aws:sqs:\
                 us-east-1:000000000000:{q_raw_name}&Attributes.entry.1.key=RawMessageDelivery&\
                 Attributes.entry.1.value=true&Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Sub 2: Envelope delivery with FilterPolicy matching tier=vip
    let fp = url_encode(r#"{"tier":["vip"]}"#);
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={topic_arn}&Protocol=sqs&Endpoint=arn:aws:sqs:\
                 us-east-1:000000000000:{q_env_name}&Attributes.entry.1.key=FilterPolicy&\
                 Attributes.entry.1.value={fp}&Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Publish without attributes -> only raw sub gets it (VIP filter skips it)
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=Publish&TopicArn={topic_arn}&Message=plain-event&Version=2010-03-31"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let m_raw = sqs
        .receive_message()
        .queue_url(&q_raw_url)
        .send()
        .await
        .unwrap();
    assert_eq!(m_raw.messages().len(), 1);
    assert_eq!(m_raw.messages()[0].body(), Some("plain-event"));
    let m_env = sqs
        .receive_message()
        .queue_url(&q_env_url)
        .send()
        .await
        .unwrap();
    assert_eq!(m_env.messages().len(), 0);
}

#[tokio::test]
async fn e2e_21_sns_http_webhook_delivery_with_headers_and_filter() {
    let srv = TestServer::spawn().await;
    let (hook_url, captured, _task) =
        spawn_mock_http_server(|_| (200, vec![], "ok".to_owned())).await;

    let topic_name = uid("wh");
    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={topic_name}&Version=2010-03-31"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let topic_arn = extract_xml_tag(&xml, "TopicArn").expect("TopicArn");

    let ep = url_encode(&format!("{hook_url}/events"));
    let fp = url_encode(r#"{"kind":["alert"]}"#);
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={topic_arn}&Protocol=http&Endpoint={ep}&Attributes.\
                 entry.1.key=FilterPolicy&Attributes.entry.1.value={fp}&Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Non-matching publish
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&TopicArn={topic_arn}&Message=noise&MessageAttributes.entry.1.\
                 Name=kind&MessageAttributes.entry.1.Value.DataType=String&MessageAttributes.\
                 entry.1.Value.StringValue=info&Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Matching publish
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&TopicArn={topic_arn}&Message=disk-full&MessageAttributes.entry.1.\
                 Name=kind&MessageAttributes.entry.1.Value.DataType=String&MessageAttributes.\
                 entry.1.Value.StringValue=alert&Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let reqs = captured.lock().await;
    assert_eq!(
        reqs.len(),
        1,
        "only matching SNS message should hit HTTP webhook"
    );
    assert_eq!(reqs[0].path, "/events");
    assert!(reqs[0].body.contains("disk-full"));
    assert!(
        reqs[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-amz-sns-message-type" && v == "Notification")
    );
}

#[tokio::test]
async fn e2e_22_eventbridge_pattern_transform_and_target_dlq_on_failure() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let ok_name = uid("ebok");
    let dlq_name = uid("ebdlq");
    let ok_url = sqs
        .create_queue()
        .queue_name(&ok_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let dlq_url = sqs
        .create_queue()
        .queue_name(&dlq_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // Rule 1: InputTransformer -> SQS
    let r1 = uid("rule-ok");
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": r1, "EventPattern": "{\"source\":[\"shop.orders\"]}" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({
                "Rule": r1,
                "Targets": [
                    {
                        "Id": "t-ok",
                        "Arn": format!("arn:aws:sqs:us-east-1:000000000000:{ok_name}"),
                        "InputTransformer": {
                            "InputPathsMap": {"oid": "$.detail.orderId"},
                            "InputTemplate": "{\"transformedOrder\": <oid>}"
                        }
                    },
                    {
                        "Id": "t-fail",
                        "Arn": "arn:aws:sns:us-east-1:000000000000:nonexistent-topic",
                        "DeadLetterConfig": {
                            "Arn": format!("arn:aws:sqs:us-east-1:000000000000:{dlq_name}")
                        }
                    }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, out) = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({
                "Entries": [{
                    "Source": "shop.orders",
                    "DetailType": "OrderPlaced",
                    "Detail": "{\"orderId\":\"ORD-777\"}"
                }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(out["FailedEntryCount"], 0);

    // Wait briefly for async EventBridge worker
    let mut ok_body = None;
    let mut dlq_body = None;
    for _ in 0..30 {
        if ok_body.is_none() {
            let m = sqs
                .receive_message()
                .queue_url(&ok_url)
                .send()
                .await
                .unwrap();
            if let Some(msg) = m.messages().first() {
                ok_body = msg.body().map(str::to_owned);
            }
        }
        if dlq_body.is_none() {
            let m = sqs
                .receive_message()
                .queue_url(&dlq_url)
                .send()
                .await
                .unwrap();
            if let Some(msg) = m.messages().first() {
                dlq_body = msg.body().map(str::to_owned);
            }
        }
        if ok_body.is_some() && dlq_body.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ok_body.unwrap().contains("ORD-777"));
    assert!(dlq_body.unwrap().contains("ORD-777"));
}

#[tokio::test]
async fn e2e_23_eventbridge_sim_clock_rate_schedule_firing() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_name = uid("schedq");
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let rule = uid("every5m");

    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": rule, "ScheduleExpression": "rate(5 minutes)", "State": "ENABLED" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({
                "Rule": rule,
                "Targets": [{"Id": "t1", "Arn": format!("arn:aws:sqs:us-east-1:000000000000:{q_name}")}]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let adv = srv.advance_clock(660, false).await;
    assert_eq!(adv["scheduledRulesFired"], 2);

    let mut received = Vec::new();
    for _ in 0..30 {
        let m = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(5)
            .send()
            .await
            .unwrap();
        for msg in m.messages() {
            if let Some(b) = msg.body() {
                received.push(b.to_owned());
            }
        }
        if received.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(received.len(), 2);
    assert!(received[0].contains("Scheduled Event"));
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_owned())
}

fn url_encode(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}
