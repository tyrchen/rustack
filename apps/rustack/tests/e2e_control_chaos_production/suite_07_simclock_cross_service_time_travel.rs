//! Suite 07: SimClock cross-service time travel (DDB TTL, S3 Glacier/Lifecycle, SQS, EB, STS,
//! Cognito, Chaos, Physics). Tests e2e_1471 through e2e_1491 (21 orthogonal tests).

use std::time::Duration;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType, TimeToLiveSpecification,
};
use aws_sdk_s3::{
    primitives::ByteStream,
    types::{
        BucketLifecycleConfiguration, ExpirationStatus, LifecycleExpiration, LifecycleRule,
        LifecycleRuleFilter, RestoreRequest, StorageClass,
    },
};
use aws_sdk_sqs::types::QueueAttributeName;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

async fn create_table(ddb: &aws_sdk_dynamodb::Client, name: &str) {
    ddb.create_table()
        .table_name(name)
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
        .send()
        .await
        .unwrap();
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_owned())
}

#[tokio::test]
async fn e2e_1471_simclock_initial_state_running_and_monotonic_epoch() {
    let srv = TestServer::spawn().await;
    let (st1, c1) = srv.control_json(Method::GET, "/_rustack/clock", None).await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(c1["frozen"], Value::Bool(false));
    assert_eq!(c1["offsetMs"], Value::from(0));
    let t1 = c1["nowMs"].as_i64().unwrap();

    tokio::time::sleep(Duration::from_millis(60)).await;
    let (_, c2) = srv.control_json(Method::GET, "/_rustack/clock", None).await;
    let t2 = c2["nowMs"].as_i64().unwrap();
    assert!(
        t2 > t1,
        "running clock must advance monotonically: {t1} -> {t2}"
    );
}

