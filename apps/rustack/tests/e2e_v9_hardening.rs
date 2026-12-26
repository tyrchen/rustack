//! Rustack V9 Hardening & Closure black-box runtime E2E verification suite:
//! - V9-P0: Step Functions `reset()` closure (`31/31` stateful services resettable), 11-service
//!   in-memory Hot Snapshot atomic rollback, and 6-service transparent `X-Rustack-Namespace`
//!   isolation + cleanup.
//! - V9-P1: `--strict-aws` production alignment mode (AWS hard limits, default IAM enforce &
//!   realistic physics, `/_health/ready` + `/_rustack/lifecycle` telemetry) and `rustack
//!   terraform-override` CLI generator.
//! - V9-P2: Public `rustack_cli::harness::RustackTestServer` zero-boilerplate harness and S3
//!   virtual-host wire conformance.

#![forbid(unsafe_code)]
#![allow(
    clippy::too_many_lines,
    clippy::similar_names,
    clippy::assert_is_empty,
    clippy::manual_assert
)]

#[path = "e2e/harness.rs"]
mod harness;

use bytes::Bytes;
use harness::TestServer;
use http::{Method, StatusCode};
use rustack_cli::harness::RustackTestServer;
use serde_json::{Value, json};
use tokio::process::Command;

async fn http_req(
    srv: &TestServer,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Bytes>,
) -> (StatusCode, Bytes) {
    srv.raw_http(method, path, headers, body)
        .await
        .expect("HTTP request failed")
}

async fn json_rpc_ns(
    srv: &TestServer,
    target: &str,
    content_type: &str,
    ns: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let mut headers = vec![("content-type", content_type), ("x-amz-target", target)];
    if let Some(ns_val) = ns {
        headers.push(("x-rustack-namespace", ns_val));
    }
    let (st, raw) = http_req(
        srv,
        Method::POST,
        "/",
        &headers,
        Some(Bytes::from(body.to_string())),
    )
    .await;
    let val = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (st, val)
}

