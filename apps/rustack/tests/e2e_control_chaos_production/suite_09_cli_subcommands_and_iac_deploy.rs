//! Suite 09: Real `rustack` binary CLI subcommands & declarative IaC deploy E2E.
//! Tests e2e_1513 through e2e_1533 (21 orthogonal tests).

use std::net::TcpListener as StdTcpListener;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::Command;

use crate::harness::{TestServer, uid};

fn rustack_bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rustack"))
}

#[tokio::test]
async fn e2e_1513_cli_version_long_and_short_flags_match_exact_format() {
    for flag in ["--version", "-v"] {
        let out = rustack_bin().arg(flag).output().await.unwrap();
        assert!(out.status.success(), "{flag} must exit 0");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.starts_with("rustack "),
            "unexpected version: {stdout}"
        );
        assert_eq!(stdout.trim().split(' ').count(), 2);
    }
}

#[tokio::test]
async fn e2e_1514_cli_help_long_and_short_flags_list_flags_and_services() {
    for flag in ["--help", "-h"] {
        let out = rustack_bin().arg(flag).output().await.unwrap();
        assert!(out.status.success(), "{flag} must exit 0");
        let txt = String::from_utf8_lossy(&out.stdout);
        for token in [
            "--enable-faults",
            "--snapshot",
            "--physics",
            "--iam-mode",
            "dynamodb",
            "s3",
        ] {
            assert!(txt.contains(token), "help missing '{token}'");
        }
    }
}

#[tokio::test]
async fn e2e_1515_cli_health_check_exits_0_healthy_and_nonzero_unreachable() {
    let srv = TestServer::spawn().await;
    let ok = rustack_bin()
        .arg("--health-check")
        .env("GATEWAY_LISTEN", &srv.host_port)
        .output()
        .await
        .unwrap();
    assert!(
        ok.status.success(),
        "health-check against live server must exit 0"
    );

    // Bind & immediately drop an ephemeral port so nothing listens there.
    let closed_port = StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let fail = rustack_bin()
        .arg("--health-check")
        .env("GATEWAY_LISTEN", format!("127.0.0.1:{closed_port}"))
        .output()
        .await
        .unwrap();
    assert!(
        !fail.status.success(),
        "health-check against closed port must fail"
    );
}

#[tokio::test]
async fn e2e_1516_cli_invalid_missing_and_conflicting_flags_rejected_nonzero() {
    let cases: &[&[&str]] = &[
        &["--definitely-unknown"],
        &["--snapshot"],
        &["--chaos-seed", "not-a-u64"],
        &["--health-check", "--enable-faults"],
        &["--snapshot", "a", "--snapshot", "b"],
        &["chaos", "invalid-sub"],
        &["tls", "invalid-sub"],
        &["deploy"],
    ];
    for args in cases {
        let out = rustack_bin().args(*args).output().await.unwrap();
        assert!(
            !out.status.success(),
            "args {args:?} must fail with non-zero exit"
        );
    }
}

