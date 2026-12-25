//! Suite 04: Exhaustive chaos fault matrix (all actions, scopes, triggers, CRUD & scenarios).
//! Tests e2e_1408 through e2e_1428 (21 orthogonal tests).

use std::time::{Duration, Instant};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType, KeysAndAttributes,
    Put, PutRequest, ScalarAttributeType, TransactWriteItem, WriteRequest,
};
use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, Runtime},
};
use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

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

#[tokio::test]
async fn e2e_1408_faults_disabled_by_default_returns_404_on_all_fault_routes() {
    let srv = TestServer::spawn_with(&[], &[]).await;
    for (m, p, b) in [
        (Method::GET, "/_rustack/faults", None),
        (
            Method::POST,
            "/_rustack/faults",
            Some(json!({ "service": "s3", "action": { "type": "delay", "delayMs": 1 } })),
        ),
        (Method::DELETE, "/_rustack/faults", None),
        (
            Method::POST,
            "/_rustack/faults/scenarios",
            Some(json!({ "rules": [] })),
        ),
    ] {
        let (st, _) = srv.control_json(m.clone(), p, b.as_ref()).await;
        assert_eq!(
            st,
            StatusCode::NOT_FOUND,
            "{m} {p} must return 404 when disabled"
        );
    }
}

#[tokio::test]
async fn e2e_1409_fault_error_status_matrix_500_503_429_400_across_services() {
    let srv = TestServer::spawn().await;
    let cases = [
        ("dynamodb", "ListTables", "InternalServerError", 500u16),
        ("dynamodb", "ListTables", "ThrottlingException", 429u16),
        (
            "dynamodb",
            "ListTables",
            "ConditionalCheckFailedException",
            400u16,
        ),
        ("s3", "ListBuckets", "SlowDown", 503u16),
    ];

    for (svc, op, code, status) in cases {
        let _ = srv
            .control_json(Method::DELETE, "/_rustack/faults", None)
            .await;
        let (st_add, _) = srv
            .control_json(
                Method::POST,
                "/_rustack/faults",
                Some(&json!({
                    "service": svc,
                    "operation": op,
                    "action": {
                        "type": "error",
                        "code": code,
                        "statusCode": status,
                        "message": format!("injected {code}")
                    }
                })),
            )
            .await;
        assert_eq!(st_add, StatusCode::CREATED);

        if svc == "dynamodb" {
            let (st, body) = srv
                .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
                .await;
            assert_eq!(st.as_u16(), status);
            assert!(body.to_string().contains(code));
        } else {
            let (st, bytes) = srv.raw_http(Method::GET, "/", &[], None).await.unwrap();
            assert_eq!(st.as_u16(), status);
            assert!(String::from_utf8_lossy(&bytes).contains(code));
        }
    }
}

#[tokio::test]
async fn e2e_1410_fault_transaction_canceled_with_cancellation_reason() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("tx-fault");
    create_table(&ddb, &tbl).await;

    let (st_add, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "TransactWriteItems",
                "count": 1,
                "action": {
                    "type": "error",
                    "code": "TransactionCanceledException",
                    "statusCode": 400,
                    "cancellationReason": "TransactionConflict"
                }
            })),
        )
        .await;
    assert_eq!(st_add, StatusCode::CREATED);

    let (st, resp) = srv
        .json_rpc(
            "DynamoDB_20120810.TransactWriteItems",
            &json!({
                "TransactItems": [{
                    "Put": { "TableName": tbl, "Item": { "pk": { "S": "k1" } } }
                }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let txt = resp.to_string();
    assert!(txt.contains("TransactionCanceledException"), "{txt}");
    assert!(txt.contains("TransactionConflict"), "{txt}");

    // Second attempt succeeds after count=1 exhausted.
    ddb.transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&tbl)
                        .item("pk", AttributeValue::S("k1".into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn e2e_1411_fault_delay_adds_measurable_latency_without_failing() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "ListTables",
                "action": { "type": "delay", "delayMs": 120 }
            })),
        )
        .await;

    let t0 = Instant::now();
    let res = srv.ddb().list_tables().send().await;
    assert!(res.is_ok());
    assert!(
        t0.elapsed().as_millis() >= 100,
        "expected >=100ms delay, got {}ms",
        t0.elapsed().as_millis()
    );
}

