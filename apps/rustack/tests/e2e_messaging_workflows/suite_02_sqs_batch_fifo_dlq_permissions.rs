//! Suite 02: SQS Batch, FIFO, DLQ, Move Tasks, Permissions, Tags & Pagination
//! (21 tests: e2e_736..e2e_756).

use std::collections::HashSet;

use aws_sdk_sqs::types::{
    ChangeMessageVisibilityBatchRequestEntry, DeleteMessageBatchRequestEntry,
    MessageAttributeValue, MessageSystemAttributeName, QueueAttributeName,
    SendMessageBatchRequestEntry,
};
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_736_sqs_send_message_batch_ten_valid_and_attributes() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("batch10"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let mut req = sqs.send_message_batch().queue_url(&q_url);
    for i in 0..10 {
        req = req.entries(
            SendMessageBatchRequestEntry::builder()
                .id(format!("id-{i}"))
                .message_body(format!("body-{i}"))
                .message_attributes(
                    "idx",
                    MessageAttributeValue::builder()
                        .data_type("Number")
                        .string_value(i.to_string())
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        );
    }
    let out = req.send().await.unwrap();
    assert_eq!(out.successful().len(), 10);
    assert!(out.failed().is_empty());
    let ids: HashSet<&str> = out
        .successful()
        .iter()
        .map(aws_sdk_sqs::types::SendMessageBatchResultEntry::message_id)
        .collect();
    assert_eq!(ids.len(), 10);
    assert!(
        out.successful()
            .iter()
            .all(|e| e.md5_of_message_attributes().is_some())
    );
}

#[tokio::test]
async fn e2e_737_sqs_send_message_batch_over_ten_and_empty_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("batch-bounds"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let mut req11 = sqs.send_message_batch().queue_url(&q_url);
    for i in 0..11 {
        req11 = req11.entries(
            SendMessageBatchRequestEntry::builder()
                .id(format!("e{i}"))
                .message_body("x")
                .build()
                .unwrap(),
        );
    }
    assert!(req11.send().await.is_err(), ">10 entries must fail");

    let empty = sqs.send_message_batch().queue_url(&q_url).send().await;
    assert!(empty.is_err(), "empty batch must fail");
}

#[tokio::test]
async fn e2e_738_sqs_send_message_batch_duplicate_id_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("batch-dup"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let err = sqs
        .send_message_batch()
        .queue_url(&q_url)
        .entries(
            SendMessageBatchRequestEntry::builder()
                .id("dup-1")
                .message_body("a")
                .build()
                .unwrap(),
        )
        .entries(
            SendMessageBatchRequestEntry::builder()
                .id("dup-1")
                .message_body("b")
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap_err();
    let msg = format!("{err:?}");
    assert!(
        msg.contains("BatchEntryIdsNotDistinct") || msg.contains("distinct"),
        "unexpected err: {msg}"
    );
}

#[tokio::test]
async fn e2e_739_sqs_send_message_batch_partial_entry_failure() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("batch-partial"))
        .attributes(QueueAttributeName::MaximumMessageSize, "1024")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let out = sqs
        .send_message_batch()
        .queue_url(&q_url)
        .entries(
            SendMessageBatchRequestEntry::builder()
                .id("good")
                .message_body("small payload")
                .build()
                .unwrap(),
        )
        .entries(
            SendMessageBatchRequestEntry::builder()
                .id("oversized")
                .message_body("z".repeat(2048))
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    assert_eq!(out.successful().len(), 1);
    assert_eq!(out.successful()[0].id(), "good");
    assert_eq!(out.failed().len(), 1);
    assert_eq!(out.failed()[0].id(), "oversized");
    assert!(out.failed()[0].sender_fault());
}

#[tokio::test]
async fn e2e_740_sqs_delete_message_batch_duplicate_id_and_over_ten_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("delbatch-val"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let dup_err = sqs
        .delete_message_batch()
        .queue_url(&q_url)
        .entries(
            DeleteMessageBatchRequestEntry::builder()
                .id("same")
                .receipt_handle("rh1")
                .build()
                .unwrap(),
        )
        .entries(
            DeleteMessageBatchRequestEntry::builder()
                .id("same")
                .receipt_handle("rh2")
                .build()
                .unwrap(),
        )
        .send()
        .await;
    assert!(dup_err.is_err());

    let mut req11 = sqs.delete_message_batch().queue_url(&q_url);
    for i in 0..11 {
        req11 = req11.entries(
            DeleteMessageBatchRequestEntry::builder()
                .id(format!("d{i}"))
                .receipt_handle(format!("rh{i}"))
                .build()
                .unwrap(),
        );
    }
    assert!(req11.send().await.is_err());
}

#[tokio::test]
async fn e2e_741_sqs_change_visibility_batch_zero_requeue_and_extend() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("cmv-batch"))
        .attributes(QueueAttributeName::VisibilityTimeout, "20")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("requeue-now")
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&q_url)
        .message_body("keep-hidden")
        .send()
        .await
        .unwrap();

    let r = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(2)
        .send()
        .await
        .unwrap();
    assert_eq!(r.messages().len(), 2);

    let (rh_zero, rh_ext) = if r.messages()[0].body() == Some("requeue-now") {
        (
            r.messages()[0].receipt_handle().unwrap().to_owned(),
            r.messages()[1].receipt_handle().unwrap().to_owned(),
        )
    } else {
        (
            r.messages()[1].receipt_handle().unwrap().to_owned(),
            r.messages()[0].receipt_handle().unwrap().to_owned(),
        )
    };

    let out = sqs
        .change_message_visibility_batch()
        .queue_url(&q_url)
        .entries(
            ChangeMessageVisibilityBatchRequestEntry::builder()
                .id("z")
                .receipt_handle(&rh_zero)
                .visibility_timeout(0)
                .build()
                .unwrap(),
        )
        .entries(
            ChangeMessageVisibilityBatchRequestEntry::builder()
                .id("e")
                .receipt_handle(&rh_ext)
                .visibility_timeout(120)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(out.successful().len(), 2);
    assert!(out.failed().is_empty());

    // Immediately receivable: only "requeue-now"
    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 1);
    assert_eq!(r2.messages()[0].body(), Some("requeue-now"));
    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(r2.messages()[0].receipt_handle().unwrap())
        .send()
        .await
        .unwrap();

    // Advance 40s (> queue default 20s, < extended 120s): still hidden
    srv.advance_clock(40, false).await;
    let r3 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert!(r3.messages().is_empty());

    // Advance 90s more (> 120s total): now visible
    srv.advance_clock(90, false).await;
    let r4 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r4.messages().len(), 1);
    assert_eq!(r4.messages()[0].body(), Some("keep-hidden"));
}

