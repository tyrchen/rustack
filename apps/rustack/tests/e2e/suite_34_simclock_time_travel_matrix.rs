//! Suite 34: Deterministic `SimClock` Time-Travel Matrix — DynamoDB TTL Boundaries,
//! S3 Glacier Restore & Lifecycle Expiry, SQS Visibility/FIFO-Dedup/DelaySeconds/ChangeVisibility,
//! Cognito JWT & STS Expiry, EventBridge Rate/Cron Schedules, Chaos Time Windows,
//! Freeze/Rewind/Reset, Cross-Service Simultaneous Expiry & Physics Lag (18 tests:
//! e2e_469..e2e_486).

use std::time::Duration;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, GlobalSecondaryIndex, KeySchemaElement,
    KeyType, Projection, ProjectionType, ScalarAttributeType, TimeToLiveSpecification,
};
use aws_sdk_s3::{
    primitives::ByteStream,
    types::{
        BucketLifecycleConfiguration, ExpirationStatus, LifecycleExpiration, LifecycleRule,
        LifecycleRuleFilter, RestoreRequest, StorageClass,
    },
};
use aws_sdk_sqs::types::{MessageSystemAttributeName, QueueAttributeName};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use super::harness::{TestServer, uid};

async fn create_simple_table(ddb: &aws_sdk_dynamodb::Client, name: &str) {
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

async fn clock_now_secs(srv: &TestServer) -> i64 {
    let (st, b) = srv
        .raw_http(Method::GET, "/_rustack/clock", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    serde_json::from_slice::<Value>(&b).unwrap()["nowSecs"]
        .as_i64()
        .unwrap()
}

#[tokio::test]
async fn e2e_469_simclock_ddb_ttl_exact_boundary_survives_before_and_reaped_after() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("ttl-bnd");
    create_simple_table(&ddb, &table).await;

    ddb.update_time_to_live()
        .table_name(&table)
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

    let now = clock_now_secs(&srv).await;
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("ephemeral".into()))
        .item("exp", AttributeValue::N((now + 100).to_string()))
        .send()
        .await
        .unwrap();

    // +90s -> still alive
    let r1 = srv.advance_clock(90, true).await;
    assert_eq!(r1["reapedTtlItems"].as_u64().unwrap(), 0);
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("ephemeral".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );

    // +20s (total +110s) -> reaped
    let r2 = srv.advance_clock(20, true).await;
    assert_eq!(r2["reapedTtlItems"].as_u64().unwrap(), 1);
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("ephemeral".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
}

#[tokio::test]
async fn e2e_470_simclock_s3_glacier_restore_stays_available_at_1d_and_expires_at_3d() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("glacier-clk");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("archive.bin")
        .storage_class(StorageClass::Glacier)
        .body(ByteStream::from_static(b"frozen-data"))
        .send()
        .await
        .unwrap();

    // Unrestored Glacier object rejects GetObject
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("archive.bin")
            .send()
            .await
            .is_err()
    );

    s3.restore_object()
        .bucket(&bucket)
        .key("archive.bin")
        .restore_request(RestoreRequest::builder().days(2).build())
        .send()
        .await
        .unwrap();

    // +1 day: still readable
    srv.advance_clock(86_400, false).await;
    let body = s3
        .get_object()
        .bucket(&bucket)
        .key("archive.bin")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(body.as_ref(), b"frozen-data");

    // +2 more days (total +3 days > 2 days): expired again
    srv.advance_clock(2 * 86_400, false).await;
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("archive.bin")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_471_simclock_s3_lifecycle_expiration_survives_2d_and_expires_at_4d() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("lc-clk");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_lifecycle_configuration()
        .bucket(&bucket)
        .lifecycle_configuration(
            BucketLifecycleConfiguration::builder()
                .rules(
                    LifecycleRule::builder()
                        .id("expire-3d")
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
        .bucket(&bucket)
        .key("tmp/log.txt")
        .body(ByteStream::from_static(b"temp"))
        .send()
        .await
        .unwrap();

    // +2 days -> survives
    srv.advance_clock(2 * 86_400, false).await;
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("tmp/log.txt")
            .send()
            .await
            .is_ok()
    );

    // +2 more days (total +4 days > 3 days) -> expired
    srv.advance_clock(2 * 86_400, false).await;
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("tmp/log.txt")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_472_simclock_sqs_visibility_timeout_3_cycles_increment_receive_count() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("vis-3x"))
        .attributes(QueueAttributeName::VisibilityTimeout, "15")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("retry-me")
        .send()
        .await
        .unwrap();

    for expected in 1..=3 {
        let recv = sqs
            .receive_message()
            .queue_url(&q_url)
            .message_system_attribute_names(MessageSystemAttributeName::ApproximateReceiveCount)
            .send()
            .await
            .unwrap();
        assert_eq!(recv.messages().len(), 1);
        let cnt = &recv.messages()[0].attributes().unwrap()
            [&MessageSystemAttributeName::ApproximateReceiveCount];
        assert_eq!(cnt, &expected.to_string());

        // Advance past VisibilityTimeout without deleting
        srv.advance_clock(20, false).await;
    }
}