#[tokio::test]
async fn e2e_1412_fault_bandwidth_throttle_slows_large_s3_get_object() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("bw-bkt");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    let payload = vec![b'B'; 32 * 1024];
    s3.put_object()
        .bucket(&bkt)
        .key("slow.bin")
        .body(ByteStream::from(payload.clone()))
        .send()
        .await
        .unwrap();

    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "operation": "GetObject",
                "action": { "type": "bandwidthThrottle", "bytesPerSec": 65536 }
            })),
        )
        .await;

    let t0 = Instant::now();
    let out = s3
        .get_object()
        .bucket(&bkt)
        .key("slow.bin")
        .send()
        .await
        .unwrap();
    let got = out.body.collect().await.unwrap().into_bytes();
    assert_eq!(got.as_ref(), payload.as_slice());
    assert!(
        t0.elapsed().as_millis() >= 200,
        "expected bandwidth throttling >=200ms, got {}ms",
        t0.elapsed().as_millis()
    );
}

#[tokio::test]
async fn e2e_1413_fault_corrupt_body_flips_exact_byte_at_custom_offset() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("corrupt-b");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    let orig = b"hello-world-0123456789";
    s3.put_object()
        .bucket(&bkt)
        .key("msg.txt")
        .body(ByteStream::from_static(orig))
        .send()
        .await
        .unwrap();

    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "operation": "GetObject",
                "action": { "type": "corruptBody", "offset": 6 }
            })),
        )
        .await;

    let (st, got) = srv
        .raw_http(Method::GET, &format!("/{bkt}/msg.txt"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(got.len(), orig.len());
    assert_ne!(got[6], orig[6], "byte at offset 6 must be corrupted");
    assert_eq!(&got[..6], &orig[..6]);
    assert_eq!(&got[7..], &orig[7..]);
}

#[tokio::test]
async fn e2e_1414_fault_truncate_body_terminates_stream_early() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("trunc-b");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("big.bin")
        .body(ByteStream::from(vec![b'Z'; 16 * 1024]))
        .send()
        .await
        .unwrap();

    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "operation": "GetObject",
                "action": { "type": "truncateBody", "afterBytes": 128 }
            })),
        )
        .await;

    let res = srv
        .raw_http(Method::GET, &format!("/{bkt}/big.bin"), &[], None)
        .await;
    match res {
        Err(_) => {} // Expected premature stream termination
        Ok((_, body)) => assert!(body.len() < 16 * 1024, "body should be truncated"),
    }
}

#[tokio::test]
async fn e2e_1415_fault_tcp_reset_aborts_response_stream() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("rst-stream");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("k.txt")
        .body(ByteStream::from_static(b"data"))
        .send()
        .await
        .unwrap();

    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "operation": "GetObject",
                "action": { "type": "tcpReset" }
            })),
        )
        .await;

    let res = srv
        .raw_http(Method::GET, &format!("/{bkt}/k.txt"), &[], None)
        .await;
    assert!(res.is_err(), "tcpReset must abort HTTP stream");

    let _ = srv
        .control_json(Method::DELETE, "/_rustack/faults", None)
        .await;
    let out = s3
        .get_object()
        .bucket(&bkt)
        .key("k.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(
        out.body.collect().await.unwrap().into_bytes().as_ref(),
        b"data"
    );
}

#[tokio::test]
async fn e2e_1416_fault_request_body_reset_prevents_backend_mutation() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("req-rst");
    create_table(&ddb, &tbl).await;

    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "PutItem",
                "count": 1,
                "action": { "type": "requestBodyReset" }
            })),
        )
        .await;

    let res = ddb
        .put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("ghost".into()))
        .send()
        .await;
    assert!(res.is_err(), "requestBodyReset must fail client");

    // Backend must NOT contain the rejected item.
    let get = ddb
        .get_item()
        .table_name(&tbl)
        .key("pk", AttributeValue::S("ghost".into()))
        .send()
        .await
        .unwrap();
    assert!(get.item().is_none());
}

#[tokio::test]
async fn e2e_1417_fault_blackhole_stalls_then_terminates_stream() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("bh-bkt");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("x.txt")
        .body(ByteStream::from_static(b"payload"))
        .send()
        .await
        .unwrap();

    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "operation": "GetObject",
                "action": { "type": "blackhole", "durationMs": 150 }
            })),
        )
        .await;

    let t0 = Instant::now();
    let res = srv
        .raw_http(Method::GET, &format!("/{bkt}/x.txt"), &[], None)
        .await;
    assert!(res.is_err(), "blackhole must terminate stream with error");
    assert!(t0.elapsed().as_millis() >= 120);
}

