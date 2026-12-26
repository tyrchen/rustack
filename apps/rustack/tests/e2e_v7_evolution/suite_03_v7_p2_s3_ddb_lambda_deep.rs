use std::collections::HashSet;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn v7_009_s3_bucket_replication_and_select_object_content_eventstream() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let src_bucket = uid("v7-rep-src");
    let dst_bucket = uid("v7-rep-dst");

    s3.create_bucket().bucket(&src_bucket).send().await.unwrap();
    s3.create_bucket().bucket(&dst_bucket).send().await.unwrap();

    // 1. Configure S3 Bucket Replication (prefix "orders/" -> dst_bucket).
    let rep_xml = format!(
        "<ReplicationConfiguration><Role>arn:aws:iam::000000000000:role/rep</Role><Rule><ID>r1</\
         ID><Status>Enabled</Status><Filter><Prefix>orders/</Prefix></\
         Filter><Destination><Bucket>arn:aws:s3:::{dst_bucket}</Bucket></Destination></Rule></\
         ReplicationConfiguration>"
    );
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{src_bucket}?replication"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(rep_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, got_xml) = srv
        .raw_http(
            Method::GET,
            &format!("/{src_bucket}?replication"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&got_xml).contains(&dst_bucket));

    // 2. Upload JSON Lines object matching "orders/" -> automatically replicated to dst_bucket!
    let jsonl = "{\"id\":1,\"tier\":\"gold\",\"amount\":250}\n{\"id\":2,\"tier\":\"free\",\"\
                 amount\":10}\n{\"id\":3,\"tier\":\"gold\",\"amount\":90}\n";
    s3.put_object()
        .bucket(&src_bucket)
        .key("orders/jan.jsonl")
        .body(jsonl.as_bytes().to_vec().into())
        .send()
        .await
        .unwrap();

    let src_obj = s3
        .get_object()
        .bucket(&src_bucket)
        .key("orders/jan.jsonl")
        .send()
        .await
        .unwrap();
    assert_eq!(
        src_obj
            .replication_status()
            .map(aws_sdk_s3::types::ReplicationStatus::as_str),
        Some("COMPLETED")
    );

    // Replica MUST exist in destination bucket with identical content and REPLICA status!
    let replica = s3
        .get_object()
        .bucket(&dst_bucket)
        .key("orders/jan.jsonl")
        .send()
        .await
        .expect("replicated object must be present in destination bucket");
    assert_eq!(
        replica
            .replication_status()
            .map(aws_sdk_s3::types::ReplicationStatus::as_str),
        Some("REPLICA")
    );
    let replica_bytes = replica.body.collect().await.unwrap().into_bytes();
    assert_eq!(String::from_utf8(replica_bytes.to_vec()).unwrap(), jsonl);

    // 3. Run S3 SelectObjectContent SQL query over JSON Lines -> EventStream binary frames!
    let select_xml = "<SelectObjectContentRequest><Expression>SELECT id, amount FROM s3object \
                      WHERE amount > \
                      100</Expression><ExpressionType>SQL</\
                      ExpressionType><InputSerialization><JSON><Type>LINES</Type></JSON></\
                      InputSerialization><OutputSerialization><JSON/></OutputSerialization></\
                      SelectObjectContentRequest>";
    let (st, frames) = srv
        .raw_http(
            Method::POST,
            &format!("/{src_bucket}/orders/jan.jsonl?select&select-type=2"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(select_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let wire_str = String::from_utf8_lossy(&frames);
    assert!(wire_str.contains("Records"), "missing Records event frame");
    assert!(wire_str.contains("Stats"), "missing Stats event frame");
    assert!(wire_str.contains("End"), "missing End event frame");
    assert!(
        wire_str.contains("250"),
        "expected row amount=250 in S3 Select output"
    );
    assert!(
        !wire_str.contains("\"amount\":10"),
        "row amount=10 must be filtered out"
    );

    // Verify DeleteBucketReplication clears config cleanly.
    let (st, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/{src_bucket}?replication"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, _) = srv
        .raw_http(
            Method::GET,
            &format!("/{src_bucket}?replication"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v7_010_dynamodb_partiql_execute_transaction_atomic_rollback_and_s3_export_import() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let table = uid("v7-tx-tbl");
    let import_tbl = uid("v7-imp-tbl");
    let bucket = uid("v7-ddb-exp");

    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    let created = ddb
        .create_table()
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
    let table_arn = created
        .table_description()
        .unwrap()
        .table_arn()
        .unwrap()
        .to_owned();

    // 1. PartiQL ExecuteTransaction: insert 2 items atomically.
    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteTransaction",
            &json!({
                "TransactStatements": [
                    { "Statement": format!("INSERT INTO \"{table}\" VALUE {{'pk': 'u1', 'bal': 100}}") },
                    { "Statement": format!("INSERT INTO \"{table}\" VALUE {{'pk': 'u2', 'bal': 50}}") }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // 2. PartiQL ExecuteTransaction with duplicate key on 2nd statement -> MUST roll back 1st!
    let (st, err_body) = srv
        .json_rpc(
            "DynamoDB_20120810.ExecuteTransaction",
            &json!({
                "TransactStatements": [
                    { "Statement": format!("INSERT INTO \"{table}\" VALUE {{'pk': 'u3-temp', 'bal': 999}}") },
                    { "Statement": format!("INSERT INTO \"{table}\" VALUE {{'pk': 'u1', 'bal': 0}}") }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(
        err_body["__type"]
            .as_str()
            .is_some_and(|t| t.contains("TransactionCanceledException")),
        "expected TransactionCanceledException, got {err_body}"
    );
    let rolled_back = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("u3-temp".to_owned()))
        .send()
        .await
        .unwrap();
    assert!(
        rolled_back.item().is_none(),
        "u3-temp must be rolled back when 2nd transaction statement failed"
    );

    // 3. ExportTableToPointInTime -> writes DynamoDB JSON Lines + manifest into local S3 bucket!
    let (st, exp) = srv
        .json_rpc(
            "DynamoDB_20120810.ExportTableToPointInTime",
            &json!({
                "TableArn": table_arn,
                "S3Bucket": bucket,
                "S3Prefix": "exports/v7",
                "ExportFormat": "DYNAMODB_JSON"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let export_arn = exp["ExportDescription"]["ExportArn"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(exp["ExportDescription"]["ExportStatus"], "COMPLETED");
    assert_eq!(exp["ExportDescription"]["ItemCount"], 2);

    let (st, desc_exp) = srv
        .json_rpc(
            "DynamoDB_20120810.DescribeExport",
            &json!({ "ExportArn": export_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(desc_exp["ExportDescription"]["ItemCount"], 2);

    // 4. ImportTable from S3 bucket -> creates brand-new table with all 2 exported items!
    let (st, imp) = srv
        .json_rpc(
            "DynamoDB_20120810.ImportTable",
            &json!({
                "S3BucketSource": {
                    "S3Bucket": bucket,
                    "S3KeyPrefix": "exports/v7"
                },
                "InputFormat": "DYNAMODB_JSON",
                "TableCreationParameters": {
                    "TableName": import_tbl,
                    "BillingMode": "PAY_PER_REQUEST",
                    "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }],
                    "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }]
                }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(imp["ImportTableDescription"]["ImportStatus"], "COMPLETED");
    assert_eq!(imp["ImportTableDescription"]["ImportedItemCount"], 2);

    let imported_u1 = ddb
        .get_item()
        .table_name(&import_tbl)
        .key("pk", AttributeValue::S("u1".to_owned()))
        .send()
        .await
        .unwrap();
    assert_eq!(
        imported_u1.item().and_then(|m| m.get("bal")),
        Some(&AttributeValue::N("100".to_owned()))
    );
}

#[tokio::test]
async fn v7_011_lambda_invoke_with_response_stream_and_alias_weighted_canary_routing() {
    let srv = TestServer::spawn().await;

    // Spin up a local hot-reload dev Lambda echo server that returns the executed version header.
    let dev_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dev_addr = dev_listener.local_addr().unwrap();
    let dev_task = tokio::spawn(async move {
        for _ in 0..30 {
            let Ok((mut sock, _)) = dev_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let exec_ver = req_str
                    .lines()
                    .find_map(|l| {
                        let lower = l.to_ascii_lowercase();
                        lower
                            .strip_prefix("x-rustack-executed-version:")
                            .map(|v| v.trim().to_owned())
                    })
                    .unwrap_or_else(|| "$LATEST".to_owned());
                let body = json!({ "servedByVersion": exec_ver, "stream": true }).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let fn_name = uid("v7-canary-fn");
    let dev_url = format!("http://{dev_addr}");
    // Create function with RUSTACK_DEV_ENDPOINT.
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/2015-03-31/functions",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "FunctionName": fn_name,
                    "Runtime": "python3.12",
                    "Role": "arn:aws:iam::000000000000:role/lambda-role",
                    "Handler": "index.handler",
                    "Code": { "ZipFile": "UEsFBgAAAAAAAAAAAAAAAAAAAAAAAA==" },
                    "Environment": { "Variables": { "RUSTACK_DEV_ENDPOINT": dev_url } }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // Publish version 1 and version 2.
    let (st, v1_raw) = srv
        .raw_http(
            Method::POST,
            &format!("/2015-03-31/functions/{fn_name}/versions"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({"Description": "v1"}).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let v1: Value = serde_json::from_slice(&v1_raw).unwrap();
    assert_eq!(v1["Version"], "1");

    // Update env description so PublishVersion allocates version 2.
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/2015-03-31/functions/{fn_name}/configuration"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "Description": "v2-canary",
                    "Environment": { "Variables": { "RUSTACK_DEV_ENDPOINT": dev_url, "CANARY": "1" } }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, v2_raw) = srv
        .raw_http(
            Method::POST,
            &format!("/2015-03-31/functions/{fn_name}/versions"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({"Description": "v2"}).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let v2: Value = serde_json::from_slice(&v2_raw).unwrap();
    assert_eq!(v2["Version"], "2");

    // Create Alias "live" pointing 50% to version 1 and 50% to version 2!
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/2015-03-31/functions/{fn_name}/aliases"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "Name": "live",
                    "FunctionVersion": "1",
                    "RoutingConfig": {
                        "AdditionalVersionWeights": { "2": 0.5 }
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // Invoke via InvokeWithResponseStream against alias "live" -> must receive valid EventStream
    // frames (`PayloadChunk` + `InvokeComplete`) and distribute traffic across versions 1 and 2!
    let mut seen_versions = HashSet::new();
    for _ in 0..10 {
        let (st, raw) = srv
            .raw_http(
                Method::POST,
                &format!(
                    "/2021-11-15/functions/{fn_name}/response-streaming-invocations?Qualifier=live"
                ),
                &[("content-type", "application/json")],
                Some(Bytes::from(r#"{"ping":true}"#)),
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
        let wire = String::from_utf8_lossy(&raw);
        assert!(wire.contains("PayloadChunk"), "missing PayloadChunk frame");
        assert!(
            wire.contains("InvokeComplete"),
            "missing InvokeComplete frame"
        );
        if wire.contains("\"servedByVersion\":\"1\"") {
            seen_versions.insert("1");
        }
        if wire.contains("\"servedByVersion\":\"2\"") {
            seen_versions.insert("2");
        }
    }
    assert!(
        seen_versions.contains("1") && seen_versions.contains("2"),
        "50/50 canary alias should route across both version 1 and version 2, saw: \
         {seen_versions:?}"
    );

    dev_task.abort();
}
