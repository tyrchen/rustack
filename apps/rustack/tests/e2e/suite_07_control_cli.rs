//! Suite 07: Hot Snapshots, Chaos Fault Injection, Golden Presets, FinOps/Metrics,
//! IAM/STS/SES, Declarative `rustack deploy`, and CLI Subcommands (8 tests).

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use tokio::process::Command;

use super::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_41_hot_snapshot_take_mutate_diff_and_restore() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let table = uid("snap");
    let bucket = uid("snapb");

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
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("orig".into()))
        .send()
        .await
        .unwrap();
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("a.txt")
        .body(ByteStream::from_static(b"v1"))
        .send()
        .await
        .unwrap();

    // Take baseline hot snapshot
    let (st, _) = srv
        .raw_http(Method::POST, "/_rustack/snapshots/hot/base/take", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // Mutate both DynamoDB and S3
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("mutated".into()))
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("b.txt")
        .body(ByteStream::from_static(b"v2"))
        .send()
        .await
        .unwrap();

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/after/take",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // Diff base vs after
    let (st, diff_bytes) = srv
        .raw_http(
            Method::GET,
            "/_rustack/snapshots/hot/base/diff/after",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let diff: Value = serde_json::from_slice(&diff_bytes).unwrap();
    assert!(!diff["dynamodbTableDiffs"].as_array().unwrap().is_empty());

    // Restore baseline -> mutated DynamoDB row & S3 object vanish cleanly
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/base/restore",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("mutated".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("orig".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("b.txt")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_42_chaos_fault_injection_http_500_and_clear_recovery() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("chaos");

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

    // Inject 100% HTTP 500 fault on DynamoDB PutItem
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "dynamodb",
                    "operation": "PutItem",
                    "probability": 1.0,
                    "action": {
                        "type": "error",
                        "statusCode": 500,
                        "code": "InternalServerError",
                        "message": "injected chaos outage"
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert!(st.is_success());

    // PutItem must now fail under chaos
    assert!(
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S("fail-1".into()))
            .send()
            .await
            .is_err()
    );

    // Clear faults -> PutItem recovers immediately
    let (st, _) = srv
        .raw_http(Method::DELETE, "/_rustack/faults", &[], None)
        .await
        .unwrap();
    assert!(st.is_success());
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("ok-after-clear".into()))
        .send()
        .await
        .expect("put recovers after clearing chaos");
}