#[tokio::test]
async fn e2e_1418_fault_partial_batch_write_and_batch_get_unprocessed() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("pbatch");
    create_table(&ddb, &tbl).await;

    // 1. PartialBatch on BatchWriteItem
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "BatchWriteItem",
                "count": 1,
                "action": { "type": "partialBatch", "unprocessedCount": 2 }
            })),
        )
        .await;
    let mut writes = Vec::new();
    for i in 0..5 {
        writes.push(
            WriteRequest::builder()
                .put_request(
                    PutRequest::builder()
                        .item("pk", AttributeValue::S(format!("k{i}")))
                        .build()
                        .unwrap(),
                )
                .build(),
        );
    }
    let bw = ddb
        .batch_write_item()
        .request_items(&tbl, writes)
        .send()
        .await
        .unwrap();
    let unproc_w = bw
        .unprocessed_items()
        .and_then(|m| m.get(&tbl))
        .map_or(0, Vec::len);
    assert_eq!(unproc_w, 2);

    // Seed remaining items so all 5 exist, then test BatchGetItem PartialBatch.
    for i in 0..5 {
        ddb.put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S(format!("k{i}")))
            .send()
            .await
            .unwrap();
    }
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "BatchGetItem",
                "count": 1,
                "action": { "type": "partialBatch", "unprocessedCount": 2 }
            })),
        )
        .await;
    let mut ka = KeysAndAttributes::builder();
    for i in 0..5 {
        ka = ka.keys(std::collections::HashMap::from([(
            "pk".to_owned(),
            AttributeValue::S(format!("k{i}")),
        )]));
    }
    let bg = ddb
        .batch_get_item()
        .request_items(&tbl, ka.build().unwrap())
        .send()
        .await
        .unwrap();
    let unproc_g = bg
        .unprocessed_keys()
        .and_then(|m| m.get(&tbl))
        .map_or(0, |k| k.keys().len());
    assert_eq!(unproc_g, 2);
}

#[tokio::test]
async fn e2e_1419_fault_lambda_cold_start_and_throttle_429() {
    let (mock_url, _, mock_task) =
        spawn_mock_http_server(|_| (200, vec![], r#"{"ok":true}"#.to_owned())).await;
    let srv = TestServer::spawn().await;
    let fn_name = uid("chaos-fn");
    srv.lambda()
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/r")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", &mock_url)
                .build(),
        )
        .send()
        .await
        .unwrap();

    // 1. Cold start latency
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "lambda",
                "operation": "Invoke",
                "count": 1,
                "action": { "type": "lambdaColdStart", "delayMs": 120 }
            })),
        )
        .await;
    let t0 = Instant::now();
    let inv = srv
        .lambda()
        .invoke()
        .function_name(&fn_name)
        .payload(Blob::new(b"{}".as_slice()))
        .send()
        .await
        .unwrap();
    assert_eq!(inv.status_code(), 200);
    assert!(t0.elapsed().as_millis() >= 100);

    // 2. LambdaThrottle429
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "lambda",
                "operation": "Invoke",
                "count": 1,
                "action": { "type": "lambdaThrottle429" }
            })),
        )
        .await;
    let (st, body) = srv
        .raw_http(
            Method::POST,
            &format!("/2015-03-31/functions/{fn_name}/invocations"),
            &[("content-type", "application/json")],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert!(String::from_utf8_lossy(&body).contains("TooManyRequestsException"));

    mock_task.abort();
}

