//! Suite 24: SQS Long Polling, Size Limits, Batch Delete Partial Failure, FIFO Group
//! Blocking, DLQ MaxReceiveCount=3 + SNS Protocol JSON/Suffix/Numeric + EventBridge
//! Permissions/Reverse Lookup + SES Domain/ConfigSet/Templates (18 tests: e2e_289..e2e_306).

use std::time::{Duration, Instant};

use aws_sdk_sqs::types::{DeleteMessageBatchRequestEntry, QueueAttributeName};
use http::StatusCode;
use serde_json::json;

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_289_sqs_oversized_message_rejected_over_256kib() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("maxsz"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let huge = "x".repeat(262_145);
    assert!(
        sqs.send_message()
            .queue_url(&q_url)
            .message_body(huge)
            .send()
            .await
            .is_err(),
        "SQS message > 256 KiB must be rejected"
    );
}

#[tokio::test]
async fn e2e_290_sqs_long_poll_wakes_immediately_on_concurrent_send() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("longpoll"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let sqs_sender = sqs.clone();
    let q_sender = q_url.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        sqs_sender
            .send_message()
            .queue_url(&q_sender)
            .message_body("wake-now")
            .send()
            .await
            .unwrap();
    });

    let t0 = Instant::now();
    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .wait_time_seconds(5)
        .send()
        .await
        .unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(recv.messages().len(), 1);
    assert_eq!(recv.messages()[0].body(), Some("wake-now"));
    assert!(
        elapsed < Duration::from_secs(2),
        "long poll should wake immediately on send (took {elapsed:?})"
    );
}

#[tokio::test]
async fn e2e_291_sqs_delete_message_batch_partial_failure() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("delbatch"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("m1")
        .send()
        .await
        .unwrap();
    let r = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    let rh = r.messages()[0].receipt_handle().unwrap().to_owned();

    let out = sqs
        .delete_message_batch()
        .queue_url(&q_url)
        .entries(
            DeleteMessageBatchRequestEntry::builder()
                .id("ok")
                .receipt_handle(&rh)
                .build()
                .unwrap(),
        )
        .entries(
            DeleteMessageBatchRequestEntry::builder()
                .id("bad")
                .receipt_handle("fake-handle-xyz")
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(out.successful().len(), 1);
    assert_eq!(out.failed().len(), 1);
    assert_eq!(out.failed()[0].id(), "bad");
}

#[tokio::test]
async fn e2e_292_sqs_untag_queue_and_list_queue_tags() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("utag"))
        .tags("k1", "v1")
        .tags("k2", "v2")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.untag_queue()
        .queue_url(&q_url)
        .tag_keys("k1")
        .send()
        .await
        .unwrap();
    let tags = sqs
        .list_queue_tags()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    let m = tags.tags().unwrap();
    assert!(!m.contains_key("k1"));
    assert_eq!(m.get("k2").map(String::as_str), Some("v2"));
}

#[tokio::test]
async fn e2e_293_sqs_fifo_strict_head_of_line_blocking_per_group() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(format!("{}.fifo", uid("hol")))
        .attributes(QueueAttributeName::FifoQueue, "true")
        .attributes(QueueAttributeName::ContentBasedDeduplication, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    for b in ["msg-1", "msg-2"] {
        sqs.send_message()
            .queue_url(&q_url)
            .message_group_id("grp-A")
            .message_body(b)
            .send()
            .await
            .unwrap();
    }

    // Receive msg-1; while inflight, msg-2 in same group MUST remain blocked
    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages()[0].body(), Some("msg-1"));

    let blocked = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert!(
        blocked.messages().is_empty(),
        "second message in same FIFO group must be blocked while first is inflight"
    );

    // Deleting msg-1 unblocks msg-2 immediately
    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(r1.messages()[0].receipt_handle().unwrap())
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
    assert_eq!(r2.messages()[0].body(), Some("msg-2"));
}

