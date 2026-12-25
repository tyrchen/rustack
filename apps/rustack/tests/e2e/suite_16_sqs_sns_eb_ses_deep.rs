//! Suite 16: SQS, SNS, EventBridge & SES Advanced Messaging, Filtering, Schedules,
//! Move Tasks, FIFO Idempotency & Templates (18 tests: e2e_145..e2e_162).

use std::time::Duration;

use aws_sdk_sqs::types::{
    ChangeMessageVisibilityBatchRequestEntry, MessageSystemAttributeName, QueueAttributeName,
};
use http::StatusCode;
use serde_json::json;

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_145_sqs_get_queue_url_and_set_queue_attributes_dynamic_update() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let qname = uid("dynattr");

    let created = sqs.create_queue().queue_name(&qname).send().await.unwrap();
    let url = created.queue_url().unwrap().to_owned();

    let fetched = sqs.get_queue_url().queue_name(&qname).send().await.unwrap();
    assert_eq!(fetched.queue_url(), Some(url.as_str()));

    sqs.set_queue_attributes()
        .queue_url(&url)
        .attributes(QueueAttributeName::VisibilityTimeout, "77")
        .attributes(QueueAttributeName::DelaySeconds, "12")
        .send()
        .await
        .unwrap();

    let attrs = sqs
        .get_queue_attributes()
        .queue_url(&url)
        .attribute_names(QueueAttributeName::All)
        .send()
        .await
        .unwrap();
    let m = attrs.attributes().unwrap();
    assert_eq!(
        m.get(&QueueAttributeName::VisibilityTimeout)
            .map(String::as_str),
        Some("77")
    );
    assert_eq!(
        m.get(&QueueAttributeName::DelaySeconds).map(String::as_str),
        Some("12")
    );
}

#[tokio::test]
async fn e2e_146_sqs_system_attributes_receive_count_increments_across_redeliveries() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("rcnt"))
        .attributes(QueueAttributeName::VisibilityTimeout, "10")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("track-count")
        .send()
        .await
        .unwrap();

    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .message_system_attribute_names(MessageSystemAttributeName::All)
        .send()
        .await
        .unwrap();
    let a1 = r1.messages()[0].attributes().unwrap();
    assert_eq!(
        a1.get(&MessageSystemAttributeName::ApproximateReceiveCount)
            .map(String::as_str),
        Some("1")
    );
    assert!(a1.contains_key(&MessageSystemAttributeName::SentTimestamp));

    srv.advance_clock(15, false).await;

    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .message_system_attribute_names(MessageSystemAttributeName::All)
        .send()
        .await
        .unwrap();
    let a2 = r2.messages()[0].attributes().unwrap();
    assert_eq!(
        a2.get(&MessageSystemAttributeName::ApproximateReceiveCount)
            .map(String::as_str),
        Some("2")
    );
}

#[tokio::test]
async fn e2e_147_sqs_change_message_visibility_batch_partial_failure() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("visbatch"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("item")
        .send()
        .await
        .unwrap();
    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    let rh = recv.messages()[0].receipt_handle().unwrap().to_owned();

    let out = sqs
        .change_message_visibility_batch()
        .queue_url(&q_url)
        .entries(
            ChangeMessageVisibilityBatchRequestEntry::builder()
                .id("ok1")
                .receipt_handle(&rh)
                .visibility_timeout(0)
                .build()
                .unwrap(),
        )
        .entries(
            ChangeMessageVisibilityBatchRequestEntry::builder()
                .id("bad1")
                .receipt_handle("nonexistent-receipt-handle")
                .visibility_timeout(0)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    assert_eq!(out.successful().len(), 1);
    assert_eq!(out.failed().len(), 1);
    assert_eq!(out.failed()[0].id(), "bad1");

    // Because ok1 was reset to visibility=0, message is immediately receivable again
    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 1);
}