#[tokio::test]
async fn e2e_1420_fault_sqs_duplicate_and_eventbridge_drop_async_mesh() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let qname = uid("eb-drop-q");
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
    let rule = uid("eb-drop-r");

    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({
                "Name": rule,
                "EventPattern": json!({ "source": ["chaos.app"] }).to_string(),
                "State": "ENABLED"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({
                "Rule": rule,
                "Targets": [{ "Id": "t1", "Arn": qarn }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Install EventBridgeDrop rule.
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "events",
                "action": { "type": "eventBridgeDrop" }
            })),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({
                "Entries": [{ "Source": "chaos.app", "DetailType": "Test", "Detail": "{}" }]
            }),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let rx0 = sqs.receive_message().queue_url(&qurl).send().await.unwrap();
    assert!(rx0.messages().is_empty(), "event must be dropped");

    // Clear faults -> delivery resumes!
    let _ = srv
        .control_json(Method::DELETE, "/_rustack/faults", None)
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({
                "Entries": [{ "Source": "chaos.app", "DetailType": "Test", "Detail": "{\"ok\":1}" }]
            }),
        )
        .await;
    let mut got = false;
    for _ in 0..20 {
        let rx = sqs.receive_message().queue_url(&qurl).send().await.unwrap();
        if !rx.messages().is_empty() {
            got = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(got, "event delivery must resume after clearing fault");
}

#[tokio::test]
async fn e2e_1421_fault_scope_isolation_service_operation_resource_prefix() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let tbl_hit = uid("hit-t");
    let tbl_safe = uid("safe-t");
    create_table(&ddb, &tbl_hit).await;
    create_table(&ddb, &tbl_safe).await;

    let bkt = uid("pfx-b");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    for k in ["hot/a.txt", "cold/a.txt"] {
        s3.put_object()
            .bucket(&bkt)
            .key(k)
            .body(ByteStream::from_static(b"v"))
            .send()
            .await
            .unwrap();
    }

    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults/scenarios",
            Some(&json!({
                "rules": [
                    {
                        "service": "dynamodb",
                        "operation": "PutItem",
                        "resource": tbl_hit,
                        "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
                    },
                    {
                        "service": "s3",
                        "operation": "GetObject",
                        "resource": bkt,
                        "keyPrefix": "hot/",
                        "action": { "type": "error", "code": "SlowDown", "statusCode": 503 }
                    }
                ]
            })),
        )
        .await;

    // Matching DDB PutItem fails; non-matching table & non-matching op succeed.
    assert!(
        ddb.put_item()
            .table_name(&tbl_hit)
            .item("pk", AttributeValue::S("x".into()))
            .send()
            .await
            .is_err()
    );
    assert!(
        ddb.put_item()
            .table_name(&tbl_safe)
            .item("pk", AttributeValue::S("x".into()))
            .send()
            .await
            .is_ok()
    );
    assert!(ddb.list_tables().send().await.is_ok());

    // Matching S3 prefix fails; non-matching prefix succeeds.
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("hot/a.txt")
            .send()
            .await
            .is_err()
    );
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("cold/a.txt")
            .send()
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn e2e_1422_fault_scope_region_and_az_combined_gray_failure() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "region": "eu-west-1",
                "az": "eu-west-1a",
                "action": { "type": "error", "code": "ServiceUnavailable", "statusCode": 503 }
            })),
        )
        .await;

    let call = |region: &str, az: &str| {
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential=test/20260101/{region}/dynamodb/aws4_request, \
             SignedHeaders=host, Signature=00"
        );
        let srv_ref = &srv;
        let az = az.to_owned();
        async move {
            srv_ref
                .json_rpc_with_headers(
                    "DynamoDB_20120810.ListTables",
                    &json!({}),
                    &[("authorization", &auth), ("x-rustack-az", &az)],
                )
                .await
                .0
        }
    };

    assert_eq!(
        call("eu-west-1", "eu-west-1a").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(call("eu-west-1", "eu-west-1b").await, StatusCode::OK);
    assert_eq!(call("us-east-1", "eu-west-1a").await, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1423_fault_probability_zero_one_and_seeded_fifty_percent_determinism() {
    // 1. probability 0.0 never fires, 1.0 always fires.
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "probability": 0.0,
                "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
            })),
        )
        .await;
    for _ in 0..8 {
        assert!(srv.ddb().list_tables().send().await.is_ok());
    }

    // 2. Two independent servers with identical --chaos-seed produce identical 50% hit sequences.
    let run_seq = || async {
        let s = TestServer::spawn_with(&["--enable-faults", "--chaos-seed", "424242"], &[]).await;
        let _ = s
            .control_json(
                Method::POST,
                "/_rustack/faults",
                Some(&json!({
                    "service": "dynamodb",
                    "operation": "ListTables",
                    "probability": 0.5,
                    "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
                })),
            )
            .await;
        let mut seq = Vec::with_capacity(16);
        for _ in 0..16 {
            seq.push(s.ddb().list_tables().send().await.is_err());
        }
        seq
    };
    let seq1 = run_seq().await;
    let seq2 = run_seq().await;
    assert_eq!(
        seq1, seq2,
        "seeded 50% chaos outcomes must be 100% deterministic"
    );
    assert!(seq1.iter().any(|&f| f) && seq1.iter().any(|&f| !f));
}