#[tokio::test]
async fn e2e_1517_cli_doctor_outputs_valid_json_host_diagnostics() {
    let out = rustack_bin().arg("doctor").output().await.unwrap();
    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(report["os"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(report["arch"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(report["cpuCores"].as_u64().unwrap() >= 1);
    assert!(!report["recommendations"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_1518_cli_env_default_custom_region_and_tls_exports() {
    let out = rustack_bin()
        .args([
            "env",
            "--endpoint",
            "http://127.0.0.1:9999",
            "--region",
            "eu-west-1",
            "--tls",
        ])
        .output()
        .await
        .unwrap();
    assert!(out.status.success());
    let txt = String::from_utf8_lossy(&out.stdout);
    assert!(txt.contains("AWS_ENDPOINT_URL=\"https://127.0.0.1:9999\""));
    assert!(txt.contains("AWS_REGION=\"eu-west-1\""));
    assert!(txt.contains("AWS_ACCESS_KEY_ID=\"test\""));
}

#[tokio::test]
async fn e2e_1519_cli_tls_trust_generates_pem_cert_and_key_files() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("certs");
    let out = rustack_bin()
        .args(["tls", "trust", "--dir", dir.to_str().unwrap()])
        .output()
        .await
        .unwrap();
    assert!(out.status.success());
    let txt = String::from_utf8_lossy(&out.stdout);
    assert!(txt.contains("AWS_CA_BUNDLE="));
    let cert = tokio::fs::read_to_string(dir.join("cert.pem"))
        .await
        .unwrap();
    let key = tokio::fs::read_to_string(dir.join("key.pem"))
        .await
        .unwrap();
    assert!(cert.contains("BEGIN CERTIFICATE"));
    assert!(key.contains("BEGIN PRIVATE KEY"));
}

#[tokio::test]
async fn e2e_1520_cli_bench_ddb_batch_and_ddb_query_workloads() {
    let srv = TestServer::spawn().await;
    for wl in ["ddb-batch", "ddb-query"] {
        let out = rustack_bin()
            .args([
                "bench",
                "--workload",
                wl,
                "--endpoint",
                &srv.endpoint,
                "--concurrency",
                "2",
                "--duration",
                "1",
            ])
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "bench {wl} failed: {out:?}");
        let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rep["workload"], Value::String(wl.into()));
        assert_eq!(
            rep["mode"],
            Value::String("closed_loop_max_throughput".into())
        );
        assert!(rep["okRequests"].as_u64().unwrap() > 0);
        assert!(rep["rps"].as_f64().unwrap() > 0.0);
        assert!(rep["p50Us"].as_u64().unwrap() <= rep["p99Us"].as_u64().unwrap());
    }
}

#[tokio::test]
async fn e2e_1521_cli_bench_s3_objects_and_mixed_workloads() {
    let srv = TestServer::spawn().await;
    for wl in ["s3-objects", "mixed"] {
        let out = rustack_bin()
            .args([
                "bench",
                "--workload",
                wl,
                "--endpoint",
                &srv.endpoint,
                "--concurrency",
                "2",
                "--duration",
                "1",
            ])
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "bench {wl} failed: {out:?}");
        let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rep["workload"], Value::String(wl.into()));
        assert!(rep["totalRequests"].as_u64().unwrap() > 0);
    }
}

#[tokio::test]
async fn e2e_1522_cli_bench_open_loop_constant_arrival_rate_mode() {
    let srv = TestServer::spawn().await;
    let out = rustack_bin()
        .args([
            "bench",
            "--workload",
            "ddb-put",
            "--endpoint",
            &srv.endpoint,
            "--concurrency",
            "2",
            "--duration",
            "1",
            "--rate",
            "50",
        ])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "open-loop bench failed: {out:?}");
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        rep["mode"],
        Value::String("open_loop_constant_arrival".into())
    );
    assert_eq!(rep["targetRps"], Value::from(50));
    assert!(rep["okRequests"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn e2e_1523_cli_chaos_run_golden_presets_hot_partition_az_brownout_s3_slowdown() {
    let srv = TestServer::spawn().await;
    for preset in ["hot-partition", "az-brownout", "s3-slowdown-cascade"] {
        let _ = srv
            .control_json(Method::DELETE, "/_rustack/faults", None)
            .await;
        let out = rustack_bin()
            .args([
                "chaos",
                "run",
                "--preset",
                preset,
                "--endpoint",
                &srv.endpoint,
            ])
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "preset {preset} failed: {out:?}");
        let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rep["passed"], Value::Bool(true));
        assert!(rep["installedFaults"].as_u64().unwrap() >= 1);

        let (_, faults) = srv
            .control_json(Method::GET, "/_rustack/faults", None)
            .await;
        assert!(!faults["rules"].as_array().unwrap().is_empty());
    }
}

#[tokio::test]
async fn e2e_1524_cli_chaos_run_golden_presets_sqs_dup_eventual_and_lambda_cold_start() {
    let srv = TestServer::spawn().await;
    for preset in [
        "sqs-duplicate-storm",
        "eventual-consistency-race",
        "lambda-cold-start-storm",
    ] {
        let out = rustack_bin()
            .args([
                "chaos",
                "run",
                "--preset",
                preset,
                "--endpoint",
                &srv.endpoint,
            ])
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "preset {preset} failed: {out:?}");
    }
    let bad = rustack_bin()
        .args([
            "chaos",
            "run",
            "--preset",
            "no-such-preset",
            "--endpoint",
            &srv.endpoint,
        ])
        .output()
        .await
        .unwrap();
    assert!(!bad.status.success());
}