#[tokio::test]
async fn e2e_1472_simclock_freeze_explicit_epoch_and_advance_millis() {
    let srv = TestServer::spawn().await;
    let fixed = 1_800_000_000_000i64;
    let (st, f) = srv
        .control_json(
            Method::POST,
            "/_rustack/clock/freeze",
            Some(&json!({ "epochMs": fixed })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(f["frozen"], Value::Bool(true));
    assert_eq!(f["nowMs"], Value::from(fixed));

    tokio::time::sleep(Duration::from_millis(60)).await;
    let (_, f2) = srv.control_json(Method::GET, "/_rustack/clock", None).await;
    assert_eq!(f2["nowMs"], Value::from(fixed));

    let (_, adv) = srv
        .control_json(
            Method::POST,
            "/_rustack/clock/advance",
            Some(&json!({ "millis": 500 })),
        )
        .await;
    assert_eq!(adv["clock"]["nowMs"], Value::from(fixed + 500));

    let (_, res) = srv
        .control_json(Method::POST, "/_rustack/clock/resume", None)
        .await;
    assert_eq!(res["frozen"], Value::Bool(false));
}

#[tokio::test]
async fn e2e_1473_simclock_rewind_negative_seconds_and_reset_to_zero() {
    let srv = TestServer::spawn().await;
    srv.advance_clock(3600, false).await;
    let rew = srv.advance_clock(-1800, false).await;
    assert_eq!(rew["clock"]["offsetMs"], Value::from(1_800_000));

    let (st, rst) = srv
        .control_json(Method::POST, "/_rustack/clock/reset", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rst["offsetMs"], Value::from(0));
    assert_eq!(rst["frozen"], Value::Bool(false));
}

#[tokio::test]
async fn e2e_1474_simclock_ddb_ttl_exact_t_minus_1_survives_t_plus_1_reaped() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("ttl-exact");
    create_table(&ddb, &tbl).await;
    ddb.update_time_to_live()
        .table_name(&tbl)
        .time_to_live_specification(
            TimeToLiveSpecification::builder()
                .attribute_name("ttl")
                .enabled(true)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let (_, clk) = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let now_sec = clk["nowMs"].as_i64().unwrap() / 1000;
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("edge".into()))
        .item("ttl", AttributeValue::N((now_sec + 100).to_string()))
        .send()
        .await
        .unwrap();

    // T + 99s: item must survive.
    srv.advance_clock(99, true).await;
    assert!(
        ddb.get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S("edge".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );

    // T + 101s: item must be reaped.
    let adv = srv.advance_clock(2, true).await;
    assert!(adv["reapedTtlItems"].as_u64().unwrap() >= 1);
    assert!(
        ddb.get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S("edge".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
}

#[tokio::test]
async fn e2e_1475_simclock_ddb_ttl_mixed_batch_reaps_only_expired_items() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("ttl-mix");
    create_table(&ddb, &tbl).await;
    ddb.update_time_to_live()
        .table_name(&tbl)
        .time_to_live_specification(
            TimeToLiveSpecification::builder()
                .attribute_name("exp")
                .enabled(true)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let (_, clk) = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let now_s = clk["nowMs"].as_i64().unwrap() / 1000;

    for (pk, exp) in [
        ("exp1", Some(AttributeValue::N((now_s + 10).to_string()))),
        ("exp2", Some(AttributeValue::N((now_s + 20).to_string()))),
        (
            "future",
            Some(AttributeValue::N((now_s + 5000).to_string())),
        ),
        ("non-num", Some(AttributeValue::S("not-a-timestamp".into()))),
        ("no-ttl", None),
    ] {
        let mut req = ddb
            .put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S(pk.into()));
        if let Some(v) = exp {
            req = req.item("exp", v);
        }
        req.send().await.unwrap();
    }

    let adv = srv.advance_clock(60, true).await;
    assert_eq!(adv["reapedTtlItems"], Value::from(2));
    let scan = ddb.scan().table_name(&tbl).send().await.unwrap();
    assert_eq!(scan.count(), 3);
}

#[tokio::test]
async fn e2e_1476_simclock_ddb_ttl_disabled_table_never_reaps_items() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("ttl-off");
    create_table(&ddb, &tbl).await;

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("stay".into()))
        .item("ttl", AttributeValue::N("1000".into()))
        .send()
        .await
        .unwrap();

    let adv = srv.advance_clock(86_400, true).await;
    assert_eq!(adv["reapedTtlItems"], Value::from(0));
    assert!(
        ddb.get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S("stay".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
}

#[tokio::test]
async fn e2e_1477_simclock_s3_glacier_restore_window_availability_and_expiry() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("glac-win");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("cold.tar")
        .storage_class(StorageClass::Glacier)
        .body(ByteStream::from_static(b"ice-data"))
        .send()
        .await
        .unwrap();

    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("cold.tar")
            .send()
            .await
            .is_err()
    );

    s3.restore_object()
        .bucket(&bkt)
        .key("cold.tar")
        .restore_request(RestoreRequest::builder().days(3).build())
        .send()
        .await
        .unwrap();

    srv.advance_clock(2 * 86_400, false).await;
    let got = s3
        .get_object()
        .bucket(&bkt)
        .key("cold.tar")
        .send()
        .await
        .unwrap();
    assert_eq!(
        got.body.collect().await.unwrap().into_bytes().as_ref(),
        b"ice-data"
    );

    srv.advance_clock(2 * 86_400, false).await;
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("cold.tar")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_1478_simclock_s3_lifecycle_prefix_expiration_selective_by_days() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("lc-sel");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_bucket_lifecycle_configuration()
        .bucket(&bkt)
        .lifecycle_configuration(
            BucketLifecycleConfiguration::builder()
                .rules(
                    LifecycleRule::builder()
                        .id("expire-tmp-3d")
                        .status(ExpirationStatus::Enabled)
                        .filter(LifecycleRuleFilter::builder().prefix("tmp/").build())
                        .expiration(LifecycleExpiration::builder().days(3).build())
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    s3.put_object()
        .bucket(&bkt)
        .key("tmp/a.log")
        .body(ByteStream::from_static(b"ephemeral"))
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("keep/b.log")
        .body(ByteStream::from_static(b"permanent"))
        .send()
        .await
        .unwrap();

    srv.advance_clock(2 * 86_400, false).await;
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("tmp/a.log")
            .send()
            .await
            .is_ok()
    );

    srv.advance_clock(2 * 86_400, false).await;
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("tmp/a.log")
            .send()
            .await
            .is_err()
    );
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("keep/b.log")
            .send()
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn e2e_1479_simclock_sqs_queue_delay_and_per_message_delay_override() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let url = sqs
        .create_queue()
        .queue_name(uid("delay-ov"))
        .attributes(QueueAttributeName::DelaySeconds, "60")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&url)
        .message_body("queue-default-60s")
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&url)
        .delay_seconds(10)
        .message_body("override-10s")
        .send()
        .await
        .unwrap();

    // At +15s: only override-10s is unlocked.
    srv.advance_clock(15, false).await;
    let rx1 = sqs
        .receive_message()
        .queue_url(&url)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(rx1.messages().len(), 1);
    assert_eq!(rx1.messages()[0].body(), Some("override-10s"));
    sqs.delete_message()
        .queue_url(&url)
        .receipt_handle(rx1.messages()[0].receipt_handle().unwrap())
        .send()
        .await
        .unwrap();

    // At +65s: queue-default-60s is unlocked.
    srv.advance_clock(50, false).await;
    let rx2 = sqs.receive_message().queue_url(&url).send().await.unwrap();
    assert_eq!(rx2.messages().len(), 1);
    assert_eq!(rx2.messages()[0].body(), Some("queue-default-60s"));
}