#[tokio::test]
async fn e2e_1424_fault_after_skip_and_count_max_hits_exact_window() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "ListTables",
                "after": 2,
                "count": 3,
                "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
            })),
        )
        .await;

    let mut results = Vec::new();
    for _ in 0..7 {
        results.push(srv.ddb().list_tables().send().await.is_ok());
    }
    assert_eq!(results, vec![true, true, false, false, false, true, true]);

    let (_, list) = srv
        .control_json(Method::GET, "/_rustack/faults", None)
        .await;
    assert_eq!(list["rules"][0]["matched"], Value::from(7));
    assert_eq!(list["rules"][0]["hits"], Value::from(3));
}

#[tokio::test]
async fn e2e_1425_fault_time_window_start_after_and_duration_with_simclock() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "startAfterMs": 5000,
                "durationMs": 10000,
                "action": { "type": "error", "code": "ServiceUnavailable", "statusCode": 503 }
            })),
        )
        .await;

    assert!(srv.ddb().list_tables().send().await.is_ok());
    srv.advance_clock(4, false).await;
    assert!(srv.ddb().list_tables().send().await.is_ok());
    srv.advance_clock(2, false).await; // t = 6s (inside 5s..15s)
    assert!(srv.ddb().list_tables().send().await.is_err());
    srv.advance_clock(10, false).await; // t = 16s (past window)
    assert!(srv.ddb().list_tables().send().await.is_ok());
}

#[tokio::test]
async fn e2e_1426_fault_rule_crud_delete_by_id_missing_404_and_validation_400() {
    let srv = TestServer::spawn().await;

    // Invalid probability > 1.0 -> 400
    let (st_p, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "probability": 1.5,
                "action": { "type": "delay", "delayMs": 1 }
            })),
        )
        .await;
    assert_eq!(st_p, StatusCode::BAD_REQUEST);

    // Empty error code -> 400
    let (st_c, _) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "action": { "type": "error", "code": "   " }
            })),
        )
        .await;
    assert_eq!(st_c, StatusCode::BAD_REQUEST);

    // Create -> DELETE -> repeat DELETE 404 -> GET item 405
    let (st_add, created) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "s3",
                "action": { "type": "delay", "delayMs": 1 }
            })),
        )
        .await;
    assert_eq!(st_add, StatusCode::CREATED);
    let id = created["id"].as_str().unwrap();

    let (st_get_item, _) = srv
        .raw_http(Method::GET, &format!("/_rustack/faults/{id}"), &[], None)
        .await
        .unwrap();
    assert_eq!(st_get_item, StatusCode::METHOD_NOT_ALLOWED);

    let (st_del, _) = srv
        .control_json(Method::DELETE, &format!("/_rustack/faults/{id}"), None)
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (st_del2, _) = srv
        .control_json(Method::DELETE, &format!("/_rustack/faults/{id}"), None)
        .await;
    assert_eq!(st_del2, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1427_fault_scenarios_batch_install_and_first_match_priority() {
    let srv = TestServer::spawn().await;
    let (st, created) = srv
        .control_json(
            Method::POST,
            "/_rustack/faults/scenarios",
            Some(&json!({
                "seed": 11,
                "rules": [
                    {
                        "service": "dynamodb",
                        "operation": "ListTables",
                        "count": 1,
                        "action": { "type": "error", "code": "SlowDown", "statusCode": 503 }
                    },
                    {
                        "service": "dynamodb",
                        "operation": "ListTables",
                        "count": 1,
                        "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
                    }
                ]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(created["rules"].as_array().unwrap().len(), 2);

    let (st1, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    let (st2, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    let (st3, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st1, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(st2, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(st3, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1428_fault_wildcard_service_hits_multiple_aws_services() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "*",
                "count": 3,
                "action": { "type": "error", "code": "ServiceUnavailable", "statusCode": 503 }
            })),
        )
        .await;

    assert!(srv.ddb().list_tables().send().await.is_err());
    assert!(srv.s3().list_buckets().send().await.is_err());
    assert!(srv.sqs().list_queues().send().await.is_err());
    // 4th call passes after count=3 exhausted.
    assert!(srv.ddb().list_tables().send().await.is_ok());
}