#[tokio::test]
async fn e2e_742_sqs_fifo_suffix_and_attribute_mismatch_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    // FifoQueue=true without .fifo suffix -> rejected
    assert!(
        sqs.create_queue()
            .queue_name(uid("no-suffix"))
            .attributes(QueueAttributeName::FifoQueue, "true")
            .send()
            .await
            .is_err()
    );
    // .fifo suffix with FifoQueue=false -> rejected
    assert!(
        sqs.create_queue()
            .queue_name(format!("{}.fifo", uid("bad-flag")))
            .attributes(QueueAttributeName::FifoQueue, "false")
            .send()
            .await
            .is_err()
    );
    // ContentBasedDeduplication on standard queue -> rejected
    assert!(
        sqs.create_queue()
            .queue_name(uid("std-cbd"))
            .attributes(QueueAttributeName::ContentBasedDeduplication, "true")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_743_sqs_fifo_missing_group_id_and_dedup_id_rejected() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(format!("{}.fifo", uid("fifo-req")))
        .attributes(QueueAttributeName::FifoQueue, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // Missing MessageGroupId
    assert!(
        sqs.send_message()
            .queue_url(&q_url)
            .message_body("no-group")
            .message_deduplication_id("d1")
            .send()
            .await
            .is_err()
    );
    // Missing MessageDeduplicationId when ContentBasedDeduplication is false
    assert!(
        sqs.send_message()
            .queue_url(&q_url)
            .message_body("no-dedup")
            .message_group_id("g1")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_744_sqs_fifo_explicit_dedup_id_ignores_different_body() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(format!("{}.fifo", uid("fifo-exp")))
        .attributes(QueueAttributeName::FifoQueue, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let s1 = sqs
        .send_message()
        .queue_url(&q_url)
        .message_body("first-version")
        .message_group_id("g1")
        .message_deduplication_id("same-dedup-id")
        .send()
        .await
        .unwrap();
    let s2 = sqs
        .send_message()
        .queue_url(&q_url)
        .message_body("second-different-body")
        .message_group_id("g1")
        .message_deduplication_id("same-dedup-id")
        .send()
        .await
        .unwrap();

    assert_eq!(s1.message_id(), s2.message_id());
    assert!(s1.sequence_number().is_some());

    let r = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(r.messages().len(), 1);
    assert_eq!(r.messages()[0].body(), Some("first-version"));
}

#[tokio::test]
async fn e2e_745_sqs_fifo_content_based_dedup_different_bodies_distinct() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(format!("{}.fifo", uid("fifo-cbd")))
        .attributes(QueueAttributeName::FifoQueue, "true")
        .attributes(QueueAttributeName::ContentBasedDeduplication, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let s1 = sqs
        .send_message()
        .queue_url(&q_url)
        .message_body("alpha")
        .message_group_id("g1")
        .send()
        .await
        .unwrap();
    let s1_dup = sqs
        .send_message()
        .queue_url(&q_url)
        .message_body("alpha")
        .message_group_id("g1")
        .send()
        .await
        .unwrap();
    let s2 = sqs
        .send_message()
        .queue_url(&q_url)
        .message_body("beta")
        .message_group_id("g1")
        .send()
        .await
        .unwrap();

    assert_eq!(s1.message_id(), s1_dup.message_id());
    assert_ne!(s1.message_id(), s2.message_id());
    let seq1: u128 = s1.sequence_number().unwrap().parse().unwrap();
    let seq2: u128 = s2.sequence_number().unwrap().parse().unwrap();
    assert!(seq2 > seq1, "sequence numbers must strictly increase");
}

#[tokio::test]
async fn e2e_746_sqs_fifo_multi_group_independent_ordering_and_unblock() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(format!("{}.fifo", uid("fifo-grp")))
        .attributes(QueueAttributeName::FifoQueue, "true")
        .attributes(QueueAttributeName::ContentBasedDeduplication, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    for (grp, body) in [("grpA", "a1"), ("grpA", "a2"), ("grpB", "b1")] {
        sqs.send_message()
            .queue_url(&q_url)
            .message_group_id(grp)
            .message_body(body)
            .send()
            .await
            .unwrap();
    }

    // Receive 1 -> gets a1; grpA is now blocked while grpB remains receivable
    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(1)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages()[0].body(), Some("a1"));
    let rh_a1 = r1.messages()[0].receipt_handle().unwrap().to_owned();

    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 1);
    assert_eq!(r2.messages()[0].body(), Some("b1"));

    // Delete a1 -> unblocks a2
    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(&rh_a1)
        .send()
        .await
        .unwrap();
    let r3 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(r3.messages().len(), 1);
    assert_eq!(r3.messages()[0].body(), Some("a2"));
}

#[tokio::test]
async fn e2e_747_sqs_fifo_system_attributes_group_dedup_sequence() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(format!("{}.fifo", uid("fifo-sys")))
        .attributes(QueueAttributeName::FifoQueue, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let sent = sqs
        .send_message()
        .queue_url(&q_url)
        .message_body("fifo-meta")
        .message_group_id("orders-42")
        .message_deduplication_id("dedup-99")
        .send()
        .await
        .unwrap();

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .message_system_attribute_names(MessageSystemAttributeName::All)
        .send()
        .await
        .unwrap();
    let attrs = recv.messages()[0].attributes().unwrap();
    assert_eq!(
        attrs
            .get(&MessageSystemAttributeName::MessageGroupId)
            .map(String::as_str),
        Some("orders-42")
    );
    assert_eq!(
        attrs
            .get(&MessageSystemAttributeName::MessageDeduplicationId)
            .map(String::as_str),
        Some("dedup-99")
    );
    assert_eq!(
        attrs
            .get(&MessageSystemAttributeName::SequenceNumber)
            .map(String::as_str),
        sent.sequence_number()
    );
}

#[tokio::test]
async fn e2e_748_sqs_dlq_max_receive_count_one_and_two_boundaries() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    for max_rc in [1, 2] {
        let dlq_url = sqs
            .create_queue()
            .queue_name(uid(&format!("dlq-rc{max_rc}")))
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

        let src_url = sqs
            .create_queue()
            .queue_name(uid(&format!("src-rc{max_rc}")))
            .attributes(QueueAttributeName::VisibilityTimeout, "2")
            .attributes(
                QueueAttributeName::RedrivePolicy,
                json!({
                    "deadLetterTargetArn": &dlq_arn,
                    "maxReceiveCount": max_rc
                })
                .to_string(),
            )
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

        sqs.send_message()
            .queue_url(&src_url)
            .message_body(format!("poison-{max_rc}"))
            .send()
            .await
            .unwrap();

        for attempt in 1..=max_rc {
            let r = sqs
                .receive_message()
                .queue_url(&src_url)
                .send()
                .await
                .unwrap();
            assert_eq!(r.messages().len(), 1, "attempt {attempt} of {max_rc}");
            srv.advance_clock(5, false).await;
        }

        // Next receive triggers DLQ handoff
        let r_empty = sqs
            .receive_message()
            .queue_url(&src_url)
            .send()
            .await
            .unwrap();
        assert!(r_empty.messages().is_empty());

        let dlq_r = sqs
            .receive_message()
            .queue_url(&dlq_url)
            .message_system_attribute_names(MessageSystemAttributeName::All)
            .wait_time_seconds(2)
            .send()
            .await
            .unwrap();
        assert_eq!(dlq_r.messages().len(), 1);
        assert_eq!(
            dlq_r.messages()[0].body(),
            Some(format!("poison-{max_rc}").as_str())
        );
        assert_eq!(
            dlq_r.messages()[0]
                .attributes()
                .unwrap()
                .get(&MessageSystemAttributeName::DeadLetterQueueSourceArn)
                .map(String::as_str),
            Some(src_arn.as_str())
        );
    }
}

