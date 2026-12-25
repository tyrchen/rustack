//! Suite 01: SQS Standard Protocol & Attribute Edge Cases (21 tests: e2e_715..e2e_735).

use aws_sdk_sqs::{
    primitives::Blob,
    types::{MessageAttributeValue, MessageSystemAttributeName, QueueAttributeName},
};
use serde_json::json;

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_715_sqs_create_queue_idempotent_same_attributes() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let name = uid("idem-q");

    let url1 = sqs
        .create_queue()
        .queue_name(&name)
        .attributes(QueueAttributeName::VisibilityTimeout, "45")
        .attributes(QueueAttributeName::DelaySeconds, "5")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let url2 = sqs
        .create_queue()
        .queue_name(&name)
        .attributes(QueueAttributeName::VisibilityTimeout, "45")
        .attributes(QueueAttributeName::DelaySeconds, "5")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    assert_eq!(url1, url2);

    let url3 = sqs
        .create_queue()
        .queue_name(&name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    assert_eq!(url1, url3);
}

#[tokio::test]
async fn e2e_716_sqs_create_queue_conflicting_attributes_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let name = uid("conflict-q");

    sqs.create_queue()
        .queue_name(&name)
        .attributes(QueueAttributeName::VisibilityTimeout, "30")
        .send()
        .await
        .unwrap();

    let err = sqs
        .create_queue()
        .queue_name(&name)
        .attributes(QueueAttributeName::VisibilityTimeout, "90")
        .send()
        .await
        .unwrap_err();
    let msg = format!("{err:?}");
    assert!(
        msg.contains("QueueAlreadyExists") || msg.contains("different value"),
        "expected QueueAlreadyExists, got {msg}"
    );
}

#[tokio::test]
async fn e2e_717_sqs_get_queue_url_found_and_nonexistent() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let name = uid("url-q");

    let created_url = sqs
        .create_queue()
        .queue_name(&name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let fetched = sqs
        .get_queue_url()
        .queue_name(&name)
        .queue_owner_aws_account_id("000000000000")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    assert_eq!(created_url, fetched);

    let missing = sqs
        .get_queue_url()
        .queue_name(uid("does-not-exist"))
        .send()
        .await;
    assert!(missing.is_err());
}

#[tokio::test]
async fn e2e_718_sqs_get_set_all_numeric_queue_attributes() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("attrs-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.set_queue_attributes()
        .queue_url(&q_url)
        .attributes(QueueAttributeName::VisibilityTimeout, "120")
        .attributes(QueueAttributeName::MaximumMessageSize, "8192")
        .attributes(QueueAttributeName::MessageRetentionPeriod, "86400")
        .attributes(QueueAttributeName::DelaySeconds, "15")
        .attributes(QueueAttributeName::ReceiveMessageWaitTimeSeconds, "7")
        .send()
        .await
        .unwrap();

    let out = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::All)
        .send()
        .await
        .unwrap();
    let attrs = out.attributes().unwrap();
    assert_eq!(
        attrs
            .get(&QueueAttributeName::VisibilityTimeout)
            .map(String::as_str),
        Some("120")
    );
    assert_eq!(
        attrs
            .get(&QueueAttributeName::MaximumMessageSize)
            .map(String::as_str),
        Some("8192")
    );
    assert_eq!(
        attrs
            .get(&QueueAttributeName::MessageRetentionPeriod)
            .map(String::as_str),
        Some("86400")
    );
    assert_eq!(
        attrs
            .get(&QueueAttributeName::DelaySeconds)
            .map(String::as_str),
        Some("15")
    );
    assert_eq!(
        attrs
            .get(&QueueAttributeName::ReceiveMessageWaitTimeSeconds)
            .map(String::as_str),
        Some("7")
    );
}

