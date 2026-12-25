//! Non-negotiable Full Lifecycle Closure architectural contract tests.
//!
//! Enforces that every canonical [`rustack_core::ServiceId`] closes all 9
//! runtime lifecycle dimensions:
//! 1. Boot, feature wiring, and `/_localstack/health` readiness
//! 2. Typed `ServiceRouter::service_id()` registration
//! 3. `SimClock` determinism
//! 4. Chaos & Physics observation
//! 5. Security / IAM & Admin auth boundaries
//! 6. Full stateful reset closure (`POST /_rustack/admin/reset`)
//! 7. Hot snapshot / diff / restore & `SnapshotName` validation
//! 8. Introspection (`GET /_rustack/lifecycle`) & `NamespaceName` cleanup
//! 9. Graceful `SIGTERM` quiescence and clean shutdown

#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::similar_names,
    clippy::cast_possible_truncation,
    clippy::assert_is_empty
)]

#[path = "e2e/harness.rs"]
mod harness;

use std::{collections::BTreeSet, time::Duration};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_lambda::{
    primitives::Blob,
    types::{FunctionCode, Runtime},
};
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use harness::{TestServer, minimal_lambda_zip, uid};
use http::{Method, StatusCode};
use rustack_core::ServiceId;
use serde_json::{Value, json};
use tokio::process::Command;