#[tokio::test]
async fn e2e_1480_simclock_sqs_visibility_timeout_dlq_redrive_via_clock_jumps() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let dlq_name = uid("dlq-clk");
    let dlq_url = sqs
        .create_queue()
        .queue_name(&dlq_name)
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
        .unwrap()
        .get(&QueueAttributeName::QueueArn)
        .unwrap()
        .clone();

    let redrive = json!({ "deadLetterTargetArn": dlq_arn, "maxReceiveCount": 2 }).to_string();
    let main_url = sqs
        .create_queue()
        .queue_name(uid("main-clk"))
        .attributes(QueueAttributeName::VisibilityTimeout, "20")
        .attributes(QueueAttributeName::RedrivePolicy, redrive)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&main_url)
        .message_body("poison")
        .send()
        .await
        .unwrap();

    // Receive 1 & 2 without deleting, advancing past visibility timeout each time.
    assert_eq!(
        sqs.receive_message()
            .queue_url(&main_url)
            .send()
            .await
            .unwrap()
            .messages()
            .len(),
        1
    );
    srv.advance_clock(25, false).await;
    assert_eq!(
        sqs.receive_message()
            .queue_url(&main_url)
            .send()
            .await
            .unwrap()
            .messages()
            .len(),
        1
    );
    srv.advance_clock(25, false).await;

    // 3rd poll triggers redrive to DLQ.
    let _ = sqs
        .receive_message()
        .queue_url(&main_url)
        .send()
        .await
        .unwrap();
    let dlq_rx = sqs
        .receive_message()
        .queue_url(&dlq_url)
        .send()
        .await
        .unwrap();
    assert_eq!(dlq_rx.messages().len(), 1);
    assert_eq!(dlq_rx.messages()[0].body(), Some("poison"));
}

#[tokio::test]
async fn e2e_1481_simclock_sqs_change_visibility_zero_nack_vs_extend_120s() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let url = sqs
        .create_queue()
        .queue_name(uid("vis-cmp"))
        .attributes(QueueAttributeName::VisibilityTimeout, "30")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&url)
        .message_body("nack")
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&url)
        .message_body("extend")
        .send()
        .await
        .unwrap();

    let rx = sqs
        .receive_message()
        .queue_url(&url)
        .max_number_of_messages(2)
        .send()
        .await
        .unwrap();
    assert_eq!(rx.messages().len(), 2);

    for m in rx.messages() {
        let rh = m.receipt_handle().unwrap();
        let timeout = if m.body() == Some("nack") { 0 } else { 120 };
        sqs.change_message_visibility()
            .queue_url(&url)
            .receipt_handle(rh)
            .visibility_timeout(timeout)
            .send()
            .await
            .unwrap();
    }

    // Immediately: only "nack" is redelivered.
    let rx_now = sqs.receive_message().queue_url(&url).send().await.unwrap();
    assert_eq!(rx_now.messages().len(), 1);
    assert_eq!(rx_now.messages()[0].body(), Some("nack"));
    sqs.delete_message()
        .queue_url(&url)
        .receipt_handle(rx_now.messages()[0].receipt_handle().unwrap())
        .send()
        .await
        .unwrap();

    // At +40s: "extend" is still invisible.
    srv.advance_clock(40, false).await;
    assert!(
        sqs.receive_message()
            .queue_url(&url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
    );

    // At +130s: "extend" reappears.
    srv.advance_clock(90, false).await;
    let rx_late = sqs.receive_message().queue_url(&url).send().await.unwrap();
    assert_eq!(rx_late.messages().len(), 1);
    assert_eq!(rx_late.messages()[0].body(), Some("extend"));
}