#[tokio::test]
async fn e2e_719_sqs_invalid_attribute_ranges_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("range-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let invalid_pairs = [
        (QueueAttributeName::MaximumMessageSize, "512"),
        (QueueAttributeName::MaximumMessageSize, "300000"),
        (QueueAttributeName::VisibilityTimeout, "43201"),
        (QueueAttributeName::VisibilityTimeout, "-1"),
        (QueueAttributeName::MessageRetentionPeriod, "59"),
        (QueueAttributeName::MessageRetentionPeriod, "1209601"),
        (QueueAttributeName::DelaySeconds, "901"),
        (QueueAttributeName::ReceiveMessageWaitTimeSeconds, "21"),
    ];

    for (attr, val) in invalid_pairs {
        let res = sqs
            .set_queue_attributes()
            .queue_url(&q_url)
            .attributes(attr.clone(), val)
            .send()
            .await;
        assert!(res.is_err(), "expected {attr:?}={val} to be rejected");
    }
}

#[tokio::test]
async fn e2e_720_sqs_custom_maximum_message_size_enforced() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("custom-max"))
        .attributes(QueueAttributeName::MaximumMessageSize, "2048")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let ok_body = "a".repeat(2048);
    sqs.send_message()
        .queue_url(&q_url)
        .message_body(&ok_body)
        .send()
        .await
        .unwrap();

    let too_big = "a".repeat(2049);
    assert!(
        sqs.send_message()
            .queue_url(&q_url)
            .message_body(&too_big)
            .send()
            .await
            .is_err(),
        "body exceeding custom MaximumMessageSize must be rejected"
    );
}

#[tokio::test]
async fn e2e_721_sqs_empty_message_body_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("empty-body"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let res = sqs
        .send_message()
        .queue_url(&q_url)
        .message_body("")
        .send()
        .await;
    assert!(res.is_err(), "empty message body must be rejected");
}

#[tokio::test]
async fn e2e_722_sqs_md5_of_body_exact_rfc1321_verification() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("md5-body"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let sent = sqs
        .send_message()
        .queue_url(&q_url)
        .message_body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(
        sent.md5_of_message_body(),
        Some("5d41402abc4b2a76b9719d911017c592")
    );

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(recv.messages().len(), 1);
    assert_eq!(
        recv.messages()[0].md5_of_body(),
        Some("5d41402abc4b2a76b9719d911017c592")
    );
}

#[tokio::test]
async fn e2e_723_sqs_md5_of_message_attributes_consistent_and_sorted() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("md5-attr"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let attr_a = MessageAttributeValue::builder()
        .data_type("String")
        .string_value("one")
        .build()
        .unwrap();
    let attr_b = MessageAttributeValue::builder()
        .data_type("Number")
        .string_value("42")
        .build()
        .unwrap();

    let s1 = sqs
        .send_message()
        .queue_url(&q_url)
        .message_body("m1")
        .message_attributes("alpha", attr_a.clone())
        .message_attributes("beta", attr_b.clone())
        .send()
        .await
        .unwrap();
    let s2 = sqs
        .send_message()
        .queue_url(&q_url)
        .message_body("m2")
        .message_attributes("beta", attr_b)
        .message_attributes("alpha", attr_a)
        .send()
        .await
        .unwrap();

    let md5_1 = s1.md5_of_message_attributes().unwrap();
    let md5_2 = s2.md5_of_message_attributes().unwrap();
    assert_eq!(md5_1.len(), 32);
    assert_eq!(
        md5_1, md5_2,
        "attribute MD5 must be insertion-order agnostic"
    );

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(2)
        .message_attribute_names("All")
        .send()
        .await
        .unwrap();
    assert_eq!(recv.messages().len(), 2);
    for msg in recv.messages() {
        assert_eq!(msg.md5_of_message_attributes(), Some(md5_1));
    }
}

