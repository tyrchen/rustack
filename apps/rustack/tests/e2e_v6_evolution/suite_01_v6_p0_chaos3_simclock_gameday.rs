use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn v6_001_chaos3_waveform_ramp_up_scales_deterministically_over_simclock() {
    let srv = TestServer::spawn_with(&["--enable-faults"], &[]).await;
    let ddb = srv.ddb();
    let table = uid("wf-ramp-tbl");

    ddb.create_table()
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
        .send()
        .await
        .unwrap();

    // Freeze clock before installing RampUp waveform (0.0 -> 1.0 over 10_000ms).
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/freeze",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "epochMs": 1_800_000_000_000_i64 }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "dynamodb",
                    "operation": "GetItem",
                    "waveform": {
                        "type": "rampUp",
                        "startProbability": 0.0,
                        "endProbability": 1.0,
                        "durationMs": 10000
                    },
                    "action": {
                        "type": "error",
                        "code": "ThrottlingException",
                        "statusCode": 400
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // At t = 0ms -> probability = 0.0 => GetItem MUST succeed 5/5 times!
    for _ in 0..5 {
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("k1".to_owned()))
            .send()
            .await
            .expect("at t=0 rampUp startProbability=0.0 must never fail");
    }

    // Advance SimClock by 12s -> probability = 1.0 => GetItem MUST fail deterministically!
    srv.advance_clock(12, false).await;
    let err = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".to_owned()))
        .send()
        .await
        .expect_err("at t=12s rampUp endProbability=1.0 must fail");
    assert!(format!("{err:?}").contains("ThrottlingException"));
}

#[tokio::test]
async fn v6_002_chaos3_cascading_kms_dependency_outage_breaks_ssm_and_secrets_manager() {
    let srv = TestServer::spawn_with(&["--enable-faults"], &[]).await;

    // Seed an SSM SecureString & Secrets Manager secret while KMS is healthy.
    let param_name = format!("/v6/{}", uid("sec"));
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": param_name,
                "Value": "top-secret-ssm",
                "Type": "SecureString"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let secret_name = uid("v6-secret");
    let (st, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": secret_name,
                "SecretString": "top-secret-sm"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Inject ONE cascading KMS DependencyOutage rule!
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "*",
                    "action": {
                        "type": "dependencyOutage",
                        "dependency": "kms",
                        "code": "KMSThrottlingException",
                        "message": "Simulated regional KMS outage"
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // Both SSM GetParameter(WithDecryption=true) AND SecretsManager GetSecretValue fail!
    let (st_ssm, body_ssm) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": param_name, "WithDecryption": true }),
        )
        .await;
    assert!(
        !st_ssm.is_success(),
        "SSM SecureString decryption must fail during cascading KMS outage: {st_ssm} {body_ssm}"
    );
    assert!(body_ssm.to_string().contains("KMSThrottlingException"));

    let (st_sm, body_sm) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": secret_name }),
        )
        .await;
    assert!(
        !st_sm.is_success(),
        "SecretsManager decryption must fail during cascading KMS outage: {st_sm} {body_sm}"
    );
    assert!(body_sm.to_string().contains("KMSThrottlingException"));

    // Clear faults -> both immediately recover!
    let (st, _) = srv
        .raw_http(Method::DELETE, "/_rustack/faults", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st_ok, body_ok) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": param_name, "WithDecryption": true }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(body_ok["Parameter"]["Value"], "top-secret-ssm");
}