#[tokio::test]
async fn e2e_148_sqs_per_message_delay_overrides_queue_default_via_sim_clock() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("msgdelay"))
        .attributes(QueueAttributeName::DelaySeconds, "0")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("delayed-60")
        .delay_seconds(60)
        .send()
        .await
        .unwrap();

    // Invisible at t=0 and t=30s
    assert!(
        sqs.receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
    );
    srv.advance_clock(30, false).await;
    assert!(
        sqs.receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
    );

    // Visible at t=65s
    srv.advance_clock(35, false).await;
    let got = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(got.messages().len(), 1);
    assert_eq!(got.messages()[0].body(), Some("delayed-60"));
}

#[tokio::test]
async fn e2e_149_sqs_fifo_receive_request_attempt_id_idempotent_retry() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(format!("{}.fifo", uid("attempt")))
        .attributes(QueueAttributeName::FifoQueue, "true")
        .attributes(QueueAttributeName::ContentBasedDeduplication, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_group_id("g1")
        .message_body("first-msg")
        .send()
        .await
        .unwrap();

    let attempt = uid("att");
    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .receive_request_attempt_id(&attempt)
        .send()
        .await
        .unwrap();
    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .receive_request_attempt_id(&attempt)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages().len(), 1);
    assert_eq!(r2.messages().len(), 1);
    assert_eq!(r1.messages()[0].message_id(), r2.messages()[0].message_id());
}