#[tokio::test]
async fn e2e_724_sqs_message_attributes_data_types_matrix() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("attr-types"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let raw_bytes = vec![0xDE, 0xAD, 0xBE, 0xEF];
    sqs.send_message()
        .queue_url(&q_url)
        .message_body("typed-attrs")
        .message_attributes(
            "plain_str",
            MessageAttributeValue::builder()
                .data_type("String")
                .string_value("hello")
                .build()
                .unwrap(),
        )
        .message_attributes(
            "num_val",
            MessageAttributeValue::builder()
                .data_type("Number")
                .string_value("3.14159")
                .build()
                .unwrap(),
        )
        .message_attributes(
            "bin_val",
            MessageAttributeValue::builder()
                .data_type("Binary")
                .binary_value(Blob::new(raw_bytes.clone()))
                .build()
                .unwrap(),
        )
        .message_attributes(
            "custom_str",
            MessageAttributeValue::builder()
                .data_type("String.custom.tag")
                .string_value("v2")
                .build()
                .unwrap(),
        )
        .message_attributes(
            "custom_num",
            MessageAttributeValue::builder()
                .data_type("Number.usd")
                .string_value("1999")
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .message_attribute_names("All")
        .send()
        .await
        .unwrap();
    let attrs = recv.messages()[0].message_attributes().unwrap();
    assert_eq!(attrs["plain_str"].data_type(), "String");
    assert_eq!(attrs["plain_str"].string_value(), Some("hello"));
    assert_eq!(attrs["num_val"].data_type(), "Number");
    assert_eq!(attrs["num_val"].string_value(), Some("3.14159"));
    assert_eq!(attrs["bin_val"].data_type(), "Binary");
    assert_eq!(
        attrs["bin_val"].binary_value().unwrap().as_ref(),
        raw_bytes.as_slice()
    );
    assert_eq!(attrs["custom_str"].data_type(), "String.custom.tag");
    assert_eq!(attrs["custom_str"].string_value(), Some("v2"));
    assert_eq!(attrs["custom_num"].data_type(), "Number.usd");
    assert_eq!(attrs["custom_num"].string_value(), Some("1999"));
}

#[tokio::test]
async fn e2e_725_sqs_receive_message_attribute_names_filtering() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("attr-filt"))
        .attributes(QueueAttributeName::VisibilityTimeout, "0")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("payload")
        .message_attributes(
            "alpha",
            MessageAttributeValue::builder()
                .data_type("String")
                .string_value("1")
                .build()
                .unwrap(),
        )
        .message_attributes(
            "beta",
            MessageAttributeValue::builder()
                .data_type("String")
                .string_value("2")
                .build()
                .unwrap(),
        )
        .message_attributes(
            "gamma",
            MessageAttributeValue::builder()
                .data_type("String")
                .string_value("3")
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    // Omitted: returns no user attributes
    let r_none = sqs
        .receive_message()
        .queue_url(&q_url)
        .visibility_timeout(0)
        .send()
        .await
        .unwrap();
    assert!(
        r_none.messages()[0]
            .message_attributes()
            .is_none_or(std::collections::HashMap::is_empty)
    );

    // Specific subset
    let r_sub = sqs
        .receive_message()
        .queue_url(&q_url)
        .visibility_timeout(0)
        .message_attribute_names("alpha")
        .message_attribute_names("gamma")
        .send()
        .await
        .unwrap();
    let sub = r_sub.messages()[0].message_attributes().unwrap();
    assert_eq!(sub.len(), 2);
    assert!(sub.contains_key("alpha"));
    assert!(sub.contains_key("gamma"));
    assert!(!sub.contains_key("beta"));

    // Wildcard ".*"
    let r_star = sqs
        .receive_message()
        .queue_url(&q_url)
        .visibility_timeout(0)
        .message_attribute_names(".*")
        .send()
        .await
        .unwrap();
    assert_eq!(r_star.messages()[0].message_attributes().unwrap().len(), 3);

    // "All"
    let r_all = sqs
        .receive_message()
        .queue_url(&q_url)
        .message_attribute_names("All")
        .send()
        .await
        .unwrap();
    assert_eq!(r_all.messages()[0].message_attributes().unwrap().len(), 3);
}