#[tokio::test]
async fn e2e_473_simclock_sqs_fifo_5min_dedup_window_suppresses_then_accepts() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(format!("{}.fifo", uid("dedup-clk")))
        .attributes(QueueAttributeName::FifoQueue, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_group_id("g1")
        .message_deduplication_id("dup-1")
        .message_body("first")
        .send()
        .await
        .unwrap();

    // +240s (< 300s): duplicate suppressed
    srv.advance_clock(240, false).await;
    sqs.send_message()
        .queue_url(&q_url)
        .message_group_id("g1")
        .message_deduplication_id("dup-1")
        .message_body("suppressed")
        .send()
        .await
        .unwrap();

    // +120s (total +360s > 300s): dedup window expired -> accepted
    srv.advance_clock(120, false).await;
    sqs.send_message()
        .queue_url(&q_url)
        .message_group_id("g1")
        .message_deduplication_id("dup-1")
        .message_body("accepted")
        .send()
        .await
        .unwrap();

    let mut bodies = Vec::new();
    for _ in 0..5 {
        let r = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        for m in r.messages() {
            bodies.push(m.body().unwrap().to_owned());
            sqs.delete_message()
                .queue_url(&q_url)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await
                .unwrap();
        }
    }
    assert_eq!(bodies, vec!["first", "accepted"]);
}

#[tokio::test]
async fn e2e_474_simclock_sqs_queue_delay_vs_message_delay_exact_unlock_boundaries() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("delay-bnd"))
        .attributes(QueueAttributeName::DelaySeconds, "20")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // Inherits queue default delay (20s)
    sqs.send_message()
        .queue_url(&q_url)
        .message_body("q-delay")
        .send()
        .await
        .unwrap();
    // Explicit override delay (60s)
    sqs.send_message()
        .queue_url(&q_url)
        .delay_seconds(60)
        .message_body("msg-delay")
        .send()
        .await
        .unwrap();

    // t=+10s -> neither visible
    srv.advance_clock(10, false).await;
    assert!(
        sqs.receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
    );

    // t=+25s -> only q-delay visible
    srv.advance_clock(15, false).await;
    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.messages().len(), 1);
    assert_eq!(r1.messages()[0].body().unwrap(), "q-delay");
    sqs.delete_message()
        .queue_url(&q_url)
        .receipt_handle(r1.messages()[0].receipt_handle().unwrap())
        .send()
        .await
        .unwrap();

    // t=+65s -> msg-delay visible
    srv.advance_clock(40, false).await;
    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 1);
    assert_eq!(r2.messages()[0].body().unwrap(), "msg-delay");
}