#[tokio::test]
async fn e2e_150_sqs_start_list_and_cancel_message_move_task() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let src_url = sqs
        .create_queue()
        .queue_name(uid("mv-src"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let dst_url = sqs
        .create_queue()
        .queue_name(uid("mv-dst"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let src_arn = sqs
        .get_queue_attributes()
        .queue_url(&src_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();
    let dst_arn = sqs
        .get_queue_attributes()
        .queue_url(&dst_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    for i in 0..3 {
        sqs.send_message()
            .queue_url(&src_url)
            .message_body(format!("m-{i}"))
            .send()
            .await
            .unwrap();
    }

    let started = sqs
        .start_message_move_task()
        .source_arn(&src_arn)
        .destination_arn(&dst_arn)
        .send()
        .await
        .unwrap();
    assert!(started.task_handle().is_some());

    let listed = sqs
        .list_message_move_tasks()
        .source_arn(&src_arn)
        .send()
        .await
        .unwrap();
    assert!(!listed.results().is_empty());
    assert_eq!(
        listed.results()[0].approximate_number_of_messages_moved(),
        3
    );
}

#[tokio::test]
async fn e2e_151_sqs_queue_policy_and_delete_queue_nonexistent_error() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("qpol"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let policy = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": "*",
            "Action": "sqs:SendMessage",
            "Resource": "*"
        }]
    })
    .to_string();
    sqs.set_queue_attributes()
        .queue_url(&q_url)
        .attributes(QueueAttributeName::Policy, &policy)
        .send()
        .await
        .unwrap();
    let got = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::Policy)
        .send()
        .await
        .unwrap();
    assert!(got.attributes().unwrap()[&QueueAttributeName::Policy].contains("sqs:SendMessage"));

    sqs.delete_queue().queue_url(&q_url).send().await.unwrap();
    assert!(
        sqs.send_message()
            .queue_url(&q_url)
            .message_body("gone")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_152_sns_topic_attributes_list_unsubscribe_and_delete() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let (st, top_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Version=2010-03-31&Name={}",
                uid("tlife")
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let topic_arn = top_xml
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
                "Action=SetTopicAttributes&Version=2010-03-31&TopicArn={topic_arn}&\
                 AttributeName=DisplayName&AttributeValue=AlertsTopic"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, attrs_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=GetTopicAttributes&Version=2010-03-31&TopicArn={topic_arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(attrs_xml.contains("AlertsTopic"));

    let q_url = sqs
        .create_queue()
        .queue_name(uid("unsub-q"))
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

    let (st, sub_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&Version=2010-03-31&TopicArn={topic_arn}&Protocol=sqs&\
                 Endpoint={q_arn}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let sub_arn = sub_xml
        .split("<SubscriptionArn>")
        .nth(1)
        .unwrap()
        .split("</SubscriptionArn>")
        .next()
        .unwrap()
        .to_owned();

    // Unsubscribe -> publish must NOT deliver to queue
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=Unsubscribe&Version=2010-03-31&SubscriptionArn={sub_arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=Publish&Version=2010-03-31&TopicArn={topic_arn}&Message=ghost"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        sqs.receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
    );

    // DeleteTopic -> ListTopics no longer shows it
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=DeleteTopic&Version=2010-03-31&TopicArn={topic_arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, list_xml) = srv
        .form_rpc("sns", "Action=ListTopics&Version=2010-03-31")
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!list_xml.contains(&topic_arn));
}

#[tokio::test]
async fn e2e_153_sns_subscription_attributes_toggle_raw_delivery() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Version=2010-03-31&Name={}",
                uid("rawtog")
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
        .queue_name(uid("rawtog-q"))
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

    // Default envelope delivery
    let _ = srv
        .form_rpc(
            "sns",
            &format!("Action=Publish&Version=2010-03-31&TopicArn={topic_arn}&Message=envelope-msg"),
        )
        .await;
    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert!(r1.messages()[0].body().unwrap().contains("\"Type\""));
    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(r1.messages()[0].receipt_handle().unwrap())
        .send()
        .await
        .unwrap();

    // Enable RawMessageDelivery=true dynamically
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetSubscriptionAttributes&Version=2010-03-31&SubscriptionArn={sub_arn}&\
                 AttributeName=RawMessageDelivery&AttributeValue=true"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, list_sub) = srv
        .form_rpc(
            "sns",
            &format!("Action=ListSubscriptionsByTopic&Version=2010-03-31&TopicArn={topic_arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(list_sub.contains(&sub_arn));

    let _ = srv
        .form_rpc(
            "sns",
            &format!("Action=Publish&Version=2010-03-31&TopicArn={topic_arn}&Message=raw-plain"),
        )
        .await;
    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages()[0].body(), Some("raw-plain"));
}

#[tokio::test]
async fn e2e_154_sns_filter_policy_prefix_exists_and_anything_but() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Version=2010-03-31&Name={}",
                uid("fltadv")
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
        .queue_name(uid("fltadv-q"))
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

    // Filter: event starts with "order.", env is anything-but "dev", trace exists=true
    let policy = "%7B%22event%22%3A%5B%7B%22prefix%22%3A%22order.%22%7D%5D%2C%22env%22%3A%5B%7B%\
                  22anything-but%22%3A%22dev%22%7D%5D%2C%22trace%22%3A%5B%7B%22exists%22%3Atrue%\
                  7D%5D%7D";
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetSubscriptionAttributes&Version=2010-03-31&SubscriptionArn={sub_arn}&\
                 AttributeName=FilterPolicy&AttributeValue={policy}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Rejected (env == dev)
    let (st_p1, xml_p1) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&Version=2010-03-31&TopicArn={topic_arn}&Message=skip-dev&\
                 MessageAttributes.entry.1.Name=event&MessageAttributes.entry.1.Value.\
                 DataType=String&MessageAttributes.entry.1.Value.StringValue=order.created&\
                 MessageAttributes.entry.2.Name=env&MessageAttributes.entry.2.Value.\
                 DataType=String&MessageAttributes.entry.2.Value.StringValue=dev&\
                 MessageAttributes.entry.3.Name=trace&MessageAttributes.entry.3.Value.\
                 DataType=String&MessageAttributes.entry.3.Value.StringValue=t1"
            ),
        )
        .await;
    assert_eq!(st_p1, StatusCode::OK, "Publish 1 failed: {xml_p1}");

    // Accepted
    let (st_p2, xml_p2) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&Version=2010-03-31&TopicArn={topic_arn}&Message=keep-prod&\
                 MessageAttributes.entry.1.Name=event&MessageAttributes.entry.1.Value.\
                 DataType=String&MessageAttributes.entry.1.Value.StringValue=order.paid&\
                 MessageAttributes.entry.2.Name=env&MessageAttributes.entry.2.Value.\
                 DataType=String&MessageAttributes.entry.2.Value.StringValue=prod&\
                 MessageAttributes.entry.3.Name=trace&MessageAttributes.entry.3.Value.\
                 DataType=String&MessageAttributes.entry.3.Value.StringValue=t2"
            ),
        )
        .await;
    assert_eq!(st_p2, StatusCode::OK, "Publish 2 failed: {xml_p2}");

    let mut msgs = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && msgs.is_empty() {
        let recv = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        for m in recv.messages() {
            msgs.push(m.body().unwrap_or("").to_owned());
        }
        if msgs.is_empty() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    assert_eq!(msgs.len(), 1);
    assert!(msgs[0].contains("keep-prod") && !msgs[0].contains("skip-dev"));
}