#[tokio::test]
async fn e2e_749_sqs_dlq_redrive_allow_policy_by_queue_and_deny_all() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let dlq_url = sqs
        .create_queue()
        .queue_name(uid("allow-dlq"))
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

    let allowed_url = sqs
        .create_queue()
        .queue_name(uid("allowed-src"))
        .attributes(QueueAttributeName::VisibilityTimeout, "2")
        .attributes(
            QueueAttributeName::RedrivePolicy,
            json!({"deadLetterTargetArn": &dlq_arn, "maxReceiveCount": 1}).to_string(),
        )
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let allowed_arn = sqs
        .get_queue_attributes()
        .queue_url(&allowed_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let denied_url = sqs
        .create_queue()
        .queue_name(uid("denied-src"))
        .attributes(QueueAttributeName::VisibilityTimeout, "2")
        .attributes(
            QueueAttributeName::RedrivePolicy,
            json!({"deadLetterTargetArn": &dlq_arn, "maxReceiveCount": 1}).to_string(),
        )
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // Restrict DLQ to only allowed_arn
    sqs.set_queue_attributes()
        .queue_url(&dlq_url)
        .attributes(
            QueueAttributeName::RedriveAllowPolicy,
            json!({
                "redrivePermission": "byQueue",
                "sourceQueueArns": [&allowed_arn]
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();

    // Send & exhaust denied source -> must NOT land in DLQ
    sqs.send_message()
        .queue_url(&denied_url)
        .message_body("blocked-msg")
        .send()
        .await
        .unwrap();
    let _ = sqs
        .receive_message()
        .queue_url(&denied_url)
        .send()
        .await
        .unwrap();
    srv.advance_clock(5, false).await;
    let _ = sqs
        .receive_message()
        .queue_url(&denied_url)
        .send()
        .await
        .unwrap();
    let dlq_check = sqs
        .receive_message()
        .queue_url(&dlq_url)
        .send()
        .await
        .unwrap();
    assert!(
        dlq_check.messages().is_empty(),
        "denied source must not reach DLQ"
    );

    // Send & exhaust allowed source -> MUST land in DLQ
    sqs.send_message()
        .queue_url(&allowed_url)
        .message_body("permitted-msg")
        .send()
        .await
        .unwrap();
    let _ = sqs
        .receive_message()
        .queue_url(&allowed_url)
        .send()
        .await
        .unwrap();
    srv.advance_clock(5, false).await;
    let _ = sqs
        .receive_message()
        .queue_url(&allowed_url)
        .send()
        .await
        .unwrap();
    let dlq_ok = sqs
        .receive_message()
        .queue_url(&dlq_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    assert_eq!(dlq_ok.messages().len(), 1);
    assert_eq!(dlq_ok.messages()[0].body(), Some("permitted-msg"));
}

#[tokio::test]
async fn e2e_750_sqs_list_dead_letter_source_queues_multiple_sources() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let dlq_url = sqs
        .create_queue()
        .queue_name(uid("multi-dlq"))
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

    let mut src_urls = Vec::new();
    for i in 0..3 {
        let u = sqs
            .create_queue()
            .queue_name(uid(&format!("dlq-src-{i}")))
            .attributes(
                QueueAttributeName::RedrivePolicy,
                json!({"deadLetterTargetArn": &dlq_arn, "maxReceiveCount": 3}).to_string(),
            )
            .send()
            .await
            .unwrap()
            .queue_url()
            .unwrap()
            .to_owned();
        src_urls.push(u);
    }

    let list1 = sqs
        .list_dead_letter_source_queues()
        .queue_url(&dlq_url)
        .send()
        .await
        .unwrap();
    assert_eq!(list1.queue_urls().len(), 3);
    for u in &src_urls {
        assert!(list1.queue_urls().contains(u));
    }

    // Clear RedrivePolicy on first source queue -> list shrinks to 2
    sqs.set_queue_attributes()
        .queue_url(&src_urls[0])
        .attributes(QueueAttributeName::RedrivePolicy, "")
        .send()
        .await
        .unwrap();
    let list2 = sqs
        .list_dead_letter_source_queues()
        .queue_url(&dlq_url)
        .send()
        .await
        .unwrap();
    assert_eq!(list2.queue_urls().len(), 2);
    assert!(!list2.queue_urls().contains(&src_urls[0]));
}

#[tokio::test]
async fn e2e_751_sqs_message_move_task_to_custom_destination_and_list() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let src_url = sqs
        .create_queue()
        .queue_name(uid("mv-dlq"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let dst_url = sqs
        .create_queue()
        .queue_name(uid("mv-dest"))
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
            .message_body(format!("moved-{i}"))
            .send()
            .await
            .unwrap();
    }

    let handle = sqs
        .start_message_move_task()
        .source_arn(&src_arn)
        .destination_arn(&dst_arn)
        .send()
        .await
        .unwrap()
        .task_handle()
        .unwrap()
        .to_owned();
    assert!(!handle.is_empty());

    // Poll until completed
    let mut completed = false;
    for _ in 0..40 {
        let tasks = sqs
            .list_message_move_tasks()
            .source_arn(&src_arn)
            .send()
            .await
            .unwrap();
        if let Some(t) = tasks.results().first()
            && t.status() == Some("COMPLETED")
        {
            assert_eq!(t.approximate_number_of_messages_moved(), 3);
            completed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(completed, "message move task should reach COMPLETED");

    let recv = sqs
        .receive_message()
        .queue_url(&dst_url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(recv.messages().len(), 3);
}

#[tokio::test]
async fn e2e_752_sqs_add_and_remove_permission_updates_queue_policy() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("perm-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.add_permission()
        .queue_url(&q_url)
        .label("AllowPartner")
        .aws_account_ids("111122223333")
        .actions("SendMessage")
        .actions("ReceiveMessage")
        .send()
        .await
        .unwrap();

    let pol_str = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::Policy)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::Policy]
        .clone();
    let pol: Value = serde_json::from_str(&pol_str).unwrap();
    let stmts = pol["Statement"].as_array().unwrap();
    assert!(stmts.iter().any(|s| s["Sid"] == "AllowPartner"));

    sqs.remove_permission()
        .queue_url(&q_url)
        .label("AllowPartner")
        .send()
        .await
        .unwrap();

    let attrs2 = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::All)
        .send()
        .await
        .unwrap();
    if let Some(p2) = attrs2
        .attributes()
        .unwrap()
        .get(&QueueAttributeName::Policy)
    {
        let parsed: Value = serde_json::from_str(p2).unwrap();
        let stmts2 = parsed["Statement"].as_array().unwrap();
        assert!(!stmts2.iter().any(|s| s["Sid"] == "AllowPartner"));
    }

    assert!(
        sqs.remove_permission()
            .queue_url(&q_url)
            .label("NoSuchLabel")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_753_sqs_tag_queue_overwrite_untag_and_list() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("tag-q"))
        .tags("env", "dev")
        .tags("owner", "alice")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.tag_queue()
        .queue_url(&q_url)
        .tags("env", "prod")
        .tags("tier", "gold")
        .send()
        .await
        .unwrap();

    sqs.untag_queue()
        .queue_url(&q_url)
        .tag_keys("owner")
        .send()
        .await
        .unwrap();

    let tags = sqs
        .list_queue_tags()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap()
        .tags()
        .unwrap()
        .clone();
    assert_eq!(tags.len(), 2);
    assert_eq!(tags.get("env").map(String::as_str), Some("prod"));
    assert_eq!(tags.get("tier").map(String::as_str), Some("gold"));
    assert!(!tags.contains_key("owner"));
}

#[tokio::test]
async fn e2e_754_sqs_purge_queue_wipes_messages_and_rate_limits_second_purge() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("purge-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    for i in 0..4 {
        sqs.send_message()
            .queue_url(&q_url)
            .message_body(format!("p-{i}"))
            .send()
            .await
            .unwrap();
    }
    // Put one in-flight
    let _ = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();

    sqs.purge_queue().queue_url(&q_url).send().await.unwrap();

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap();
    assert!(recv.messages().is_empty());

    // Immediate second purge returns PurgeQueueInProgress
    let err = sqs
        .purge_queue()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap_err();
    let msg = format!("{err:?}");
    assert!(
        msg.contains("PurgeQueueInProgress"),
        "expected PurgeQueueInProgress, got {msg}"
    );
}

#[tokio::test]
async fn e2e_755_sqs_list_queues_prefix_and_pagination() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let prefix = uid("pgq");

    let mut expected = HashSet::new();
    for i in 0..6 {
        let u = sqs
            .create_queue()
            .queue_name(format!("{prefix}-{i}"))
            .send()
            .await
            .unwrap()
            .queue_url()
            .unwrap()
            .to_owned();
        expected.insert(u);
    }
    // Create an unrelated queue outside prefix
    sqs.create_queue()
        .queue_name(uid("other"))
        .send()
        .await
        .unwrap();

    let mut collected = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut req = sqs.list_queues().queue_name_prefix(&prefix).max_results(2);
        if let Some(ref t) = token {
            req = req.next_token(t);
        }
        let page = req.send().await.unwrap();
        assert!(page.queue_urls().len() <= 2);
        collected.extend(page.queue_urls().iter().cloned());
        pages += 1;
        token = page.next_token().map(str::to_owned);
        if token.is_none() {
            break;
        }
    }

    assert!(
        pages >= 3,
        "expected at least 3 pages for 6 items at max_results=2"
    );
    let got: HashSet<String> = collected.into_iter().collect();
    assert_eq!(got, expected);
}