#[tokio::test]
async fn e2e_1525_cli_chaos_run_custom_yaml_with_business_invariants_and_reports() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let sqs = srv.sqs();

    let tbl = uid("inv-t");
    let bkt = uid("inv-b");
    let qn = uid("inv-q");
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
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k1".into()))
        .send()
        .await
        .unwrap();
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("f.txt")
        .body(aws_sdk_s3::primitives::ByteStream::from_static(b"ok"))
        .send()
        .await
        .unwrap();
    sqs.create_queue().queue_name(&qn).send().await.unwrap();

    let tmp = TempDir::new().unwrap();
    let sc_path = tmp.path().join("scenario.json");
    let junit_path = tmp.path().join("report.xml");
    let md_path = tmp.path().join("report.md");
    let scenario = json!({
        "name": "custom-inv-drill",
        "seed": 123,
        "invariants": [
            { "type": "ddbTableCount", "table": tbl, "minItems": 1, "maxItems": 5 },
            { "type": "s3ObjectCount", "bucket": bkt, "minObjects": 1, "maxObjects": 2 },
            { "type": "sqsQueueDepth", "queueName": qn, "maxMessages": 0 },
            { "type": "httpProbe", "method": "GET", "path": "/_localstack/health", "expectStatus": 200 }
        ]
    });
    tokio::fs::write(&sc_path, scenario.to_string())
        .await
        .unwrap();

    let out = rustack_bin()
        .args([
            "chaos",
            "run",
            sc_path.to_str().unwrap(),
            "--endpoint",
            &srv.endpoint,
            "--junit",
            junit_path.to_str().unwrap(),
            "--markdown",
            md_path.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "custom chaos failed: {out:?}");
    let junit = tokio::fs::read_to_string(&junit_path).await.unwrap();
    let md = tokio::fs::read_to_string(&md_path).await.unwrap();
    assert!(junit.contains("failures=\"0\""));
    assert!(md.contains("(PASS)"));
}