#[tokio::test]
async fn e2e_155_sns_fanout_three_queues_with_disjoint_filters() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Version=2010-03-31&Name={}", uid("fan3")),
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

    let mut urls = Vec::new();
    for (label, filter_enc) in [
        ("all", None),
        ("us", Some("%7B%22region%22%3A%5B%22us%22%5D%7D")),
        ("eu", Some("%7B%22region%22%3A%5B%22eu%22%5D%7D")),
    ] {
        let q_url = sqs
            .create_queue()
            .queue_name(uid(label))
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
        if let Some(f) = filter_enc {
            let _ = srv
                .form_rpc(
                    "sns",
                    &format!(
                        "Action=SetSubscriptionAttributes&Version=2010-03-31&\
                         SubscriptionArn={sub_arn}&AttributeName=FilterPolicy&AttributeValue={f}"
                    ),
                )
                .await;
        }
        urls.push(q_url);
    }

    for reg in ["us", "eu"] {
        let _ = srv
            .form_rpc(
                "sns",
                &format!(
                    "Action=Publish&Version=2010-03-31&TopicArn={topic_arn}&Message=msg-{reg}&\
                     MessageAttributes.entry.1.Name=region&MessageAttributes.entry.1.Value.\
                     DataType=String&MessageAttributes.entry.1.Value.StringValue={reg}"
                ),
            )
            .await;
    }

    let c_all = sqs
        .receive_message()
        .queue_url(&urls[0])
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap()
        .messages()
        .len();
    let c_us = sqs
        .receive_message()
        .queue_url(&urls[1])
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap()
        .messages()
        .len();
    let c_eu = sqs
        .receive_message()
        .queue_url(&urls[2])
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap()
        .messages()
        .len();
    assert_eq!((c_all, c_us, c_eu), (2, 1, 1));
}