#[tokio::test]
async fn e2e_1482_simclock_sqs_fifo_dedup_window_exact_295s_vs_305s() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let qname = format!("{}.fifo", uid("fifo-dedup"));
    let url = sqs
        .create_queue()
        .queue_name(&qname)
        .attributes(QueueAttributeName::FifoQueue, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let _ = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    sqs.send_message()
        .queue_url(&url)
        .message_group_id("g1")
        .message_deduplication_id("dup-1")
        .message_body("first")
        .send()
        .await
        .unwrap();

    srv.advance_clock(295, false).await;
    sqs.send_message()
        .queue_url(&url)
        .message_group_id("g1")
        .message_deduplication_id("dup-1")
        .message_body("suppressed")
        .send()
        .await
        .unwrap();

    srv.advance_clock(10, false).await; // total 305s > 300s
    sqs.send_message()
        .queue_url(&url)
        .message_group_id("g1")
        .message_deduplication_id("dup-1")
        .message_body("accepted")
        .send()
        .await
        .unwrap();

    let mut bodies = Vec::new();
    for _ in 0..5 {
        let rx = sqs.receive_message().queue_url(&url).send().await.unwrap();
        if rx.messages().is_empty() {
            break;
        }
        for m in rx.messages() {
            bodies.push(m.body().unwrap().to_owned());
            sqs.delete_message()
                .queue_url(&url)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await
                .unwrap();
        }
    }
    assert_eq!(bodies, vec!["first".to_owned(), "accepted".to_owned()]);
}

#[tokio::test]
async fn e2e_1483_simclock_eventbridge_rate_1min_multi_tick_delivery() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let qname = uid("eb-1m");
    let qurl = sqs
        .create_queue()
        .queue_name(&qname)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let qarn = format!("arn:aws:sqs:us-east-1:000000000000:{qname}");
    let rule = uid("r-1m");

    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": rule, "ScheduleExpression": "rate(1 minute)", "State": "ENABLED" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{ "Id": "t1", "Arn": qarn }] }),
        )
        .await;

    let mut total_fired = 0u64;
    for _ in 0..3 {
        let adv = srv.advance_clock(65, false).await;
        total_fired += adv["scheduledRulesFired"].as_u64().unwrap_or(0);
    }
    assert!(
        total_fired >= 3,
        "expected >=3 scheduled fires, got {total_fired}"
    );

    let mut received = 0usize;
    for _ in 0..20 {
        let rx = sqs
            .receive_message()
            .queue_url(&qurl)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        for m in rx.messages() {
            received += 1;
            let _ = sqs
                .delete_message()
                .queue_url(&qurl)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await;
        }
        if received >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(received >= 3, "expected >=3 SQS deliveries, got {received}");
}

#[tokio::test]
async fn e2e_1484_simclock_eventbridge_disabled_schedule_does_not_fire() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let qname = uid("eb-dis");
    let qurl = sqs
        .create_queue()
        .queue_name(&qname)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let qarn = format!("arn:aws:sqs:us-east-1:000000000000:{qname}");
    let rule = uid("r-dis");

    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": rule, "ScheduleExpression": "rate(1 minute)", "State": "DISABLED" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{ "Id": "t1", "Arn": qarn }] }),
        )
        .await;

    let adv = srv.advance_clock(300, false).await;
    assert_eq!(adv["scheduledRulesFired"], Value::from(0));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        sqs.receive_message()
            .queue_url(&qurl)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
    );
}