#[tokio::test]
async fn e2e_294_sqs_dlq_exact_max_receive_count_three_threshold() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let dlq_url = sqs
        .create_queue()
        .queue_name(uid("dlq3"))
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

    let redrive = json!({ "deadLetterTargetArn": dlq_arn, "maxReceiveCount": 3 }).to_string();
    let main_url = sqs
        .create_queue()
        .queue_name(uid("main3"))
        .attributes(QueueAttributeName::VisibilityTimeout, "5")
        .attributes(QueueAttributeName::RedrivePolicy, &redrive)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&main_url)
        .message_body("poison-3")
        .send()
        .await
        .unwrap();

    // 3 receives succeed from main queue
    for attempt in 1..=3 {
        let r = sqs
            .receive_message()
            .queue_url(&main_url)
            .send()
            .await
            .unwrap();
        assert_eq!(
            r.messages().len(),
            1,
            "attempt {attempt} must receive from main"
        );
        srv.advance_clock(10, false).await;
    }

    // 4th receive triggers move to DLQ
    let main_empty = sqs
        .receive_message()
        .queue_url(&main_url)
        .send()
        .await
        .unwrap();
    assert!(main_empty.messages().is_empty());

    let dlq_got = sqs
        .receive_message()
        .queue_url(&dlq_url)
        .send()
        .await
        .unwrap();
    assert_eq!(dlq_got.messages().len(), 1);
    assert_eq!(dlq_got.messages()[0].body(), Some("poison-3"));
}

#[tokio::test]
async fn e2e_295_sns_message_structure_json_per_protocol_dispatch() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Version=2010-03-31&Name={}",
                uid("mjson")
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

    let q_url = sqs
        .create_queue()
        .queue_name(uid("mjson-q"))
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

    let (_, sub_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&Version=2010-03-31&TopicArn={topic_arn}&Protocol=sqs&\
                 Endpoint={q_arn}"
            ),
        )
        .await;
    let sub_arn = sub_xml
        .split("<SubscriptionArn>")
        .nth(1)
        .unwrap()
        .split("</SubscriptionArn>")
        .next()
        .unwrap()
        .to_owned();
    let _ = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetSubscriptionAttributes&Version=2010-03-31&SubscriptionArn={sub_arn}&\
                 AttributeName=RawMessageDelivery&AttributeValue=true"
            ),
        )
        .await;

    let msg_enc = "%7B%22default%22%3A%22fallback%22%2C%22sqs%22%3A%22sqs-specific-body%22%7D";
    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&Version=2010-03-31&TopicArn={topic_arn}&MessageStructure=json&\
                 Message={msg_enc}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "Publish json structure failed: {xml}");

    let r = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r.messages()[0].body(), Some("sqs-specific-body"));
}

#[tokio::test]
async fn e2e_296_sns_filter_policy_suffix_and_numeric_bounds() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Version=2010-03-31&Name={}",
                uid("sufnum")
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
    let q_url = sqs
        .create_queue()
        .queue_name(uid("sufnum-q"))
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
    let (_, sub_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&Version=2010-03-31&TopicArn={topic_arn}&Protocol=sqs&\
                 Endpoint={q_arn}"
            ),
        )
        .await;
    let sub_arn = sub_xml
        .split("<SubscriptionArn>")
        .nth(1)
        .unwrap()
        .split("</SubscriptionArn>")
        .next()
        .unwrap()
        .to_owned();

    // {"file":[{"suffix":".csv"}],"size":[{"numeric":[">",10,"<=",100]}]}
    let pol = "%7B%22file%22%3A%5B%7B%22suffix%22%3A%22.csv%22%7D%5D%2C%22size%22%3A%5B%7B%\
               22numeric%22%3A%5B%22%3E%22%2C10%2C%22%3C%3D%22%2C100%5D%7D%5D%7D";
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetSubscriptionAttributes&Version=2010-03-31&SubscriptionArn={sub_arn}&\
                 AttributeName=FilterPolicy&AttributeValue={pol}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Rejected: size == 10 (not > 10)
    let _ = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&Version=2010-03-31&TopicArn={topic_arn}&Message=too-small&\
                 MessageAttributes.entry.1.Name=file&MessageAttributes.entry.1.Value.\
                 DataType=String&MessageAttributes.entry.1.Value.StringValue=a.csv&\
                 MessageAttributes.entry.2.Name=size&MessageAttributes.entry.2.Value.\
                 DataType=Number&MessageAttributes.entry.2.Value.StringValue=10"
            ),
        )
        .await;

    // Accepted: size == 50, suffix == .csv
    let _ = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&Version=2010-03-31&TopicArn={topic_arn}&Message=just-right&\
                 MessageAttributes.entry.1.Name=file&MessageAttributes.entry.1.Value.\
                 DataType=String&MessageAttributes.entry.1.Value.StringValue=b.csv&\
                 MessageAttributes.entry.2.Name=size&MessageAttributes.entry.2.Value.\
                 DataType=Number&MessageAttributes.entry.2.Value.StringValue=50"
            ),
        )
        .await;

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap();
    assert_eq!(recv.messages().len(), 1);
    assert!(recv.messages()[0].body().unwrap().contains("just-right"));
}