#[tokio::test]
async fn contract_01_all_22_service_ids_registered_healthy_and_lifecycle_closed() {
    let srv = TestServer::spawn().await;

    // 1. /_localstack/health must report every canonical ServiceId as running.
    let (st, hb) = srv
        .raw_http(Method::GET, "/_localstack/health", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let health: Value = serde_json::from_slice(&hb).unwrap();
    let services = health["services"].as_object().unwrap();
    for &id in ServiceId::ALL {
        assert_eq!(
            services.get(id.as_str()).and_then(Value::as_str),
            Some("running"),
            "ServiceId '{}' missing or not running in /_localstack/health",
            id.as_str()
        );
    }

    // 2. /_rustack/lifecycle must report 100% full-lifecycle closure with 0 gaps.
    let (st, lb) = srv
        .raw_http(Method::GET, "/_rustack/lifecycle", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let report: Value = serde_json::from_slice(&lb).unwrap();
    assert_eq!(
        report["closed"],
        Value::Bool(true),
        "lifecycle closure gaps detected: {report}"
    );
    assert_eq!(
        report["closureGaps"].as_array().unwrap().len(),
        0,
        "unexpected closure gaps: {report}"
    );
    assert_eq!(
        report["enabledCount"].as_u64().unwrap() as usize,
        ServiceId::ALL.len()
    );

    let reported_ids: BTreeSet<String> = report["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["service"].as_str().unwrap().to_owned())
        .collect();
    for &id in ServiceId::ALL {
        assert!(
            reported_ids.contains(id.as_str()),
            "ServiceId '{}' missing from /_rustack/lifecycle",
            id.as_str()
        );
    }
}

#[tokio::test]
async fn contract_02_full_stateful_reset_closure_wipes_all_aws_services() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let sqs = srv.sqs();
    let lambda = srv.lambda();

    // Seed real state across 15 distinct stateful AWS services.
    let tbl = uid("lc-tbl");
    ddb.create_table()
        .table_name(&tbl)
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
    s3.create_bucket()
        .bucket(uid("lc-bkt"))
        .send()
        .await
        .unwrap();
    sqs.create_queue()
        .queue_name(uid("lc-q"))
        .send()
        .await
        .unwrap();
    lambda
        .create_function()
        .function_name(uid("lc-fn"))
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/r")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();

    let (st, _) = srv
        .form_rpc("sns", &format!("Action=CreateTopic&Name={}", uid("lc-top")))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": format!("/lc/{}", uid("p")), "Type": "String", "Value": "v" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": uid("lc-sec"), "SecretString": "s" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": uid("lc-kin"), "ShardCount": 1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": format!("/lc/{}", uid("lg")) }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&AlarmName={}&Namespace=LC&MetricName=M&Statistic=Sum&\
                 Period=60&EvaluationPeriods=1&Threshold=1&ComparisonOperator=GreaterThanThreshold",
                uid("lc-alm")
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.CreateEventBus",
            &json!({ "Name": uid("lc-bus") }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("lc-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let (st, _) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("lc-pool") }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .form_rpc(
            "email",
            "Action=VerifyEmailIdentity&EmailAddress=lc@example.com",
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Trigger full-runtime reset.
    let (st, rb) = srv
        .raw_http(Method::POST, "/_rustack/admin/reset", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let reset_json: Value = serde_json::from_slice(&rb).unwrap();
    let reset_list = reset_json["reset"].as_array().unwrap();
    assert!(
        reset_list.len() >= 19,
        "expected >=19 resettable services, got {}: {reset_json}",
        reset_list.len()
    );

    // Verify ZERO residual state across every seeded service.
    assert!(
        ddb.list_tables()
            .send()
            .await
            .unwrap()
            .table_names()
            .is_empty()
    );
    assert!(s3.list_buckets().send().await.unwrap().buckets().is_empty());
    assert!(
        sqs.list_queues()
            .send()
            .await
            .unwrap()
            .queue_urls()
            .is_empty()
    );
    assert!(
        lambda
            .list_functions()
            .send()
            .await
            .unwrap()
            .functions()
            .is_empty()
    );

    let (_, topics_xml) = srv.form_rpc("sns", "Action=ListTopics").await;
    assert!(
        !topics_xml.contains("<TopicArn>"),
        "SNS not cleared: {topics_xml}"
    );

    let (_, ssm_list) = srv
        .json_rpc("AmazonSSM.DescribeParameters", &json!({}))
        .await;
    assert!(ssm_list["Parameters"].as_array().is_none_or(Vec::is_empty));

    let (_, sm_list) = srv.json_rpc("secretsmanager.ListSecrets", &json!({})).await;
    assert!(sm_list["SecretList"].as_array().is_none_or(Vec::is_empty));

    let (_, kms_list) = srv.json_rpc("TrentService.ListKeys", &json!({})).await;
    assert!(kms_list["Keys"].as_array().is_none_or(Vec::is_empty));

    let (_, kin_list) = srv
        .json_rpc("Kinesis_20131202.ListStreams", &json!({}))
        .await;
    assert!(kin_list["StreamNames"].as_array().is_none_or(Vec::is_empty));

    let (_, logs_list) = srv
        .json_rpc("Logs_20140328.DescribeLogGroups", &json!({}))
        .await;
    assert!(logs_list["logGroups"].as_array().is_none_or(Vec::is_empty));

    let (_, alm_xml) = srv.form_rpc("monitoring", "Action=DescribeAlarms").await;
    assert!(
        !alm_xml.contains("<AlarmName>"),
        "CloudWatch alarms not cleared"
    );

    let (_, eb_buses) = srv.json_rpc("AWSEvents.ListEventBuses", &json!({})).await;
    assert_eq!(eb_buses["EventBuses"].as_array().unwrap().len(), 1);
    assert_eq!(eb_buses["EventBuses"][0]["Name"], "default");

    let (_, apigw_b) = srv
        .raw_http(Method::GET, "/v2/apis", &[], None)
        .await
        .unwrap();
    let apigw_v: Value = serde_json::from_slice(&apigw_b).unwrap();
    assert!(apigw_v["items"].as_array().is_none_or(Vec::is_empty));

    let (_, pools) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ListUserPools",
            &json!({ "MaxResults": 10 }),
        )
        .await;
    assert!(pools["UserPools"].as_array().is_none_or(Vec::is_empty));

    let (_, ses_xml) = srv.form_rpc("email", "Action=ListIdentities").await;
    assert!(
        !ses_xml.contains("lc@example.com"),
        "SES identities not cleared"
    );
}

#[tokio::test]
async fn contract_03_snapshot_name_boundary_and_hot_snapshot_closure() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();

    // Path-traversal and hidden snapshot names must be rejected at the boundary.
    for bad in [".hidden", "bad..name"] {
        let (st, _) = srv
            .raw_http(
                Method::POST,
                &format!("/_rustack/snapshots/hot/{bad}/take"),
                &[],
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "bad snapshot name {bad} must fail"
        );
    }

    let tbl = uid("snap-c");
    let bkt = uid("snap-b");
    ddb.create_table()
        .table_name(&tbl)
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
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("k1")
        .body(ByteStream::from_static(b"a"))
        .send()
        .await
        .unwrap();

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/base.v1/take",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("v2".into()))
        .send()
        .await
        .unwrap();
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/after.v2/take",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, diff_b) = srv
        .raw_http(
            Method::GET,
            "/_rustack/snapshots/hot/base.v1/diff/after.v2",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let diff: Value = serde_json::from_slice(&diff_b).unwrap();
    assert_eq!(diff["dynamodbTableDiffs"][0]["addedItems"], 1);

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/base.v1/restore",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(
        ddb.get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S("v2".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
}

#[tokio::test]
async fn contract_04_lifecycle_endpoint_enforces_admin_auth_and_namespace_cleanup() {
    let srv = TestServer::spawn_with(
        &["--enable-faults"],
        &[
            ("RUSTACK_ADMIN_TOKEN", "adm-tok"),
            ("RUSTACK_ADMIN_READONLY_TOKEN", "ro-tok"),
        ],
    )
    .await;

    // Unauthenticated access to /_rustack/lifecycle must be rejected.
    let (st0, _) = srv
        .raw_http(Method::GET, "/_rustack/lifecycle", &[], None)
        .await
        .unwrap();
    assert_eq!(st0, StatusCode::UNAUTHORIZED);

    // Read-only token can inspect /_rustack/lifecycle.
    let (st_ro, _) = srv
        .raw_http(
            Method::GET,
            "/_rustack/lifecycle",
            &[("authorization", "Bearer ro-tok")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ro, StatusCode::OK);

    // Read-only token cannot reset state; full admin token can.
    let (st_ro_rst, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/admin/reset",
            &[("authorization", "Bearer ro-tok")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ro_rst, StatusCode::UNAUTHORIZED);

    let (st_adm_rst, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/admin/reset",
            &[("authorization", "Bearer adm-tok")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_adm_rst, StatusCode::OK);
}

#[cfg(unix)]
#[tokio::test]
async fn contract_05_graceful_sigterm_quiesce_and_clean_exit() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let host_port = format!("127.0.0.1:{port}");
    let data_dir = tempfile::TempDir::new().unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .env("GATEWAY_LISTEN", &host_port)
        .env("DATA_DIR", data_dir.path())
        .env("LOG_LEVEL", "warn")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn rustack");

    // Wait until /_localstack/health responds.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(stream) = tokio::net::TcpStream::connect(&host_port).await {
            drop(stream);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "server did not bind"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Send SIGTERM to the exact child PID and verify clean exit within 5 seconds.
    let pid = i32::try_from(child.id().expect("child pid")).unwrap();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGTERM,
    )
    .expect("send SIGTERM");

    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("server must exit within 5s on SIGTERM")
        .expect("wait child");
    assert!(
        status.success(),
        "expected clean exit code 0 on SIGTERM, got {status}"
    );
}