#[tokio::test]
async fn e2e_1485_simclock_eventbridge_cron_hourly_trigger() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let qname = uid("eb-cron");
    let qurl = sqs
        .create_queue()
        .queue_name(&qname)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let qarn = format!("arn:aws:sqs:us-east-1:000000000000:{qname}");
    let rule = uid("r-cron");

    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({
                "Name": rule,
                "ScheduleExpression": "cron(0 * * * ? *)",
                "State": "ENABLED"
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{ "Id": "t1", "Arn": qarn }] }),
        )
        .await;

    let adv = srv.advance_clock(3700, false).await;
    assert!(adv["scheduledRulesFired"].as_u64().unwrap() >= 1);
    let mut got = false;
    for _ in 0..20 {
        if !sqs
            .receive_message()
            .queue_url(&qurl)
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
    assert!(got, "hourly cron rule must deliver to SQS");
}

#[tokio::test]
async fn e2e_1486_simclock_sts_assume_role_custom_900s_expiry_boundary() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/iam/policies",
            Some(&json!({
                "name": "allow-sts-ddb",
                "document": {
                    "Version": "2012-10-17",
                    "Statement": [{ "Effect": "Allow", "Action": ["sts:*", "dynamodb:ListTables"], "Resource": "*" }]
                }
            })),
        )
        .await;

    let (st, xml) = srv
        .form_rpc(
            "sts",
            "Action=AssumeRole&RoleArn=arn:aws:iam::000000000000:role/r&RoleSessionName=s900&\
             DurationSeconds=900",
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let ak = extract_xml_tag(&xml, "AccessKeyId").unwrap();
    let tok = extract_xml_tag(&xml, "SessionToken").unwrap();
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={ak}/20260101/us-east-1/dynamodb/aws4_request, \
         SignedHeaders=host, Signature=00"
    );

    srv.advance_clock(890, false).await;
    let (st_ok, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", &auth),
                ("x-amz-security-token", &tok),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);

    srv.advance_clock(20, false).await;
    let (st_exp, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", &auth),
                ("x-amz-security-token", &tok),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st_exp, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1487_simclock_cognito_access_token_expiry_and_refresh_flow() {
    let srv = TestServer::spawn().await;
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("cog-tok") }),
        )
        .await;
    let pid = pool["UserPool"]["Id"].as_str().unwrap();
    let (_, cl) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pid, "ClientName": "app" }),
        )
        .await;
    let cid = cl["UserPoolClient"]["ClientId"].as_str().unwrap();
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({ "ClientId": cid, "Username": "bob", "Password": "Password1!" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminConfirmSignUp",
            &json!({ "UserPoolId": pid, "Username": "bob" }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": cid,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "bob", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let access = auth["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap();
    let refresh = auth["AuthenticationResult"]["RefreshToken"]
        .as_str()
        .unwrap();

    srv.advance_clock(3700, false).await;
    let (st_exp, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": access }),
        )
        .await;
    assert_eq!(st_exp, StatusCode::BAD_REQUEST);

    let (st_ref, renewed) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": cid,
                "AuthFlow": "REFRESH_TOKEN_AUTH",
                "AuthParameters": { "REFRESH_TOKEN": refresh }
            }),
        )
        .await;
    assert_eq!(st_ref, StatusCode::OK);
    let new_tok = renewed["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap();
    let (st_ok, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": new_tok }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1488_simclock_chaos_rule_delayed_start_and_expiry_window() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "startAfterMs": 10000,
                "durationMs": 20000,
                "action": { "type": "error", "code": "SlowDown", "statusCode": 503 }
            })),
        )
        .await;

    assert!(srv.s3().list_buckets().send().await.is_ok());
    srv.advance_clock(15, false).await;
    assert!(srv.s3().list_buckets().send().await.is_err());
    srv.advance_clock(20, false).await;
    assert!(srv.s3().list_buckets().send().await.is_ok());
}