#[tokio::test]
async fn e2e_1526_cli_chaos_run_failing_invariant_exits_nonzero_and_writes_junit_failure() {
    let srv = TestServer::spawn().await;
    let tmp = TempDir::new().unwrap();
    let sc_path = tmp.path().join("fail.json");
    let junit_path = tmp.path().join("fail.xml");
    let scenario = json!({
        "name": "expected-fail",
        "invariants": [
            { "type": "httpProbe", "method": "GET", "path": "/_rustack/nonexistent", "expectStatus": 200 }
        ]
    });
    tokio::fs::write(&sc_path, scenario.to_string())
        .await
        .unwrap();

    let out = rustack_bin()
        .args([
            "chaos",
            "run",
            sc_path.to_str().unwrap(),
            "--endpoint",
            &srv.endpoint,
            "--junit",
            junit_path.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    let junit = tokio::fs::read_to_string(&junit_path).await.unwrap();
    assert!(junit.contains("<failure "));
}

#[tokio::test]
async fn e2e_1527_cli_chaos_run_with_admin_token_authenticates_cleanly() {
    let srv =
        TestServer::spawn_with(&["--enable-faults"], &[("RUSTACK_ADMIN_TOKEN", "cli-tok")]).await;

    let fail = rustack_bin()
        .args([
            "chaos",
            "run",
            "--preset",
            "hot-partition",
            "--endpoint",
            &srv.endpoint,
        ])
        .output()
        .await
        .unwrap();
    assert!(
        !fail.status.success(),
        "chaos run without admin token must fail"
    );

    let ok = rustack_bin()
        .args([
            "chaos",
            "run",
            "--preset",
            "hot-partition",
            "--endpoint",
            &srv.endpoint,
            "--admin-token",
            "cli-tok",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        ok.status.success(),
        "chaos run with --admin-token must succeed: {ok:?}"
    );
}

#[tokio::test]
async fn e2e_1528_cli_replay_reconstructs_ddb_state_after_admin_reset_at_high_speed() {
    let srv = TestServer::spawn().await;
    let tbl = uid("rep-tbl");
    let tmp = TempDir::new().unwrap();
    let trace_path = tmp.path().join("trace.jsonl");

    let line1 = json!({
        "method": "POST",
        "path": "/",
        "timestampMs": 1000,
        "target": "DynamoDB_20120810.CreateTable",
        "requestBody": json!({
            "TableName": tbl,
            "BillingMode": "PAY_PER_REQUEST",
            "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }],
            "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }]
        }).to_string()
    });
    let line2 = json!({
        "method": "POST",
        "path": "/",
        "timestampMs": 1100,
        "target": "DynamoDB_20120810.PutItem",
        "requestBody": json!({
            "TableName": tbl,
            "Item": { "pk": { "S": "replayed-1" }, "msg": { "S": "ok" } }
        }).to_string()
    });
    tokio::fs::write(&trace_path, format!("{line1}\n{line2}\n"))
        .await
        .unwrap();

    let out = rustack_bin()
        .args([
            "replay",
            trace_path.to_str().unwrap(),
            "--endpoint",
            &srv.endpoint,
            "--speed",
            "100",
        ])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "replay failed: {out:?}");
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["replayed"], Value::from(2));
    assert_eq!(rep["ok"], Value::from(2));

    let item = srv
        .ddb()
        .get_item()
        .table_name(&tbl)
        .key("pk", AttributeValue::S("replayed-1".into()))
        .send()
        .await
        .unwrap()
        .item()
        .cloned()
        .expect("replayed item must exist");
    assert_eq!(item["msg"].as_s().unwrap(), "ok");
}

#[tokio::test]
async fn e2e_1529_cli_replay_missing_or_malformed_trace_file_exits_nonzero() {
    let srv = TestServer::spawn().await;
    let miss = rustack_bin()
        .args([
            "replay",
            "/nonexistent/trace.jsonl",
            "--endpoint",
            &srv.endpoint,
        ])
        .output()
        .await
        .unwrap();
    assert!(!miss.status.success());

    let tmp = TempDir::new().unwrap();
    let bad_path = tmp.path().join("bad.jsonl");
    tokio::fs::write(&bad_path, "{broken-json-line\n")
        .await
        .unwrap();
    let bad = rustack_bin()
        .args([
            "replay",
            bad_path.to_str().unwrap(),
            "--endpoint",
            &srv.endpoint,
        ])
        .output()
        .await
        .unwrap();
    assert!(!bad.status.success());
}

#[tokio::test]
async fn e2e_1530_cli_deploy_yaml_provisions_all_supported_resource_types() {
    let srv = TestServer::spawn().await;
    let tbl = uid("dep-t");
    let bkt = uid("dep-b");
    let qn = uid("dep-q");
    let top = uid("dep-top");
    let kin = uid("dep-kin");
    let pool = uid("dep-pool");
    let sec = uid("dep-sec");
    let rule = uid("dep-rule");

    let yaml = format!(
        r"
AWSTemplateFormatVersion: '2010-09-09'
Resources:
  T:
    Type: AWS::DynamoDB::Table
    Properties:
      TableName: {tbl}
      BillingMode: PAY_PER_REQUEST
      AttributeDefinitions:
        - AttributeName: pk
          AttributeType: S
      KeySchema:
        - AttributeName: pk
          KeyType: HASH
  B:
    Type: AWS::S3::Bucket
    Properties:
      BucketName: {bkt}
  Q:
    Type: AWS::SQS::Queue
    Properties:
      QueueName: {qn}
  Top:
    Type: AWS::SNS::Topic
    Properties:
      TopicName: {top}
  Param:
    Type: AWS::SSM::Parameter
    Properties:
      Name: /deploy/env
      Type: String
      Value: staging
  Sec:
    Type: AWS::SecretsManager::Secret
    Properties:
      Name: {sec}
      SecretString: s3cr3t
  Kin:
    Type: AWS::Kinesis::Stream
    Properties:
      Name: {kin}
      ShardCount: 2
  Pool:
    Type: AWS::Cognito::UserPool
    Properties:
      UserPoolName: {pool}
  Rule:
    Type: AWS::Events::Rule
    Properties:
      Name: {rule}
      State: ENABLED
      ScheduleExpression: rate(5 minutes)
"
    );

    let tmp = TempDir::new().unwrap();
    let tpl = tmp.path().join("stack.yaml");
    tokio::fs::write(&tpl, yaml).await.unwrap();

    let out = rustack_bin()
        .args(["deploy", tpl.to_str().unwrap(), "--endpoint", &srv.endpoint])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "deploy failed: {out:?}");
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["deployed"].as_array().unwrap().len(), 9);
    assert!(rep["failures"].as_array().unwrap().is_empty());

    // Verify resources exist live on server.
    assert!(
        srv.ddb()
            .list_tables()
            .send()
            .await
            .unwrap()
            .table_names()
            .contains(&tbl)
    );
    assert!(
        srv.s3()
            .list_buckets()
            .send()
            .await
            .unwrap()
            .buckets()
            .iter()
            .any(|b| b.name() == Some(bkt.as_str()))
    );
    assert!(
        srv.sqs()
            .list_queues()
            .send()
            .await
            .unwrap()
            .queue_urls()
            .iter()
            .any(|u| u.ends_with(&qn))
    );
    let (_, param) = srv
        .json_rpc("AmazonSSM.GetParameter", &json!({ "Name": "/deploy/env" }))
        .await;
    assert_eq!(param["Parameter"]["Value"], Value::String("staging".into()));
    let (_, kin_d) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": kin }),
        )
        .await;
    assert_eq!(
        kin_d["StreamDescription"]["Shards"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn e2e_1531_cli_deploy_json_idempotent_rerun_and_unsupported_resource_skipped() {
    let srv = TestServer::spawn().await;
    let tbl = uid("idem-t");
    let bkt = uid("idem-b");
    let doc = json!({
        "Resources": {
            "MainTable": {
                "Type": "AWS::DynamoDB::Table",
                "Properties": {
                    "TableName": tbl,
                    "BillingMode": "PAY_PER_REQUEST",
                    "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }],
                    "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }]
                }
            },
            "MainBucket": {
                "Type": "AWS::S3::Bucket",
                "Properties": { "BucketName": bkt }
            },
            "CustomThing": {
                "Type": "AWS::Custom::UnsupportedWidget",
                "Properties": {}
            }
        }
    });

    let tmp = TempDir::new().unwrap();
    let tpl = tmp.path().join("stack.json");
    tokio::fs::write(&tpl, doc.to_string()).await.unwrap();

    for _ in 0..2 {
        let out = rustack_bin()
            .args(["deploy", tpl.to_str().unwrap(), "--endpoint", &srv.endpoint])
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "idempotent deploy failed: {out:?}");
        let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(rep["deployed"].as_array().unwrap().len(), 2);
        assert_eq!(rep["skipped"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn e2e_1532_cli_deploy_with_snapshot_and_admin_token_captures_hot_snapshot() {
    let srv =
        TestServer::spawn_with(&["--enable-faults"], &[("RUSTACK_ADMIN_TOKEN", "dep-tok")]).await;
    let bkt = uid("snap-dep-b");
    let doc = json!({
        "Resources": {
            "B": { "Type": "AWS::S3::Bucket", "Properties": { "BucketName": bkt } }
        }
    });
    let tmp = TempDir::new().unwrap();
    let tpl = tmp.path().join("s.json");
    tokio::fs::write(&tpl, doc.to_string()).await.unwrap();

    let out = rustack_bin()
        .args([
            "deploy",
            tpl.to_str().unwrap(),
            "--endpoint",
            &srv.endpoint,
            "--snapshot",
            "deployed-v1",
            "--admin-token",
            "dep-tok",
        ])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "deploy --snapshot failed: {out:?}");
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["snapshot"], Value::String("deployed-v1".into()));

    let (st, list_b) = srv
        .raw_http(
            Method::GET,
            "/_rustack/snapshots/hot",
            &[("x-rustack-admin-token", "dep-tok")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&list_b).contains("deployed-v1"));
}

#[tokio::test]
async fn e2e_1533_cli_deploy_invalid_template_or_missing_resources_exits_nonzero() {
    let srv = TestServer::spawn().await;
    let tmp = TempDir::new().unwrap();

    let no_res = tmp.path().join("no_res.json");
    tokio::fs::write(&no_res, r#"{"Parameters":{}}"#)
        .await
        .unwrap();
    let out1 = rustack_bin()
        .args([
            "deploy",
            no_res.to_str().unwrap(),
            "--endpoint",
            &srv.endpoint,
        ])
        .output()
        .await
        .unwrap();
    assert!(!out1.status.success());

    let bad_yaml = tmp.path().join("bad.yaml");
    tokio::fs::write(&bad_yaml, ":\n  - : :\n  [\n")
        .await
        .unwrap();
    let out2 = rustack_bin()
        .args([
            "deploy",
            bad_yaml.to_str().unwrap(),
            "--endpoint",
            &srv.endpoint,
        ])
        .output()
        .await
        .unwrap();
    assert!(!out2.status.success());
}