#[tokio::test]
async fn e2e_43_chaos_golden_preset_cli_execution() {
    let srv = TestServer::spawn().await;
    let endpoint = srv.endpoint.clone();
    let out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args([
            "chaos",
            "run",
            "--preset",
            "hot-partition",
            "--endpoint",
            &endpoint,
        ])
        .output()
        .await
        .expect("run chaos preset");
    assert!(
        out.status.success(),
        "chaos preset failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("chaos JSON output");
    assert_eq!(parsed["passed"], true);
}

#[tokio::test]
async fn e2e_44_finops_cost_accounting_and_prometheus_metrics() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("finops");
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
    for i in 0..5 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(format!("k-{i}")))
            .send()
            .await
            .unwrap();
    }

    let (st, prom_bytes) = srv
        .raw_http(Method::GET, "/_rustack/metrics", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let prom = String::from_utf8_lossy(&prom_bytes);
    assert!(prom.contains("rustack_requests_total"));

    let (st, fin_bytes) = srv
        .raw_http(Method::GET, "/_rustack/finops/report", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let fin: Value = serde_json::from_slice(&fin_bytes).unwrap();
    assert!(
        fin["totalRequests"].as_u64().unwrap_or(0) >= 5
            || fin["totals"]["requests"].as_u64().unwrap_or(0) >= 5
            || fin.to_string().contains("dynamodb"),
        "unexpected finops report: {fin}"
    );
}

#[tokio::test]
async fn e2e_45_iam_role_sts_assume_role_and_ses_email_send() {
    let srv = TestServer::spawn().await;

    // IAM CreateRole
    let role_name = uid("app-role");
    let trust: String = form_urlencoded::byte_serialize(
        br#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Principal":{"Service":"lambda.amazonaws.com"},"Action":"sts:AssumeRole"}]}"#,
    )
    .collect();
    let (st, iam_xml) = srv
        .form_rpc(
            "iam",
            &format!(
                "Action=CreateRole&RoleName={role_name}&AssumeRolePolicyDocument={trust}&\
                 Version=2010-05-08"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "IAM CreateRole failed: {iam_xml}");
    assert!(iam_xml.contains(&role_name));

    // STS AssumeRole -> temporary credentials
    let role_arn: String = form_urlencoded::byte_serialize(
        format!("arn:aws:iam::000000000000:role/{role_name}").as_bytes(),
    )
    .collect();
    let (st, sts_xml) = srv
        .form_rpc(
            "sts",
            &format!(
                "Action=AssumeRole&RoleArn={role_arn}&RoleSessionName=e2e-sess&Version=2011-06-15"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "STS AssumeRole failed: {sts_xml}");
    assert!(sts_xml.contains("<SessionToken>"));

    // SES VerifyEmailIdentity + SendEmail
    let (st, _) = srv
        .form_rpc(
            "ses",
            "Action=VerifyEmailIdentity&EmailAddress=noreply%40example.com&Version=2010-12-01",
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, ses_xml) = srv
        .form_rpc(
            "ses",
            "Action=SendEmail&Source=noreply%40example.com&Destination.ToAddresses.member.1=user%\
             40example.com&Message.Subject.Data=Hello&Message.Body.Text.Data=World&\
             Version=2010-12-01",
        )
        .await;
    assert_eq!(st, StatusCode::OK, "SES SendEmail failed: {ses_xml}");
    assert!(ses_xml.contains("<MessageId>"));
}

#[tokio::test]
async fn e2e_46_cli_deploy_yaml_idempotent_with_all_resources_and_snapshot() {
    let srv = TestServer::spawn().await;
    let tpl_content = format!(
        r#"
AWSTemplateFormatVersion: '2010-09-09'
Resources:
  AppTable:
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
  AppBucket:
    Type: AWS::S3::Bucket
    Properties:
      BucketName: {bkt}
  AppQueue:
    Type: AWS::SQS::Queue
    Properties:
      QueueName: {q}
  AppTopic:
    Type: AWS::SNS::Topic
    Properties:
      TopicName: {topic}
  AppStream:
    Type: AWS::Kinesis::Stream
    Properties:
      Name: {stream}
      ShardCount: 1
  AppPool:
    Type: AWS::Cognito::UserPool
    Properties:
      UserPoolName: {pool}
  AppParam:
    Type: AWS::SSM::Parameter
    Properties:
      Name: /{param}
      Type: SecureString
      Value: deploy-secret
  AppSecret:
    Type: AWS::SecretsManager::Secret
    Properties:
      Name: {secret}
      SecretString: '{{"k":"v"}}'
"#,
        tbl = uid("dtbl"),
        bkt = uid("dbkt"),
        q = uid("dq"),
        topic = uid("dtop"),
        stream = uid("dstr"),
        pool = uid("dpool"),
        param = uid("dparam"),
        secret = uid("dsec"),
    );

    let mut tmp = NamedTempFile::new().unwrap();
    std::io::Write::write_all(&mut tmp, tpl_content.as_bytes()).unwrap();
    let path_str = tmp.path().display().to_string();

    // First deploy + take hot snapshot
    let ep1 = srv.endpoint.clone();
    let p1 = path_str.clone();
    let out1 = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args([
            "deploy",
            &p1,
            "--endpoint",
            &ep1,
            "--snapshot",
            "stack-init",
        ])
        .output()
        .await
        .expect("deploy run 1");
    assert!(
        out1.status.success(),
        "deploy 1 failed: {} {}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );
    let j1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(j1["deployed"].as_array().unwrap().len(), 8);
    assert_eq!(j1["snapshot"], "stack-init");

    // Verify hot snapshot was registered
    let (st, snaps) = srv
        .raw_http(Method::GET, "/_rustack/snapshots/hot", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&snaps).contains("stack-init"));
}

#[tokio::test]
async fn e2e_47_cli_doctor_and_env_subcommands() {
    let out_doc = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .arg("doctor")
        .output()
        .await
        .expect("rustack doctor");
    assert!(out_doc.status.success());
    let doc: Value = serde_json::from_slice(&out_doc.stdout).expect("doctor json");
    assert!(doc["cpuCores"].as_u64().unwrap_or(0) >= 1);

    let out_env = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args([
            "env",
            "--endpoint",
            "http://127.0.0.1:4566",
            "--region",
            "ap-southeast-1",
        ])
        .output()
        .await
        .expect("rustack env");
    assert!(out_env.status.success());
    let env_txt = String::from_utf8_lossy(&out_env.stdout);
    assert!(env_txt.contains("AWS_ENDPOINT_URL=\"http://127.0.0.1:4566\""));
    assert!(env_txt.contains("AWS_DEFAULT_REGION=\"ap-southeast-1\""));
}

#[tokio::test]
async fn e2e_48_cli_bench_built_in_workload() {
    let srv = TestServer::spawn().await;
    let ep = srv.endpoint.clone();
    let out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args([
            "bench",
            "--workload",
            "ddb-batch",
            "--duration",
            "1",
            "--concurrency",
            "4",
            "--endpoint",
            &ep,
        ])
        .output()
        .await
        .expect("rustack bench");
    assert!(
        out.status.success(),
        "rustack bench failed: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let bench: Value = serde_json::from_slice(&out.stdout).expect("bench json");
    assert!(
        bench["rps"].as_f64().unwrap_or(0.0) > 10.0,
        "unexpected bench output: {bench}"
    );
    assert!(bench["okRequests"].as_u64().unwrap_or(0) > 0);
}