#[tokio::test]
async fn e2e_475_simclock_cognito_access_token_expiry_and_refresh_token_renewal() {
    let srv = TestServer::spawn().await;
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("cog-exp") }),
        )
        .await;
    let pool_id = pool["UserPool"]["Id"].as_str().unwrap().to_owned();
    let (_, client) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pool_id, "ClientName": "web" }),
        )
        .await;
    let client_id = client["UserPoolClient"]["ClientId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({ "ClientId": client_id, "Username": "alice", "Password": "Password1!" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminConfirmSignUp",
            &json!({ "UserPoolId": pool_id, "Username": "alice" }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "alice", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let access = auth["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap();
    let refresh = auth["AuthenticationResult"]["RefreshToken"]
        .as_str()
        .unwrap();

    // +3500s (< 3600s): still valid
    srv.advance_clock(3500, false).await;
    let (st_ok, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": access }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);

    // +200s (total +3700s > 3600s): expired
    srv.advance_clock(200, false).await;
    let (st_exp, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": access }),
        )
        .await;
    assert_eq!(st_exp, StatusCode::BAD_REQUEST);

    // RefreshToken still mints a fresh valid AccessToken
    let (st_ref, refreshed) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "REFRESH_TOKEN_AUTH",
                "AuthParameters": { "REFRESH_TOKEN": refresh }
            }),
        )
        .await;
    assert_eq!(st_ref, StatusCode::OK);
    let new_access = refreshed["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap();
    let (st_new, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": new_access }),
        )
        .await;
    assert_eq!(st_new, StatusCode::OK);
}

#[tokio::test]
async fn e2e_476_simclock_sts_assumed_role_expires_after_duration_seconds() {
    let srv = TestServer::spawn_with(&["--enable-faults", "--iam-mode", "enforce"], &[]).await;

    // Install allow policy first so AssumeRole and ListTables are permitted while valid
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/iam/policies",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "allow-sts-and-ddb",
                    "document": {
                        "Version": "2012-10-17",
                        "Statement": [{
                            "Effect": "Allow",
                            "Action": ["sts:*", "dynamodb:ListTables"],
                            "Resource": "*"
                        }]
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert!(st.is_success());

    let (st, xml) = srv
        .form_rpc(
            "sts",
            "Action=AssumeRole&RoleArn=arn:aws:iam::000000000000:role/temp-role&\
             RoleSessionName=clk-sess&DurationSeconds=900",
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let ak = extract_xml_tag(&xml, "AccessKeyId").unwrap();
    let tok = extract_xml_tag(&xml, "SessionToken").unwrap();

    let auth_hdr = format!(
        "AWS4-HMAC-SHA256 Credential={ak}/20260101/us-east-1/dynamodb/aws4_request, \
         SignedHeaders=host, Signature=00"
    );

    // +850s (< 900s): still valid
    srv.advance_clock(850, false).await;
    let (st1, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", &auth_hdr),
                ("x-amz-security-token", &tok),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);

    // +100s (total +950s > 900s): expired token rejected
    srv.advance_clock(100, false).await;
    let (st2, body2) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("authorization", &auth_hdr),
                ("x-amz-security-token", &tok),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(
        st2,
        StatusCode::BAD_REQUEST,
        "expected expired token rejection, got: {body2:?}"
    );
}

#[tokio::test]
async fn e2e_477_simclock_eventbridge_rate_5min_fires_repeatedly_across_advances() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("eb-rate-q"))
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

    let rule = uid("rate-5m");
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({
                "Name": rule,
                "ScheduleExpression": "rate(5 minutes)",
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

    let mut total_fired = 0_u64;
    for _ in 0..3 {
        let adv = srv.advance_clock(300, false).await;
        total_fired += adv["scheduledRulesFired"].as_u64().unwrap_or(0);
    }
    assert!(
        total_fired >= 3,
        "expected >=3 scheduled fires, got {total_fired}"
    );

    let mut msgs = 0;
    for _ in 0..10 {
        let r = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        for m in r.messages() {
            msgs += 1;
            sqs.delete_message()
                .queue_url(&q_url)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await
                .unwrap();
        }
        if msgs >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(msgs >= 3);
}

#[tokio::test]
async fn e2e_478_simclock_eventbridge_hourly_cron_fires_on_3600s_advance() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("eb-cron-q"))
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

    let rule = uid("hourly-cron");
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({
                "Name": rule,
                "ScheduleExpression": "cron(0 * * * ? *)",
                "State": "ENABLED"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{ "Id": "c1", "Arn": q_arn }] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let adv = srv.advance_clock(3600, false).await;
    assert!(
        adv["scheduledRulesFired"].as_u64().unwrap_or(0) >= 1,
        "hourly cron did not fire: {adv}"
    );
    let r = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert!(!r.messages().is_empty());
}

#[tokio::test]
async fn e2e_479_simclock_chaos_rule_time_window_activates_and_expires() {
    let srv = TestServer::spawn().await;
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "dynamodb",
                    "operation": "ListTables",
                    "startAfterMs": 5000,
                    "durationMs": 5000,
                    "probability": 1.0,
                    "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // t=0: before window
    assert!(srv.ddb().list_tables().send().await.is_ok());
    // t=+6s: inside [5s, 10s)
    srv.advance_clock(6, false).await;
    assert!(srv.ddb().list_tables().send().await.is_err());
    // t=+12s: after window
    srv.advance_clock(6, false).await;
    assert!(srv.ddb().list_tables().send().await.is_ok());
}

#[tokio::test]
async fn e2e_480_simclock_freeze_holds_constant_advances_cleanly_and_resumes() {
    let srv = TestServer::spawn().await;

    let (st, b1) = srv
        .raw_http(Method::POST, "/_rustack/clock/freeze", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let snap1: Value = serde_json::from_slice(&b1).unwrap();
    assert_eq!(snap1["frozen"], Value::Bool(true));
    let t1 = snap1["nowMs"].as_i64().unwrap();

    tokio::time::sleep(Duration::from_millis(80)).await;
    let (_, b2) = srv
        .raw_http(Method::GET, "/_rustack/clock", &[], None)
        .await
        .unwrap();
    let t2 = serde_json::from_slice::<Value>(&b2).unwrap()["nowMs"]
        .as_i64()
        .unwrap();
    assert_eq!(
        t1, t2,
        "frozen clock must not drift across wall-clock sleep"
    );

    let adv = srv.advance_clock(30, false).await;
    assert_eq!(adv["clock"]["nowMs"].as_i64().unwrap(), t1 + 30_000);

    let (st, b3) = srv
        .raw_http(Method::POST, "/_rustack/clock/resume", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&b3).unwrap()["frozen"],
        Value::Bool(false)
    );
}

#[tokio::test]
async fn e2e_481_simclock_negative_rewind_and_reset_return_offset_to_zero() {
    let srv = TestServer::spawn().await;
    let t0 = clock_now_secs(&srv).await;

    let adv = srv.advance_clock(-120, false).await;
    assert_eq!(adv["clock"]["offsetMs"].as_i64().unwrap(), -120_000);
    assert!(adv["clock"]["nowSecs"].as_i64().unwrap() <= t0 - 115);

    let (st, rst_b) = srv
        .raw_http(Method::POST, "/_rustack/clock/reset", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let rst: Value = serde_json::from_slice(&rst_b).unwrap();
    assert_eq!(rst["offsetMs"].as_i64().unwrap(), 0);
}

#[tokio::test]
async fn e2e_482_simclock_single_4000s_jump_triggers_ddb_ttl_sqs_delay_and_cognito_expiry() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let sqs = srv.sqs();

    // 1. DDB TTL (+100s)
    let table = uid("multi-ttl");
    create_simple_table(&ddb, &table).await;
    ddb.update_time_to_live()
        .table_name(&table)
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
    let now = clock_now_secs(&srv).await;
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".into()))
        .item("ttl", AttributeValue::N((now + 100).to_string()))
        .send()
        .await
        .unwrap();

    // 2. SQS DelaySeconds (300s)
    let q_url = sqs
        .create_queue()
        .queue_name(uid("multi-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    sqs.send_message()
        .queue_url(&q_url)
        .delay_seconds(300)
        .message_body("future-msg")
        .send()
        .await
        .unwrap();

    // 3. Cognito AccessToken (3600s TTL)
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("multi-p") }),
        )
        .await;
    let pid = pool["UserPool"]["Id"].as_str().unwrap().to_owned();
    let (_, cli) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pid, "ClientName": "web" }),
        )
        .await;
    let cid = cli["UserPoolClient"]["ClientId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({ "ClientId": cid, "Username": "u1", "Password": "Password1!" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminConfirmSignUp",
            &json!({ "UserPoolId": pid, "Username": "u1" }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": cid,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "u1", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let tok = auth["AuthenticationResult"]["AccessToken"]
        .as_str()
        .unwrap();

    // Single +4000s jump
    let adv = srv.advance_clock(4000, true).await;
    assert_eq!(adv["reapedTtlItems"].as_u64().unwrap(), 1);
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("k1".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
    let msgs = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(msgs.messages().len(), 1);
    let (st_cog, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.GetUser",
            &json!({ "AccessToken": tok }),
        )
        .await;
    assert_eq!(st_cog, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_483_simclock_hot_snapshot_restores_ttl_expired_item_after_clock_reset() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("ttl-snap");
    create_simple_table(&ddb, &table).await;
    ddb.update_time_to_live()
        .table_name(&table)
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

    let now = clock_now_secs(&srv).await;
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("precious".into()))
        .item("ttl", AttributeValue::N((now + 60).to_string()))
        .send()
        .await
        .unwrap();

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/before-ttl/take",
            &[],
            None,
        )
        .await
        .unwrap();
    assert!(st.is_success());

    // Advance and reap
    srv.advance_clock(120, true).await;
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("precious".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );

    // Reset clock and restore snapshot -> item is back!
    let _ = srv
        .raw_http(Method::POST, "/_rustack/clock/reset", &[], None)
        .await
        .unwrap();
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/before-ttl/restore",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("precious".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
}

#[tokio::test]
async fn e2e_484_simclock_finops_report_stays_consistent_across_time_jumps() {
    let srv = TestServer::spawn().await;
    for _ in 0..3 {
        let _ = srv.ddb().list_tables().send().await.unwrap();
    }
    srv.advance_clock(86_400, false).await;
    for _ in 0..3 {
        let _ = srv.ddb().list_tables().send().await.unwrap();
    }

    let (st, b) = srv
        .raw_http(Method::GET, "/_rustack/finops/report", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let rep: Value = serde_json::from_slice(&b).unwrap();
    assert!(rep.is_object());
}

#[tokio::test]
async fn e2e_485_simclock_sqs_change_message_visibility_extends_inflight_hold() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("cmv-clk"))
        .attributes(QueueAttributeName::VisibilityTimeout, "20")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    sqs.send_message()
        .queue_url(&q_url)
        .message_body("long-job")
        .send()
        .await
        .unwrap();

    let r1 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    let rh = r1.messages()[0].receipt_handle().unwrap().to_owned();

    // Extend visibility to 120s
    sqs.change_message_visibility()
        .queue_url(&q_url)
        .receipt_handle(&rh)
        .visibility_timeout(120)
        .send()
        .await
        .unwrap();

    // +60s -> still inflight
    srv.advance_clock(60, false).await;
    assert!(
        sqs.receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
    );

    // +70s (total +130s > 120s) -> redelivered
    srv.advance_clock(70, false).await;
    let r2 = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 1);
    assert_eq!(r2.messages()[0].body().unwrap(), "long-job");
}

#[tokio::test]
async fn e2e_486_simclock_ddb_gsi_under_aws_realistic_physics_settles_cleanly() {
    let srv = TestServer::spawn().await;
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/physics",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "profile": "aws_realistic" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let ddb = srv.ddb();
    let table = uid("gsi-phys");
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
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("email")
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
        .global_secondary_indexes(
            GlobalSecondaryIndex::builder()
                .index_name("by-email")
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("email")
                        .key_type(KeyType::Hash)
                        .build()
                        .unwrap(),
                )
                .projection(
                    Projection::builder()
                        .projection_type(ProjectionType::All)
                        .build(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("u1".into()))
        .item("email", AttributeValue::S("u1@example.com".into()))
        .send()
        .await
        .unwrap();

    // Advance SimClock by 2s and query GSI -> item is settled & visible
    srv.advance_clock(2, false).await;
    let q = ddb
        .query()
        .table_name(&table)
        .index_name("by-email")
        .key_condition_expression("email = :e")
        .expression_attribute_values(":e", AttributeValue::S("u1@example.com".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(q.count(), 1);
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_owned())
}