#[tokio::test]
async fn e2e_756_sqs_fifo_dlq_redrive_preserves_group_id() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let dlq_url = sqs
        .create_queue()
        .queue_name(format!("{}.fifo", uid("fdlq")))
        .attributes(QueueAttributeName::FifoQueue, "true")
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

    let src_url = sqs
        .create_queue()
        .queue_name(format!("{}.fifo", uid("fsrc")))
        .attributes(QueueAttributeName::FifoQueue, "true")
        .attributes(QueueAttributeName::ContentBasedDeduplication, "true")
        .attributes(QueueAttributeName::VisibilityTimeout, "2")
        .attributes(
            QueueAttributeName::RedrivePolicy,
            json!({"deadLetterTargetArn": &dlq_arn, "maxReceiveCount": 1}).to_string(),
        )
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&src_url)
        .message_group_id("tenant-7")
        .message_body("fifo-poison")
        .send()
        .await
        .unwrap();

    let r1 = sqs
        .receive_message()
        .queue_url(&src_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages().len(), 1);
    srv.advance_clock(5, false).await;
    let r2 = sqs
        .receive_message()
        .queue_url(&src_url)
        .send()
        .await
        .unwrap();
    assert!(r2.messages().is_empty());

    let dlq_r = sqs
        .receive_message()
        .queue_url(&dlq_url)
        .message_system_attribute_names(MessageSystemAttributeName::All)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    assert_eq!(dlq_r.messages().len(), 1);
    assert_eq!(dlq_r.messages()[0].body(), Some("fifo-poison"));
    assert_eq!(
        dlq_r.messages()[0]
            .attributes()
            .unwrap()
            .get(&MessageSystemAttributeName::MessageGroupId)
            .map(String::as_str),
        Some("tenant-7")
    );
}