#[tokio::test]
async fn e2e_726_sqs_system_attributes_sent_sender_first_receive() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("sys-attrs"))
        .attributes(QueueAttributeName::VisibilityTimeout, "5")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("track-me")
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
    let sender1 = a1[&MessageSystemAttributeName::SenderId].clone();
    let sent_ts1 = a1[&MessageSystemAttributeName::SentTimestamp].clone();
    let first_recv1 = a1[&MessageSystemAttributeName::ApproximateFirstReceiveTimestamp].clone();
    assert_eq!(
        a1[&MessageSystemAttributeName::ApproximateReceiveCount],
        "1"
    );
    assert!(!sender1.is_empty());
    assert!(sent_ts1.parse::<u64>().unwrap() > 0);

    srv.advance_clock(10, false).await;

    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .message_system_attribute_names(MessageSystemAttributeName::ApproximateReceiveCount)
        .message_system_attribute_names(
            MessageSystemAttributeName::ApproximateFirstReceiveTimestamp,
        )
        .message_system_attribute_names(MessageSystemAttributeName::SentTimestamp)
        .message_system_attribute_names(MessageSystemAttributeName::SenderId)
        .send()
        .await
        .unwrap();
    let a2 = r2.messages()[0].attributes().unwrap();
    assert_eq!(
        a2[&MessageSystemAttributeName::ApproximateReceiveCount],
        "2"
    );
    assert_eq!(
        a2[&MessageSystemAttributeName::ApproximateFirstReceiveTimestamp],
        first_recv1
    );
    assert_eq!(a2[&MessageSystemAttributeName::SentTimestamp], sent_ts1);
    assert_eq!(a2[&MessageSystemAttributeName::SenderId], sender1);
}

#[tokio::test]
async fn e2e_727_sqs_receive_max_number_of_messages_exact_counts() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("max-recv"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    for i in 0..16 {
        sqs.send_message()
            .queue_url(&q_url)
            .message_body(format!("msg-{i}"))
            .send()
            .await
            .unwrap();
    }

    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(1)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages().len(), 1);

    let r5 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(r5.messages().len(), 5);

    let r10 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap();
    assert_eq!(r10.messages().len(), 10);
}

#[tokio::test]
async fn e2e_728_sqs_receive_per_call_visibility_timeout_override() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("vis-ovr"))
        .attributes(QueueAttributeName::VisibilityTimeout, "300")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("short-vis")
        .send()
        .await
        .unwrap();

    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .visibility_timeout(5)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages().len(), 1);

    srv.advance_clock(3, false).await;
    let r_mid = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert!(r_mid.messages().is_empty());

    srv.advance_clock(4, false).await;
    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 1);
    assert_eq!(r2.messages()[0].body(), Some("short-vis"));
}