#[tokio::test]
async fn test_v9_stepfunctions_reset_closure_and_full_lifecycle_matrix() {
    let srv = TestServer::spawn().await;

    // 1. Inspect /_rustack/lifecycle matrix.
    let (st, raw) = http_req(&srv, Method::GET, "/_rustack/lifecycle", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let report: Value = serde_json::from_slice(&raw).expect("valid lifecycle JSON");
    assert_eq!(report["closed"], true);
    assert_eq!(report["strictAws"], false);
    assert!(report["closureGaps"].as_array().unwrap().is_empty());

    let services = report["services"].as_array().expect("services array");
    assert!(services.len() >= 33);

    let sfn = services
        .iter()
        .find(|s| s["service"] == "stepfunctions")
        .expect("stepfunctions entry");
    assert_eq!(sfn["capabilities"]["resettable"], true);
    assert_eq!(sfn["resetWired"], true);

    let hot_snap_count = services
        .iter()
        .filter(|s| s["capabilities"]["hotSnapshot"] == true)
        .count();
    assert!(
        hot_snap_count >= 11,
        "expected >=11 hot-snapshot services, got {hot_snap_count}"
    );

    let ns_count = services
        .iter()
        .filter(|s| s["capabilities"]["namespaceIsolated"] == true)
        .count();
    assert!(
        ns_count >= 6,
        "expected >=6 namespace-isolated services, got {ns_count}"
    );

    // 2. Create a Step Functions state machine + start an execution, then reset.
    let def = json!({
        "StartAt": "Done",
        "States": { "Done": { "Type": "Pass", "Result": {"ok": true}, "End": true } }
    })
    .to_string();
    let (st, sm) = json_rpc_ns(
        &srv,
        "AWSStepFunctions.CreateStateMachine",
        "application/x-amz-json-1.0",
        None,
        &json!({
            "name": "v9-reset-sm",
            "definition": def,
            "roleArn": "arn:aws:iam::000000000000:role/sfn-role",
            "type": "STANDARD"
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "create state machine failed: {sm}");
    let sm_arn = sm["stateMachineArn"].as_str().expect("stateMachineArn");

    let (st, exec) = json_rpc_ns(
        &srv,
        "AWSStepFunctions.StartExecution",
        "application/x-amz-json-1.0",
        None,
        &json!({ "stateMachineArn": sm_arn, "input": "{}" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "start execution failed: {exec}");

    // 3. Reset all state and assert Step Functions machines are completely wiped.
    let (st, _) = http_req(&srv, Method::POST, "/_rustack/admin/reset", &[], None).await;
    assert_eq!(st, StatusCode::OK);

    let (st, listed) = json_rpc_ns(
        &srv,
        "AWSStepFunctions.ListStateMachines",
        "application/x-amz-json-1.0",
        None,
        &json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(listed["stateMachines"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn test_v9_expanded_11_service_hot_snapshot_atomic_rollback() {
    let srv = TestServer::spawn().await;

    // Seed baseline state across SQS, SSM, Secrets Manager, Route 53, Bedrock Agent, Cognito
    // Identity.
    let (st, q_base) = json_rpc_ns(
        &srv,
        "AmazonSQS.CreateQueue",
        "application/x-amz-json-1.0",
        None,
        &json!({ "QueueName": "snap-base-q" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "create sqs failed: {q_base}");

    let (st, _) = json_rpc_ns(
        &srv,
        "AmazonSSM.PutParameter",
        "application/x-amz-json-1.1",
        None,
        &json!({ "Name": "/snap/base", "Value": "v1", "Type": "String" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = json_rpc_ns(
        &srv,
        "secretsmanager.CreateSecret",
        "application/x-amz-json-1.1",
        None,
        &json!({ "Name": "snap/base-secret", "SecretString": "s1" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = http_req(
        &srv,
        Method::POST,
        "/2013-04-01/hostedzone",
        &[("content-type", "application/xml")],
        Some(Bytes::from(
            "<CreateHostedZoneRequest><Name>base.example.com.</Name><CallerReference>r1</\
             CallerReference></CreateHostedZoneRequest>",
        )),
    )
    .await;
    assert!(st.is_success(), "route53 create zone failed: {st}");

    let (st, _) = http_req(
        &srv,
        Method::POST,
        "/_rustack/admin/bedrock/kb",
        &[("content-type", "application/json")],
        Some(Bytes::from(
            json!({
                "knowledgeBaseId": "kb-base",
                "documents": [
                    { "id": "doc-1", "text": "baseline knowledge", "uri": "s3://kb/doc-1.md" }
                ]
            })
            .to_string(),
        )),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, idp_base) = json_rpc_ns(
        &srv,
        "AWSCognitoIdentityService.CreateIdentityPool",
        "application/x-amz-json-1.1",
        None,
        &json!({ "IdentityPoolName": "base-pool", "AllowUnauthenticatedIdentities": true }),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "create identity pool failed: {idp_base}"
    );

    // Take hot snapshot.
    let (st, raw) = http_req(
        &srv,
        Method::POST,
        "/_rustack/snapshots/hot/v9-clean/take",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let snap: Value = serde_json::from_slice(&raw).unwrap();
    let captured: Vec<&str> = snap["servicesCaptured"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in [
        "dynamodb",
        "s3",
        "ssm",
        "sqs",
        "iam",
        "lambda",
        "secretsmanager",
        "route53",
        "bedrock-agent-runtime",
        "cognito-identity",
    ] {
        assert!(
            captured.contains(&expected),
            "hot snapshot missing service '{expected}'; captured={captured:?}"
        );
    }

    // Mutate all those stores after snapshot.
    let (st, _) = json_rpc_ns(
        &srv,
        "AmazonSQS.CreateQueue",
        "application/x-amz-json-1.0",
        None,
        &json!({ "QueueName": "snap-dirty-q" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = json_rpc_ns(
        &srv,
        "secretsmanager.CreateSecret",
        "application/x-amz-json-1.1",
        None,
        &json!({ "Name": "snap/dirty-secret", "SecretString": "dirty" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = http_req(
        &srv,
        Method::POST,
        "/2013-04-01/hostedzone",
        &[("content-type", "application/xml")],
        Some(Bytes::from(
            "<CreateHostedZoneRequest><Name>dirty.example.com.</Name><CallerReference>r2</\
             CallerReference></CreateHostedZoneRequest>",
        )),
    )
    .await;
    assert!(st.is_success());

    let (st, _) = json_rpc_ns(
        &srv,
        "AWSCognitoIdentityService.CreateIdentityPool",
        "application/x-amz-json-1.1",
        None,
        &json!({ "IdentityPoolName": "dirty-pool", "AllowUnauthenticatedIdentities": true }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Restore hot snapshot and verify every dirty mutation vanished while baseline remained.
    let (st, _) = http_req(
        &srv,
        Method::POST,
        "/_rustack/snapshots/hot/v9-clean/restore",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, queues) = json_rpc_ns(
        &srv,
        "AmazonSQS.ListQueues",
        "application/x-amz-json-1.0",
        None,
        &json!({}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let q_str = queues.to_string();
    assert!(q_str.contains("snap-base-q"));
    assert!(!q_str.contains("snap-dirty-q"));

    let (st, dirty_sec) = json_rpc_ns(
        &srv,
        "secretsmanager.GetSecretValue",
        "application/x-amz-json-1.1",
        None,
        &json!({ "SecretId": "snap/dirty-secret" }),
    )
    .await;
    assert_ne!(
        st,
        StatusCode::OK,
        "dirty secret should vanish: {dirty_sec}"
    );

    let (st, base_sec) = json_rpc_ns(
        &srv,
        "secretsmanager.GetSecretValue",
        "application/x-amz-json-1.1",
        None,
        &json!({ "SecretId": "snap/base-secret" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(base_sec["SecretString"], "s1");

    let (st, zones_raw) = http_req(&srv, Method::GET, "/2013-04-01/hostedzone", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let zones_xml = String::from_utf8_lossy(&zones_raw);
    assert!(zones_xml.contains("base.example.com."));
    assert!(!zones_xml.contains("dirty.example.com."));

    let (st, pools) = json_rpc_ns(
        &srv,
        "AWSCognitoIdentityService.ListIdentityPools",
        "application/x-amz-json-1.1",
        None,
        &json!({ "MaxResults": 10 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let pools_str = pools.to_string();
    assert!(pools_str.contains("base-pool"));
    assert!(!pools_str.contains("dirty-pool"));
}

#[tokio::test]
async fn test_v9_multi_service_namespace_isolation_and_delete_cleanup() {
    let srv = TestServer::spawn().await;

    // Write identical names across two isolated namespaces for SSM, Secrets Manager, and SQS.
    for (ns, val) in [("alpha", "val-alpha"), ("beta", "val-beta")] {
        let (st, _) = json_rpc_ns(
            &srv,
            "AmazonSSM.PutParameter",
            "application/x-amz-json-1.1",
            Some(ns),
            &json!({ "Name": "/svc/db-url", "Value": val, "Type": "String" }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, _) = json_rpc_ns(
            &srv,
            "secretsmanager.CreateSecret",
            "application/x-amz-json-1.1",
            Some(ns),
            &json!({ "Name": "shared-api-key", "SecretString": val }),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, q) = json_rpc_ns(
            &srv,
            "AmazonSQS.CreateQueue",
            "application/x-amz-json-1.0",
            Some(ns),
            &json!({ "QueueName": "jobs-q" }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "sqs create in {ns} failed: {q}");
    }

    // Verify strict tenant isolation on reads.
    let (st, p_alpha) = json_rpc_ns(
        &srv,
        "AmazonSSM.GetParameter",
        "application/x-amz-json-1.1",
        Some("alpha"),
        &json!({ "Name": "/svc/db-url" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(p_alpha["Parameter"]["Value"], "val-alpha");

    let (st, s_beta) = json_rpc_ns(
        &srv,
        "secretsmanager.GetSecretValue",
        "application/x-amz-json-1.1",
        Some("beta"),
        &json!({ "SecretId": "shared-api-key" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s_beta["SecretString"], "val-beta");

    // Delete namespace `alpha` and verify SSM, Secrets Manager, and SQS resources are wiped
    // while `beta` stays untouched.
    let (st, _) = http_req(
        &srv,
        Method::DELETE,
        "/_rustack/namespaces/alpha",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = json_rpc_ns(
        &srv,
        "AmazonSSM.GetParameter",
        "application/x-amz-json-1.1",
        Some("alpha"),
        &json!({ "Name": "/svc/db-url" }),
    )
    .await;
    assert_ne!(st, StatusCode::OK, "alpha SSM param should be deleted");

    let (st, _) = json_rpc_ns(
        &srv,
        "secretsmanager.GetSecretValue",
        "application/x-amz-json-1.1",
        Some("alpha"),
        &json!({ "SecretId": "shared-api-key" }),
    )
    .await;
    assert_ne!(st, StatusCode::OK, "alpha secret should be deleted");

    let (st, q_alpha) = json_rpc_ns(
        &srv,
        "AmazonSQS.GetQueueUrl",
        "application/x-amz-json-1.0",
        Some("alpha"),
        &json!({ "QueueName": "jobs-q" }),
    )
    .await;
    assert_ne!(
        st,
        StatusCode::OK,
        "alpha queue should be deleted: {q_alpha}"
    );

    // Beta still intact across all three services.
    let (st, p_beta) = json_rpc_ns(
        &srv,
        "AmazonSSM.GetParameter",
        "application/x-amz-json-1.1",
        Some("beta"),
        &json!({ "Name": "/svc/db-url" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(p_beta["Parameter"]["Value"], "val-beta");

    let (st, s_beta2) = json_rpc_ns(
        &srv,
        "secretsmanager.GetSecretValue",
        "application/x-amz-json-1.1",
        Some("beta"),
        &json!({ "SecretId": "shared-api-key" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s_beta2["SecretString"], "val-beta");

    let (st, _) = json_rpc_ns(
        &srv,
        "AmazonSQS.GetQueueUrl",
        "application/x-amz-json-1.0",
        Some("beta"),
        &json!({ "QueueName": "jobs-q" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn test_v9_strict_aws_mode_limits_and_default_iam_physics_alignment() {
    // 1. Default --strict-aws auto-enables IAM enforce + aws_realistic physics.
    let strict_default = TestServer::spawn_with(&["--strict-aws"], &[]).await;
    let (st, cap_raw) = http_req(
        &strict_default,
        Method::GET,
        "/_rustack/capabilities",
        &[],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let caps: Value = serde_json::from_slice(&cap_raw).unwrap();
    assert_eq!(caps["strictAws"], true);
    assert_eq!(caps["iamMode"], "enforce");
    assert_eq!(caps["physicsProfile"], "aws_realistic");

    // 2. --strict-aws with explicit --iam-mode off --physics instant tests AWS hard limits
    //    directly.
    let srv = TestServer::spawn_with(
        &["--strict-aws", "--iam-mode", "off", "--physics", "instant"],
        &[],
    )
    .await;
    let (st, ready_raw) = http_req(&srv, Method::GET, "/_health/ready", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let ready: Value = serde_json::from_slice(&ready_raw).unwrap();
    assert_eq!(ready["strictAws"], true);

    let (st, lc_raw) = http_req(&srv, Method::GET, "/_rustack/lifecycle", &[], None).await;
    assert_eq!(st, StatusCode::OK);
    let lc: Value = serde_json::from_slice(&lc_raw).unwrap();
    assert_eq!(lc["strictAws"], true);

    // S3 strict bucket naming: rejects dots and amzn-s3-demo- prefix, accepts clean DNS name.
    let (st, _) = http_req(&srv, Method::PUT, "/bad.dotted.bucket", &[], None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = http_req(&srv, Method::PUT, "/amzn-s3-demo-foo", &[], None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = http_req(&srv, Method::PUT, "/clean-strict-bucket", &[], None).await;
    assert_eq!(st, StatusCode::OK);

    // SQS SendMessageBatch strict 256 KiB total payload limit (2 x 150 KiB = 300 KiB > 256 KiB).
    let (st, q) = json_rpc_ns(
        &srv,
        "AmazonSQS.CreateQueue",
        "application/x-amz-json-1.0",
        None,
        &json!({ "QueueName": "strict-batch-q" }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let q_url = q["QueueUrl"].as_str().expect("QueueUrl");

    let chunk_150k = "x".repeat(150 * 1024);
    let (st, err_batch) = json_rpc_ns(
        &srv,
        "AmazonSQS.SendMessageBatch",
        "application/x-amz-json-1.0",
        None,
        &json!({
            "QueueUrl": q_url,
            "Entries": [
                { "Id": "m1", "MessageBody": chunk_150k },
                { "Id": "m2", "MessageBody": chunk_150k }
            ]
        }),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "expected BatchRequestTooLong under --strict-aws, got {st}: {err_batch}"
    );
    assert!(err_batch.to_string().contains("BatchRequestTooLong"));
}

#[tokio::test]
async fn test_v9_terraform_override_cli_generates_complete_hcl() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out_file = tmp.path().join("override.tf");

    let output = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args([
            "terraform-override",
            "--endpoint",
            "http://127.0.0.1:4566",
            "--region",
            "eu-west-1",
            "--output",
        ])
        .arg(&out_file)
        .output()
        .await
        .expect("run terraform-override");
    assert!(
        output.status.success(),
        "terraform-override failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let hcl = tokio::fs::read_to_string(&out_file)
        .await
        .expect("read generated override.tf");
    assert!(hcl.contains("provider \"aws\" {"));
    assert!(hcl.contains("eu-west-1"));
    assert!(hcl.contains("s3_use_path_style           = true"));
    for key in [
        "s3",
        "dynamodb",
        "sqs",
        "ssm",
        "secretsmanager",
        "route53",
        "xray",
        "bedrockagentruntime",
        "cognitoidentity",
    ] {
        assert!(hcl.contains(key), "missing terraform endpoint '{key}'");
    }
}

#[tokio::test]
async fn test_v9_s3_virtual_host_routing_wire_conformance() {
    let srv = TestServer::spawn().await;

    let (st, _) = http_req(&srv, Method::PUT, "/vhost-demo", &[], None).await;
    assert_eq!(st, StatusCode::OK);

    let vhost = "vhost-demo.s3.localhost.localstack.cloud";
    let (st, _) = http_req(
        &srv,
        Method::PUT,
        "/hello.txt",
        &[("host", vhost)],
        Some(Bytes::from_static(b"virtual-host-payload")),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, body) = http_req(&srv, Method::GET, "/hello.txt", &[("host", vhost)], None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body.as_ref(), b"virtual-host-payload");
}

#[tokio::test]
async fn test_v9_public_rustack_test_server_harness_lifecycle() {
    let mut srv = RustackTestServer::builder()
        .binary(env!("CARGO_BIN_EXE_rustack"))
        .enable_faults(true)
        .spawn()
        .await
        .expect("spawn via public RustackTestServer harness");

    assert!(srv.endpoint().starts_with("http://127.0.0.1:"));
    let lc = srv.lifecycle_json().await.expect("lifecycle JSON");
    assert_eq!(lc["closed"], true);

    let snap = srv.take_hot_snapshot("harness-snap").await.expect("snap");
    assert_eq!(snap["name"], "harness-snap");
    srv.restore_hot_snapshot("harness-snap")
        .await
        .expect("restore");
    srv.reset().await.expect("reset");
    srv.stop();
}