#[tokio::test]
async fn v6_003_chaos3_sqs_poison_pill_and_lease_expiry_race() {
    let srv = TestServer::spawn_with(&["--enable-faults"], &[]).await;
    let sqs = srv.sqs();
    let q_name = uid("chaos3-q");
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // 1. PoisonPill corrupts message payload on ReceiveMessage.
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "sqs",
                    "resource": q_name,
                    "count": 1,
                    "action": {
                        "type": "poisonPill",
                        "corruptBody": "{\"brokenJson\":"
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    sqs.send_message()
        .queue_url(&q_url)
        .message_body(r#"{"orderId":"123"}"#)
        .send()
        .await
        .unwrap();

    let recv1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    let msg1 = &recv1.messages()[0];
    assert_eq!(msg1.body().unwrap(), "{\"brokenJson\":");
    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(msg1.receipt_handle().unwrap())
        .send()
        .await
        .unwrap();

    // 2. SqsLeaseExpiryRace forces immediate re-visibility so consumer #2 receives same message!
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "sqs",
                    "resource": q_name,
                    "count": 1,
                    "action": { "type": "sqsLeaseExpiryRace" }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("idempotent-work-item")
        .send()
        .await
        .unwrap();

    let c1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .visibility_timeout(60)
        .send()
        .await
        .unwrap();
    assert_eq!(c1.messages().len(), 1);

    // Without waiting 60s, second consumer immediately receives the same in-flight item!
    let c2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(c2.messages().len(), 1);
    assert_eq!(c2.messages()[0].body().unwrap(), "idempotent-work-item");
}

#[tokio::test]
async fn v6_004_simclock_expires_kms_pending_deletion_and_sns_fifo_dedup_window() {
    let srv = TestServer::spawn().await;

    // 1. KMS ScheduleKeyDeletion (7 days) expires deterministically when SimClock advances 8 days!
    let (st, key_resp) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    assert_eq!(st, StatusCode::OK);
    let key_id = key_resp["KeyMetadata"]["KeyId"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, _) = srv
        .json_rpc(
            "TrentService.ScheduleKeyDeletion",
            &json!({ "KeyId": key_id, "PendingWindowInDays": 7 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Before 7 days elapse, DescribeKey still reports PendingDeletion.
    let (st, desc) = srv
        .json_rpc("TrentService.DescribeKey", &json!({ "KeyId": key_id }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(desc["KeyMetadata"]["KeyState"], "PendingDeletion");

    // Advance SimClock by 8 days (691,200 seconds) -> key is permanently gone!
    srv.advance_clock(8 * 86_400, false).await;
    let (st_gone, body_gone) = srv
        .json_rpc("TrentService.DescribeKey", &json!({ "KeyId": key_id }))
        .await;
    assert_eq!(st_gone, StatusCode::NOT_FOUND);
    assert!(body_gone.to_string().contains("NotFoundException"));

    // 2. SNS FIFO 5-minute deduplication window expires deterministically over SimClock!
    let topic_name = format!("{}.fifo", uid("sim-sns"));
    let (st, topic_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Name={topic_name}&Attributes.entry.1.key=FifoTopic&Attributes.\
                 entry.1.value=true"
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

    let sqs = srv.sqs();
    let q_name = format!("{}.fifo", uid("sim-sub"));
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .attributes(aws_sdk_sqs::types::QueueAttributeName::FifoQueue, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = format!("arn:aws:sqs:us-east-1:000000000000:{q_name}");
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=Subscribe&TopicArn={topic_arn}&Protocol=sqs&Endpoint={q_arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let pub_form = format!(
        "Action=Publish&TopicArn={topic_arn}&Message=hello-fifo&MessageGroupId=g1&\
         MessageDeduplicationId=dedup-1"
    );
    let (st1, _) = srv.form_rpc("sns", &pub_form).await;
    let (st2, _) = srv.form_rpc("sns", &pub_form).await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(st2, StatusCode::OK);

    // Within 5 minutes, duplicate publish is dropped -> only 1 message delivered.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages().len(), 1);
    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(r1.messages()[0].receipt_handle().unwrap())
        .send()
        .await
        .unwrap();

    // Advance SimClock 310s (> 5 min dedup window) -> same dedup ID delivers again!
    srv.advance_clock(310, false).await;
    let (st3, _) = srv.form_rpc("sns", &pub_form).await;
    assert_eq!(st3, StatusCode::OK);
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 1);
}

#[tokio::test]
async fn v6_005_rustack_gameday_cli_runs_preset_and_evaluates_scorecard_assertions() {
    let srv = TestServer::spawn_with(&["--enable-faults"], &[]).await;
    let bin = env!("CARGO_BIN_EXE_rustack");
    let junit_path = std::env::temp_dir().join(format!("{}.xml", uid("gameday")));

    let out = Command::new(bin)
        .args([
            "gameday",
            "run",
            "--preset",
            "kms-blast-radius",
            "--endpoint",
            &srv.endpoint,
            "--junit",
            junit_path.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();

    assert!(
        out.status.success(),
        "gameday run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["passed"], Value::Bool(true));
    assert_eq!(summary["scenario"], "preset:kms-blast-radius");
    let xml = tokio::fs::read_to_string(&junit_path).await.unwrap();
    assert!(xml.contains("testsuite"));
    let _ = tokio::fs::remove_file(&junit_path).await;
}