#[tokio::test]
async fn e2e_729_sqs_delete_message_invalid_receipt_handle_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("bad-rh"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let err = sqs
        .delete_message()
        .queue_url(&q_url)
        .receipt_handle("not-a-valid-receipt-handle")
        .send()
        .await
        .unwrap_err();
    let msg = format!("{err:?}");
    assert!(
        msg.contains("ReceiptHandleIsInvalid"),
        "expected ReceiptHandleIsInvalid, got {msg}"
    );

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("del-me")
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

    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(&rh)
        .send()
        .await
        .unwrap();
    // Second delete with same syntactically valid handle is idempotent.
    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(&rh)
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn e2e_730_sqs_change_visibility_non_inflight_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("cmv-err"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("gone")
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
    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(&rh)
        .send()
        .await
        .unwrap();

    let err = sqs
        .change_message_visibility()
        .queue_url(&q_url)
        .receipt_handle(&rh)
        .visibility_timeout(60)
        .send()
        .await;
    assert!(
        err.is_err(),
        "changing visibility of deleted message must fail"
    );
}

#[tokio::test]
async fn e2e_731_sqs_queue_approximate_counts_transition() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("counts-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("avail-1")
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&q_url)
        .message_body("avail-2")
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&q_url)
        .message_body("delayed-1")
        .delay_seconds(60)
        .send()
        .await
        .unwrap();

    let r = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(1)
        .send()
        .await
        .unwrap();
    let rh = r.messages()[0].receipt_handle().unwrap().to_owned();

    let out = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::ApproximateNumberOfMessages)
        .attribute_names(QueueAttributeName::ApproximateNumberOfMessagesNotVisible)
        .attribute_names(QueueAttributeName::ApproximateNumberOfMessagesDelayed)
        .send()
        .await
        .unwrap();
    let a = out.attributes().unwrap();
    assert_eq!(a[&QueueAttributeName::ApproximateNumberOfMessages], "1");
    assert_eq!(
        a[&QueueAttributeName::ApproximateNumberOfMessagesNotVisible],
        "1"
    );
    assert_eq!(
        a[&QueueAttributeName::ApproximateNumberOfMessagesDelayed],
        "1"
    );

    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(&rh)
        .send()
        .await
        .unwrap();
    srv.advance_clock(65, false).await;

    let out2 = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::ApproximateNumberOfMessages)
        .attribute_names(QueueAttributeName::ApproximateNumberOfMessagesNotVisible)
        .attribute_names(QueueAttributeName::ApproximateNumberOfMessagesDelayed)
        .send()
        .await
        .unwrap();
    let a2 = out2.attributes().unwrap();
    assert_eq!(a2[&QueueAttributeName::ApproximateNumberOfMessages], "2");
    assert_eq!(
        a2[&QueueAttributeName::ApproximateNumberOfMessagesNotVisible],
        "0"
    );
    assert_eq!(
        a2[&QueueAttributeName::ApproximateNumberOfMessagesDelayed],
        "0"
    );
}

#[tokio::test]
async fn e2e_732_sqs_kms_and_sse_queue_attributes_roundtrip() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("kms-q"))
        .attributes(QueueAttributeName::KmsMasterKeyId, "alias/aws/sqs")
        .attributes(QueueAttributeName::KmsDataKeyReusePeriodSeconds, "600")
        .attributes(QueueAttributeName::SqsManagedSseEnabled, "false")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let a = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::All)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()
        .clone();
    assert_eq!(
        a.get(&QueueAttributeName::KmsMasterKeyId)
            .map(String::as_str),
        Some("alias/aws/sqs")
    );
    assert_eq!(
        a.get(&QueueAttributeName::KmsDataKeyReusePeriodSeconds)
            .map(String::as_str),
        Some("600")
    );
    assert_eq!(
        a.get(&QueueAttributeName::SqsManagedSseEnabled)
            .map(String::as_str),
        Some("false")
    );

    // Clear KmsMasterKeyId and re-enable SqsManagedSseEnabled
    sqs.set_queue_attributes()
        .queue_url(&q_url)
        .attributes(QueueAttributeName::KmsMasterKeyId, "")
        .attributes(QueueAttributeName::SqsManagedSseEnabled, "true")
        .send()
        .await
        .unwrap();

    let a2 = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::All)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()
        .clone();
    assert!(!a2.contains_key(&QueueAttributeName::KmsMasterKeyId));
    assert_eq!(
        a2.get(&QueueAttributeName::SqsManagedSseEnabled)
            .map(String::as_str),
        Some("true")
    );
}