#[tokio::test]
async fn e2e_1489_simclock_physics_bucket_refill_driven_strictly_by_virtual_clock() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("clk-phys");
    create_table(&ddb, &tbl).await;

    let _ = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let _ = srv
        .control_json(
            Method::PUT,
            "/_rustack/physics",
            Some(&json!({
                "profile": "aws_stressed",
                "ddbPartitionWcuPerSec": 1.0,
                "ddbPartitionRcuPerSec": 10.0,
                "ddbBurstSeconds": 1.0,
                "ddbEventualConsistencyMs": 0,
                "s3PrefixWritePerSec": 0.0,
                "s3PrefixReadPerSec": 0.0,
                "ddbBaseLatencyUs": 0,
                "ddbJitterUs": 0,
                "s3BaseLatencyUs": 0,
                "s3JitterUs": 0
            })),
        )
        .await;

    // Consume the single token.
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("p".into()))
        .send()
        .await
        .unwrap();

    // Sleep wall-clock 150ms while SimClock is frozen -> MUST STILL THROTTLE!
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        ddb.put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S("p".into()))
            .send()
            .await
            .is_err()
    );

    // Advance SimClock +2s -> refills immediately.
    srv.advance_clock(2, false).await;
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("p".into()))
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn e2e_1490_simclock_single_jump_triggers_ddb_ttl_sqs_delay_eb_rate_and_chaos_simultaneously()
{
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let sqs = srv.sqs();

    let (_, clk) = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let now_s = clk["nowMs"].as_i64().unwrap() / 1000;

    // 1. DDB TTL item expiring in 60s
    let tbl = uid("multi-ttl");
    create_table(&ddb, &tbl).await;
    ddb.update_time_to_live()
        .table_name(&tbl)
        .time_to_live_specification(
            TimeToLiveSpecification::builder()
                .attribute_name("ttl")
                .enabled(true)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("bye".into()))
        .item("ttl", AttributeValue::N((now_s + 60).to_string()))
        .send()
        .await
        .unwrap();

    // 2. SQS delayed message unlocking at 120s
    let dq = sqs
        .create_queue()
        .queue_name(uid("multi-dq"))
        .attributes(QueueAttributeName::DelaySeconds, "120")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    sqs.send_message()
        .queue_url(&dq)
        .message_body("delayed-ok")
        .send()
        .await
        .unwrap();

    // 3. EventBridge rate(5 minutes) rule
    let eb_q = uid("multi-ebq");
    let eb_qurl = sqs
        .create_queue()
        .queue_name(&eb_q)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let rule = uid("multi-ebr");
    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": rule, "ScheduleExpression": "rate(5 minutes)", "State": "ENABLED" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({
                "Rule": rule,
                "Targets": [{ "Id": "t1", "Arn": format!("arn:aws:sqs:us-east-1:000000000000:{eb_q}") }]
            }),
        )
        .await;

    // 4. Chaos rule expiring after 60s
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "durationMs": 60000,
                "action": { "type": "error", "code": "SlowDown", "statusCode": 503 }
            })),
        )
        .await;
    assert!(srv.s3().list_buckets().send().await.is_err());

    // Single 3600s jump triggers all 4 simultaneously!
    let adv = srv.advance_clock(3600, true).await;
    assert!(adv["reapedTtlItems"].as_u64().unwrap() >= 1);
    assert!(adv["scheduledRulesFired"].as_u64().unwrap() >= 1);
    assert!(
        ddb.get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S("bye".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
    assert_eq!(
        sqs.receive_message()
            .queue_url(&dq)
            .send()
            .await
            .unwrap()
            .messages()
            .len(),
        1
    );
    assert!(srv.s3().list_buckets().send().await.is_ok());

    let mut eb_delivered = false;
    for _ in 0..20 {
        if !sqs
            .receive_message()
            .queue_url(&eb_qurl)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
        {
            eb_delivered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(eb_delivered);
}

#[tokio::test]
async fn e2e_1491_simclock_hot_snapshot_restores_pre_expiry_state_across_clock_reset() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("snap-ttl");
    create_table(&ddb, &tbl).await;
    ddb.update_time_to_live()
        .table_name(&tbl)
        .time_to_live_specification(
            TimeToLiveSpecification::builder()
                .attribute_name("ttl")
                .enabled(true)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    let (_, clk) = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let now_s = clk["nowMs"].as_i64().unwrap() / 1000;
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("revive".into()))
        .item("ttl", AttributeValue::N((now_s + 300).to_string()))
        .send()
        .await
        .unwrap();

    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/pre-exp/take", None)
        .await;

    srv.advance_clock(7200, true).await;
    assert!(
        ddb.get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S("revive".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );

    let _ = srv
        .control_json(Method::POST, "/_rustack/clock/reset", None)
        .await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/snapshots/hot/pre-exp/restore",
            None,
        )
        .await;
    assert!(
        ddb.get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S("revive".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
}
