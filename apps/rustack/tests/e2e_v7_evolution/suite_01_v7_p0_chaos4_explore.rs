use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
};

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn v7_001_chaos4_metastable_overload_triggers_hysteresis_collapse_and_recovers() {
    let srv = TestServer::spawn_with(&["--enable-faults"], &[]).await;
    let ddb = srv.ddb();
    let table = uid("v7-meta");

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

    // Install a MetastableOverload rule that latches into collapse at concurrency >= 2
    // with 100% 503 load-shedding, plus a delay rule on a separate operation to hold 1
    // request in-flight so concurrency deterministically reaches 2.
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "dynamodb",
                    "operation": "GetItem",
                    "action": {
                        "type": "metastableOverload",
                        "concurrencyThreshold": 2,
                        "recoveryThreshold": 1,
                        "baseDelayMs": 0,
                        "shedProbability": 1.0,
                        "code": "ServiceUnavailable",
                        "statusCode": 503
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "dynamodb",
                    "operation": "ListTables",
                    "action": {
                        "type": "delay",
                        "delayMs": 350
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // Concurrency = 1 -> GetItem MUST succeed (below concurrencyThreshold=2).
    ddb.get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ok".to_owned()))
        .send()
        .await
        .expect("single in-flight GetItem must not trigger metastable collapse");

    // Hold one slow ListTables in-flight, then issue GetItem (concurrency reaches 2 -> collapse!).
    let slow_ddb = ddb.clone();
    let holder = tokio::spawn(async move { slow_ddb.list_tables().send().await });
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;

    let (st, body) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("content-type", "application/x-amz-json-1.0"),
                ("x-amz-target", "DynamoDB_20120810.GetItem"),
            ],
            Some(Bytes::from(
                json!({"TableName": table, "Key": {"pk": {"S": "ok"}}}).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(
        st,
        StatusCode::SERVICE_UNAVAILABLE,
        "GetItem at concurrency=2 must trip MetastableOverload 503: {}",
        String::from_utf8_lossy(&body)
    );
    assert!(
        String::from_utf8_lossy(&body).contains("metastable overload collapse"),
        "expected metastable overload error detail: {}",
        String::from_utf8_lossy(&body)
    );

    holder.await.unwrap().expect("slow holder should finish");

    // Once concurrency drops back to <= recoveryThreshold (1), the rule recovers!
    ddb.get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ok".to_owned()))
        .send()
        .await
        .expect("after concurrency drops to recoveryThreshold, GetItem must recover");
}

#[tokio::test]
async fn v7_002_chaos4_stale_connection_reset_poisons_reused_keepalive_connection() {
    let srv = TestServer::spawn_with(&["--enable-faults"], &[]).await;

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "dynamodb",
                    "operation": "ListTables",
                    "action": {
                        "type": "staleConnectionReset",
                        "afterRequests": 2
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let host_port = srv.endpoint.trim_start_matches("http://");
    let mut stream = TcpStream::connect(host_port).await.unwrap();
    let req_bytes = format!(
        "POST / HTTP/1.1\r\nHost: {host_port}\r\nConnection: keep-alive\r\nContent-Type: \
         application/x-amz-json-1.0\r\nX-Amz-Target: \
         DynamoDB_20120810.ListTables\r\nContent-Length: 2\r\n\r\n{{}}"
    );

    // 1st request on this Keep-Alive connection MUST succeed (200 OK).
    stream.write_all(req_bytes.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n1 = stream.read(&mut buf).await.unwrap();
    let first_resp = String::from_utf8_lossy(&buf[..n1]);
    assert!(
        first_resp.starts_with("HTTP/1.1 200"),
        "1st request on keep-alive connection must succeed, got: {first_resp}"
    );

    // 2nd reused request on the SAME TCP connection MUST trigger StaleConnectionReset!
    stream.write_all(req_bytes.as_bytes()).await.unwrap();
    let mut second_data = Vec::new();
    let read_res = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        stream.read_to_end(&mut second_data),
    )
    .await;
    let reset_observed = match read_res {
        Ok(Err(_) | Ok(0)) => true,
        Ok(Ok(_)) => !String::from_utf8_lossy(&second_data).contains("TableNames"),
        Err(_) => false,
    };
    assert!(
        reset_observed,
        "2nd request on reused keep-alive connection must be poisoned/reset, got: {}",
        String::from_utf8_lossy(&second_data)
    );
}

#[tokio::test]
async fn v7_003_chaos4_region_readonly_blocks_writes_allows_reads_and_blackout_blocks_all() {
    let srv = TestServer::spawn_with(&["--enable-faults"], &[]).await;
    let ddb = srv.ddb();
    let table = uid("v7-region");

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

    // Put us-east-1 into RegionReadOnly mode.
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "dynamodb",
                    "action": {
                        "type": "regionReadOnly",
                        "region": "us-east-1"
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // Write in us-east-1 MUST be blocked with 503 ReadOnlyRegionException.
    let (st, body) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("content-type", "application/x-amz-json-1.0"),
                ("x-amz-target", "DynamoDB_20120810.PutItem"),
                ("x-rustack-region", "us-east-1"),
            ],
            Some(Bytes::from(
                json!({"TableName": table, "Item": {"pk": {"S": "w1"}}}).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert!(String::from_utf8_lossy(&body).contains("ReadOnlyRegionException"));

    // Read in us-east-1 MUST still succeed!
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("content-type", "application/x-amz-json-1.0"),
                ("x-amz-target", "DynamoDB_20120810.GetItem"),
                ("x-rustack-region", "us-east-1"),
            ],
            Some(Bytes::from(
                json!({"TableName": table, "Key": {"pk": {"S": "w1"}}}).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Write in standby region us-west-2 MUST still succeed!
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("content-type", "application/x-amz-json-1.0"),
                ("x-amz-target", "DynamoDB_20120810.PutItem"),
                ("x-rustack-region", "us-west-2"),
            ],
            Some(Bytes::from(
                json!({"TableName": table, "Item": {"pk": {"S": "standby"}}}).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Escalate us-east-1 to RegionBlackout -> even reads fail with 503 RegionUnavailableException.
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "dynamodb",
                    "action": {
                        "type": "regionBlackout",
                        "region": "us-east-1"
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, body) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("content-type", "application/x-amz-json-1.0"),
                ("x-amz-target", "DynamoDB_20120810.GetItem"),
                ("x-rustack-region", "us-east-1"),
            ],
            Some(Bytes::from(
                json!({"TableName": table, "Key": {"pk": {"S": "w1"}}}).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert!(String::from_utf8_lossy(&body).contains("RegionUnavailableException"));
}

#[tokio::test]
async fn v7_004_rustack_chaos_explore_discovers_non_idempotent_bug_and_exports_repro() {
    let srv = TestServer::spawn_with(&["--enable-faults"], &[]).await;
    let ddb = srv.ddb();
    let table = uid("v7-ledger");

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

    // Seed initial account balance = 100.
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("acct-1".to_owned()))
        .item("bal", AttributeValue::N("100".to_owned()))
        .send()
        .await
        .unwrap();

    // Intentionally buggy non-idempotent debit workload: uses ADD -10 without an
    // idempotency token, and blindly retries once on HTTP 500! Under PostExecution 500,
    // the first debit committed (90) and the blind retry double-debits (80) -> violates bal==90!
    let workload_cmd = format!(
        "python3 -c 'import json, os, urllib.request, urllib.error;url = \
         os.environ[\"AWS_ENDPOINT_URL\"];body = \
         json.dumps({{\"TableName\":\"{table}\",\"Key\":{{\"pk\":{{\"S\":\"acct-1\"}}}},\"\
         UpdateExpression\":\"ADD bal \
         :d\",\"ExpressionAttributeValues\":{{\":d\":{{\"N\":\"-10\"}}}}}}).encode();req = \
         lambda: urllib.request.Request(url, data=body, \
         headers={{\"Content-Type\":\"application/x-amz-json-1.0\",\"X-Amz-Target\":\"\
         DynamoDB_20120810.UpdateItem\"}});\ntry:\n urllib.request.urlopen(req()).read()\nexcept \
         urllib.error.HTTPError:\n urllib.request.urlopen(req()).read()\n'"
    );
    let invariant_cmd = format!(
        "python3 -c 'import json, os, sys, urllib.request;url = \
         os.environ[\"AWS_ENDPOINT_URL\"];body = \
         json.dumps({{\"TableName\":\"{table}\",\"Key\":{{\"pk\":{{\"S\":\"acct-1\"}}}}}}).\
         encode();req = urllib.request.Request(url, data=body, \
         headers={{\"Content-Type\":\"application/x-amz-json-1.0\",\"X-Amz-Target\":\"\
         DynamoDB_20120810.GetItem\"}});res = json.loads(urllib.request.urlopen(req).read());bal \
         = int(res[\"Item\"][\"bal\"][\"N\"]);assert bal == 90, f\"double-debit detected: \
         expected bal=90, got bal={{bal}}\"\n'"
    );

    let repro_path = std::env::temp_dir().join(format!("{}-repro.json", uid("v7-explore")));
    let output = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args([
            "chaos",
            "explore",
            "--endpoint",
            &srv.endpoint,
            "--workload",
            &workload_cmd,
            "--invariant",
            &invariant_cmd,
            "--faults",
            "post_exec_500",
            "--output-repro",
            repro_path.to_str().unwrap(),
        ])
        .output()
        .await
        .unwrap();

    // Explorer MUST exit non-zero because it caught the double-debit bug!
    assert!(
        !output.status.success(),
        "chaos explore must fail when invariant is violated; stdout={}",
        String::from_utf8_lossy(&output.stdout)
    );
    let repro_raw = tokio::fs::read_to_string(&repro_path).await.unwrap();
    let repro: Value = serde_json::from_str(&repro_raw).unwrap();
    assert_eq!(repro["service"], "dynamodb");
    assert_eq!(repro["operation"], "UpdateItem");
    assert_eq!(repro["faultMode"], "post_exec_500");
    assert!(
        repro["invariantStderr"]
            .as_str()
            .is_some_and(|s| s.contains("double-debit detected")),
        "expected double-debit diagnostic in repro bundle: {repro}"
    );
    let _ = tokio::fs::remove_file(&repro_path).await;
}