#[tokio::test]
async fn e2e_733_sqs_redrive_policy_validation_and_clear() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let dlq_url = sqs
        .create_queue()
        .queue_name(uid("rp-dlq"))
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

    // Invalid JSON rejected
    assert!(
        sqs.create_queue()
            .queue_name(uid("rp-bad1"))
            .attributes(QueueAttributeName::RedrivePolicy, "{not-json")
            .send()
            .await
            .is_err()
    );
    // maxReceiveCount=0 rejected
    assert!(
        sqs.create_queue()
            .queue_name(uid("rp-bad2"))
            .attributes(
                QueueAttributeName::RedrivePolicy,
                json!({"deadLetterTargetArn": &dlq_arn, "maxReceiveCount": 0}).to_string()
            )
            .send()
            .await
            .is_err()
    );
    // maxReceiveCount=1001 rejected
    assert!(
        sqs.create_queue()
            .queue_name(uid("rp-bad3"))
            .attributes(
                QueueAttributeName::RedrivePolicy,
                json!({"deadLetterTargetArn": &dlq_arn, "maxReceiveCount": 1001}).to_string()
            )
            .send()
            .await
            .is_err()
    );

    // Stringified numeric maxReceiveCount accepted by AWS SQS
    let src_url = sqs
        .create_queue()
        .queue_name(uid("rp-ok"))
        .attributes(
            QueueAttributeName::RedrivePolicy,
            json!({"deadLetterTargetArn": &dlq_arn, "maxReceiveCount": "3"}).to_string(),
        )
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let a1 = sqs
        .get_queue_attributes()
        .queue_url(&src_url)
        .attribute_names(QueueAttributeName::RedrivePolicy)
        .send()
        .await
        .unwrap();
    assert!(
        a1.attributes()
            .unwrap()
            .contains_key(&QueueAttributeName::RedrivePolicy)
    );

    // Clearing RedrivePolicy with empty string
    sqs.set_queue_attributes()
        .queue_url(&src_url)
        .attributes(QueueAttributeName::RedrivePolicy, "")
        .send()
        .await
        .unwrap();
    let a2 = sqs
        .get_queue_attributes()
        .queue_url(&src_url)
        .attribute_names(QueueAttributeName::All)
        .send()
        .await
        .unwrap();
    assert!(
        !a2.attributes()
            .unwrap()
            .contains_key(&QueueAttributeName::RedrivePolicy)
    );
}

#[tokio::test]
async fn e2e_734_sqs_queue_policy_and_redrive_allow_policy_roundtrip() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("pol-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let policy = json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Sid": "AllowSend",
            "Effect": "Allow",
            "Principal": "*",
            "Action": "sqs:SendMessage",
            "Resource": "*"
        }]
    })
    .to_string();
    let allow = json!({ "redrivePermission": "allowAll" }).to_string();

    sqs.set_queue_attributes()
        .queue_url(&q_url)
        .attributes(QueueAttributeName::Policy, &policy)
        .attributes(QueueAttributeName::RedriveAllowPolicy, &allow)
        .send()
        .await
        .unwrap();

    let attrs = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::All)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()
        .clone();
    assert_eq!(
        attrs.get(&QueueAttributeName::Policy).map(String::as_str),
        Some(policy.as_str())
    );
    assert_eq!(
        attrs
            .get(&QueueAttributeName::RedriveAllowPolicy)
            .map(String::as_str),
        Some(allow.as_str())
    );

    sqs.set_queue_attributes()
        .queue_url(&q_url)
        .attributes(QueueAttributeName::Policy, "")
        .attributes(QueueAttributeName::RedriveAllowPolicy, "")
        .send()
        .await
        .unwrap();
    let cleared = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::All)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()
        .clone();
    assert!(!cleared.contains_key(&QueueAttributeName::Policy));
    assert!(!cleared.contains_key(&QueueAttributeName::RedriveAllowPolicy));
}

#[tokio::test]
async fn e2e_735_sqs_unknown_attribute_name_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("unk-attr"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let (st, body) = srv
        .json_rpc(
            "AmazonSQS.SetQueueAttributes",
            &json!({
                "QueueUrl": q_url,
                "Attributes": { "NonExistentAttributeXYZ": "123" }
            }),
        )
        .await;
    assert_eq!(st, http::StatusCode::BAD_REQUEST, "body: {body}");
}