#[tokio::test]
async fn e2e_297_sns_list_subscriptions_and_get_subscription_attributes() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Version=2010-03-31&Name={}", uid("lsub")),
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
    let q_url = sqs
        .create_queue()
        .queue_name(uid("lsub-q"))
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

    let (_, sub_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&Version=2010-03-31&TopicArn={topic_arn}&Protocol=sqs&\
                 Endpoint={q_arn}"
            ),
        )
        .await;
    let sub_arn = sub_xml
        .split("<SubscriptionArn>")
        .nth(1)
        .unwrap()
        .split("</SubscriptionArn>")
        .next()
        .unwrap()
        .to_owned();

    let (st, list_xml) = srv
        .form_rpc("sns", "Action=ListSubscriptions&Version=2010-03-31")
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(list_xml.contains(&sub_arn));

    let (st, attr_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=GetSubscriptionAttributes&Version=2010-03-31&SubscriptionArn={sub_arn}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(attr_xml.contains(&topic_arn));
}

#[tokio::test]
async fn e2e_298_sns_publish_batch_ten_entries_and_over_limit_rejection() {
    let srv = TestServer::spawn().await;
    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Version=2010-03-31&Name={}", uid("pbat")),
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

    let mut form = format!("Action=PublishBatch&Version=2010-03-31&TopicArn={topic_arn}");
    for i in 1..=10 {
        let _ = std::fmt::Write::write_fmt(
            &mut form,
            format_args!(
                "&PublishBatchRequestEntries.member.{i}.Id=id{i}&PublishBatchRequestEntries.\
                 member.{i}.Message=m{i}"
            ),
        );
    }
    let (st, xml) = srv.form_rpc("sns", &form).await;
    assert_eq!(st, StatusCode::OK, "PublishBatch 10 failed: {xml}");
    assert!(xml.contains("<Id>id10</Id>"));

    // 11 entries rejected
    form.push_str(
        "&PublishBatchRequestEntries.member.11.Id=id11&PublishBatchRequestEntries.member.11.\
         Message=m11",
    );
    let (st_err, _) = srv.form_rpc("sns", &form).await;
    assert_eq!(st_err, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_299_eventbridge_list_rule_names_by_target_and_list_buses() {
    let srv = TestServer::spawn().await;
    let bus = uid("eb-list");
    let _ = srv
        .json_rpc("AWSEvents.CreateEventBus", &json!({ "Name": bus }))
        .await;

    let (st, buses) = srv
        .json_rpc(
            "AWSEvents.ListEventBuses",
            &json!({ "NamePrefix": &bus[..7] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        buses["EventBuses"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["Name"] == bus)
    );

    let target_arn = "arn:aws:sqs:us-east-1:000000000000:rev-q";
    let r1 = uid("rev-r1");
    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": r1, "EventBusName": bus, "EventPattern": "{\"source\":[\"a\"]}" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({
                "Rule": r1,
                "EventBusName": bus,
                "Targets": [{ "Id": "t1", "Arn": target_arn }]
            }),
        )
        .await;

    let (st, rev) = srv
        .json_rpc(
            "AWSEvents.ListRuleNamesByTarget",
            &json!({ "EventBusName": bus, "TargetArn": target_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        rev["RuleNames"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == &r1)
    );
}

#[tokio::test]
async fn e2e_300_eventbridge_put_and_remove_bus_permission() {
    let srv = TestServer::spawn().await;
    let bus = uid("eb-perm");
    let _ = srv
        .json_rpc("AWSEvents.CreateEventBus", &json!({ "Name": bus }))
        .await;

    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutPermission",
            &json!({
                "EventBusName": bus,
                "Action": "events:PutEvents",
                "Principal": "111122223333",
                "StatementId": "AllowPartner"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, desc) = srv
        .json_rpc("AWSEvents.DescribeEventBus", &json!({ "Name": bus }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(desc["Policy"].as_str().unwrap().contains("AllowPartner"));

    let (st, _) = srv
        .json_rpc(
            "AWSEvents.RemovePermission",
            &json!({ "EventBusName": bus, "StatementId": "AllowPartner" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_301_eventbridge_input_static_and_input_path_extraction() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("eb-ipath"))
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

    let rule = uid("eb-ip");
    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": rule, "EventPattern": "{\"source\":[\"extract\"]}", "State": "ENABLED" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({
                "Rule": rule,
                "Targets": [{ "Id": "t1", "Arn": q_arn, "InputPath": "$.detail.payload" }]
            }),
        )
        .await;

    let _ = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({
                "Entries": [{
                    "Source": "extract",
                    "DetailType": "Test",
                    "Detail": "{\"payload\":{\"code\":42}}"
                }]
            }),
        )
        .await;

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(recv.messages().len(), 1);
    assert!(recv.messages()[0].body().unwrap().contains("42"));
}

#[tokio::test]
async fn e2e_302_eventbridge_put_events_over_ten_entries_rejected() {
    let srv = TestServer::spawn().await;
    let entries: Vec<_> = (0..11)
        .map(|i| json!({ "Source": "s", "DetailType": "t", "Detail": format!("{{\"i\":{i}}}") }))
        .collect();
    let (st, _) = srv
        .json_rpc("AWSEvents.PutEvents", &json!({ "Entries": entries }))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_303_ses_verify_domain_identity_and_send_statistics() {
    let srv = TestServer::spawn().await;

    let (st, dom_xml) = srv
        .form_rpc(
            "ses",
            "Action=VerifyDomainIdentity&Version=2010-12-01&Domain=acme.example.org",
        )
        .await;
    assert_eq!(st, StatusCode::OK, "VerifyDomainIdentity failed: {dom_xml}");
    assert!(dom_xml.contains("<VerificationToken>"));

    let (st, stats_xml) = srv
        .form_rpc("ses", "Action=GetSendStatistics&Version=2010-12-01")
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(stats_xml.contains("GetSendStatisticsResponse"));
}

#[tokio::test]
async fn e2e_304_ses_configuration_set_crud() {
    let srv = TestServer::spawn().await;
    let cs = uid("cfgset");

    let (st, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=CreateConfigurationSet&Version=2010-12-01&ConfigurationSet.Name={cs}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, list_xml) = srv
        .form_rpc("ses", "Action=ListConfigurationSets&Version=2010-12-01")
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(list_xml.contains(&cs));

    let (st, desc_xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DescribeConfigurationSet&Version=2010-12-01&ConfigurationSetName={cs}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(desc_xml.contains(&cs));

    let (st, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=DeleteConfigurationSet&Version=2010-12-01&ConfigurationSetName={cs}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_305_ses_update_template_and_list_templates() {
    let srv = TestServer::spawn().await;
    let tpl = uid("upd-tpl");

    let (st, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CreateTemplate&Version=2010-12-01&Template.TemplateName={tpl}&Template.\
                 SubjectPart=V1&Template.TextPart=BodyV1"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=UpdateTemplate&Version=2010-12-01&Template.TemplateName={tpl}&Template.\
                 SubjectPart=V2&Template.TextPart=BodyV2"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, got) = srv
        .form_rpc(
            "ses",
            &format!("Action=GetTemplate&Version=2010-12-01&TemplateName={tpl}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got.contains("BodyV2"));

    let (st, list) = srv
        .form_rpc("ses", "Action=ListTemplates&Version=2010-12-01")
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(list.contains(&tpl));
}

#[tokio::test]
async fn e2e_306_sqs_queue_url_nonexistent_and_invalid_queue_name_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    assert!(
        sqs.get_queue_url()
            .queue_name("does-not-exist-queue")
            .send()
            .await
            .is_err()
    );
    assert!(
        sqs.create_queue()
            .queue_name("invalid queue name with spaces!")
            .send()
            .await
            .is_err()
    );
}