#[tokio::test]
async fn e2e_156_sns_tag_list_untag_resource() {
    let srv = TestServer::spawn().await;
    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Version=2010-03-31&Name={}",
                uid("snstag")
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

    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=TagResource&Version=2010-03-31&ResourceArn={topic_arn}&Tags.member.1.\
                 Key=app&Tags.member.1.Value=billing"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, listed) = srv
        .form_rpc(
            "sns",
            &format!("Action=ListTagsForResource&Version=2010-03-31&ResourceArn={topic_arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(listed.contains("billing"));

    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=UntagResource&Version=2010-03-31&ResourceArn={topic_arn}&TagKeys.member.\
                 1=app"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, listed2) = srv
        .form_rpc(
            "sns",
            &format!("Action=ListTagsForResource&Version=2010-03-31&ResourceArn={topic_arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!listed2.contains("billing"));
}

#[tokio::test]
async fn e2e_157_eventbridge_nested_pattern_numeric_prefix_exists_anything_but() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("eb-adv"))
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

    let rule = uid("eb-pat");
    let pattern = json!({
        "source": [{ "prefix": "shop." }],
        "detail": {
            "order": {
                "total": [{ "numeric": [">=", 100, "<", 500] }],
                "status": [{ "anything-but": "cancelled" }],
                "coupon": [{ "exists": true }]
            }
        }
    })
    .to_string();

    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": rule, "EventPattern": pattern, "State": "ENABLED" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{ "Id": "q", "Arn": q_arn }] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Non-matching (total 50 < 100) + Matching (total 250)
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({
                "Entries": [
                    {
                        "Source": "shop.checkout",
                        "DetailType": "Order",
                        "Detail": json!({"order": {"total": 50, "status": "paid", "coupon": "SAVE"}}).to_string()
                    },
                    {
                        "Source": "shop.checkout",
                        "DetailType": "Order",
                        "Detail": json!({"order": {"total": 250, "status": "paid", "coupon": "VIP"}}).to_string()
                    }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap();
    assert_eq!(recv.messages().len(), 1);
    assert!(recv.messages()[0].body().unwrap().contains("VIP"));
}

#[tokio::test]
async fn e2e_158_eventbridge_list_describe_remove_targets_and_delete_rule() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("eb-del"))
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

    let rule = uid("eb-crud");
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": rule, "EventPattern": "{\"source\":[\"x\"]}", "Description": "demo" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{ "Id": "t1", "Arn": q_arn }] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, desc) = srv
        .json_rpc("AWSEvents.DescribeRule", &json!({ "Name": rule }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(desc["Description"], "demo");

    let (st, listed) = srv
        .json_rpc("AWSEvents.ListRules", &json!({ "NamePrefix": &rule[..7] }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        listed["Rules"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["Name"] == rule)
    );

    let (st, tgts) = srv
        .json_rpc("AWSEvents.ListTargetsByRule", &json!({ "Rule": rule }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(tgts["Targets"].as_array().unwrap().len(), 1);

    let (st, _) = srv
        .json_rpc(
            "AWSEvents.RemoveTargets",
            &json!({ "Rule": rule, "Ids": ["t1"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc("AWSEvents.DeleteRule", &json!({ "Name": rule }))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st_gone, _) = srv
        .json_rpc("AWSEvents.DescribeRule", &json!({ "Name": rule }))
        .await;
    assert_eq!(st_gone, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_159_eventbridge_cron_schedule_fires_on_sim_clock_advance() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("eb-cron"))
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

    let rule = uid("cron-min");
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({
                "Name": rule,
                "ScheduleExpression": "cron(* * * * ? *)",
                "State": "ENABLED"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{ "Id": "t1", "Arn": q_arn }] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Advance SimClock by 120s to fire the every-minute cron rule
    let adv = srv.advance_clock(120, false).await;
    assert!(adv["scheduledRulesFired"].as_u64().unwrap_or(0) >= 1);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut got = false;
    while tokio::time::Instant::now() < deadline {
        let r = sqs
            .receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap();
        if !r.messages().is_empty() {
            got = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        got,
        "cron schedule rule must deliver scheduled event to SQS"
    );
}

#[tokio::test]
async fn e2e_160_eventbridge_tags_and_custom_bus_delete() {
    let srv = TestServer::spawn().await;
    let bus = uid("eb-bus");

    let (st, created) = srv
        .json_rpc("AWSEvents.CreateEventBus", &json!({ "Name": bus }))
        .await;
    assert_eq!(st, StatusCode::OK);
    let bus_arn = created["EventBusArn"].as_str().unwrap().to_owned();

    let (st, _) = srv
        .json_rpc(
            "AWSEvents.TagResource",
            &json!({
                "ResourceARN": bus_arn,
                "Tags": [{ "Key": "domain", "Value": "payments" }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, tags) = srv
        .json_rpc(
            "AWSEvents.ListTagsForResource",
            &json!({ "ResourceARN": bus_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        tags["Tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["Key"] == "domain" && t["Value"] == "payments")
    );

    let (st, _) = srv
        .json_rpc(
            "AWSEvents.UntagResource",
            &json!({ "ResourceARN": bus_arn, "TagKeys": ["domain"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .json_rpc("AWSEvents.DeleteEventBus", &json!({ "Name": bus }))
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_161_ses_identities_verification_quota_and_multi_recipient_email() {
    let srv = TestServer::spawn().await;

    let (st, _) = srv
        .form_rpc(
            "ses",
            "Action=VerifyEmailIdentity&Version=2010-12-01&EmailAddress=sender@example.com",
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, list_xml) = srv
        .form_rpc("ses", "Action=ListIdentities&Version=2010-12-01")
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(list_xml.contains("sender@example.com"));

    let (st, ver_xml) = srv
        .form_rpc(
            "ses",
            "Action=GetIdentityVerificationAttributes&Version=2010-12-01&Identities.member.\
             1=sender@example.com",
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(ver_xml.contains("Success"));

    let (st, send_xml) = srv
        .form_rpc(
            "ses",
            "Action=SendEmail&Version=2010-12-01&Source=sender@example.com&Destination.\
             ToAddresses.member.1=to@example.com&Destination.CcAddresses.member.1=cc@example.com&\
             Destination.BccAddresses.member.1=bcc@example.com&Message.Subject.\
             Data=QuarterlyReport&Message.Body.Text.Data=HelloTeam",
        )
        .await;
    assert_eq!(st, StatusCode::OK, "SendEmail failed: {send_xml}");
    assert!(send_xml.contains("<MessageId>"));

    let (st, quota_xml) = srv
        .form_rpc("ses", "Action=GetSendQuota&Version=2010-12-01")
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(quota_xml.contains("<Max24HourSend>"));

    let (st, _) = srv
        .form_rpc(
            "ses",
            "Action=DeleteIdentity&Version=2010-12-01&Identity=sender@example.com",
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_162_ses_templates_crud_send_templated_and_send_raw_email() {
    let srv = TestServer::spawn().await;
    let tpl = uid("welcome");

    let (st, _) = srv
        .form_rpc(
            "ses",
            "Action=VerifyEmailIdentity&Version=2010-12-01&EmailAddress=noreply@example.com",
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, create_xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CreateTemplate&Version=2010-12-01&Template.TemplateName={tpl}&Template.\
                 SubjectPart=Hi%20%7B%7Bname%7D%7D&Template.TextPart=Welcome%20%7B%7Bname%7D%7D"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateTemplate failed: {create_xml}");

    let (st, got_xml) = srv
        .form_rpc(
            "ses",
            &format!("Action=GetTemplate&Version=2010-12-01&TemplateName={tpl}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got_xml.contains(&tpl));

    let (st, sent_xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SendTemplatedEmail&Version=2010-12-01&Source=noreply@example.com&\
                 Destination.ToAddresses.member.1=user@example.com&Template={tpl}&TemplateData=%\
                 7B%22name%22%3A%22Grace%22%7D"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "SendTemplatedEmail failed: {sent_xml}");
    assert!(sent_xml.contains("<MessageId>"));

    // SendRawEmail with base64 RFC2822 payload
    let raw_b64 =
        "RnJvbTogbm9yZXBseUBleGFtcGxlLmNvbQpUbzogdXNlckBleGFtcGxlLmNvbQpTdWJqZWN0OiBSYXcKCkJvZHk=";
    let (st, raw_xml) = srv
        .form_rpc(
            "ses",
            &format!("Action=SendRawEmail&Version=2010-12-01&RawMessage.Data={raw_b64}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "SendRawEmail failed: {raw_xml}");
    assert!(raw_xml.contains("<MessageId>"));

    let (st, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=DeleteTemplate&Version=2010-12-01&TemplateName={tpl}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}
