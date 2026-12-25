use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_s3::{
    primitives::ByteStream,
    types::{CompletedMultipartUpload, CompletedPart},
};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn v6_006_apigateway_v1_control_plane_execution_api_key_quota_and_lifecycle_closure() {
    let srv = TestServer::spawn().await;

    // 1. Create REST API v1.
    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/restapis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("orders-v1"), "description": "V6 REST API v1" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let api: Value = serde_json::from_slice(&raw).unwrap();
    let api_id = api["id"].as_str().unwrap().to_owned();
    let root_id = api["rootResourceId"].as_str().unwrap().to_owned();

    // 2. Create /orders/{id} resource hierarchy.
    let (st, raw) = srv
        .raw_http(
            Method::POST,
            &format!("/restapis/{api_id}/resources/{root_id}"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "pathPart": "orders" }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let orders_id = serde_json::from_slice::<Value>(&raw).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, raw) = srv
        .raw_http(
            Method::POST,
            &format!("/restapis/{api_id}/resources/{orders_id}"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "pathPart": "{id}" }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let item_res_id = serde_json::from_slice::<Value>(&raw).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 3. Configure GET method requiring API key + MOCK integration.
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/restapis/{api_id}/resources/{item_res_id}/methods/GET"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "authorizationType": "NONE", "apiKeyRequired": true }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/restapis/{api_id}/resources/{item_res_id}/methods/GET/integration"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "type": "MOCK",
                    "requestTemplates": { "application/json": r#"{"order":"confirmed"}"# }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // 4. Deploy to stage "prod".
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/restapis/{api_id}/deployments"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "stageName": "prod" }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // 5. Create API Key + Usage Plan with quota limit = 2.
    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/apikeys",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": "partner-key", "value": "secret-v1-key-123" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let key_id = serde_json::from_slice::<Value>(&raw).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/usageplans",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": "tier-2", "quota": { "limit": 2 } }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let plan_id = serde_json::from_slice::<Value>(&raw).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/usageplans/{plan_id}/keys"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "keyId": key_id, "keyType": "API_KEY" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let exec_path = format!("/restapis/{api_id}/prod/_user_request_/orders/42");

    // 6. Missing API key -> 403 Forbidden.
    let (st, _) = srv
        .raw_http(Method::GET, &exec_path, &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 7. Valid API key -> 2 requests succeed (200 OK), 3rd hits Usage Plan quota (429)!
    for _ in 0..2 {
        let (st, raw) = srv
            .raw_http(
                Method::GET,
                &exec_path,
                &[("x-api-key", "secret-v1-key-123")],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
        let body: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(body["order"], "confirmed");
    }
    let (st_429, _) = srv
        .raw_http(
            Method::GET,
            &exec_path,
            &[("x-api-key", "secret-v1-key-123")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_429, StatusCode::TOO_MANY_REQUESTS);

    // 8. Verify 26-service lifecycle closure + admin reset wipes REST APIs!
    let (st, raw) = srv
        .raw_http(Method::GET, "/_rustack/lifecycle", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let report: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(report["closed"], Value::Bool(true), "gaps: {report}");
    assert!(report["closureGaps"].as_array().unwrap().is_empty());

    let (st, _) = srv
        .raw_http(Method::POST, "/_rustack/admin/reset", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let (st, raw) = srv
        .raw_http(Method::GET, "/restapis", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(
        serde_json::from_slice::<Value>(&raw).unwrap()["item"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn v6_007_s3_get_object_and_head_object_part_number_slicing() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("s3-partnum");
    let key = "multi.bin";
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let create = s3
        .create_multipart_upload()
        .bucket(&bucket)
        .key(key)
        .send()
        .await
        .unwrap();
    let upload_id = create.upload_id().unwrap().to_owned();

    // Part 1: 5 MiB of 'A', Part 2: 128 bytes of 'B'.
    let p1_bytes = vec![b'A'; 5 * 1024 * 1024];
    let p2_bytes = vec![b'B'; 128];

    let up1 = s3
        .upload_part()
        .bucket(&bucket)
        .key(key)
        .upload_id(&upload_id)
        .part_number(1)
        .body(ByteStream::from(p1_bytes.clone()))
        .send()
        .await
        .unwrap();
    let up2 = s3
        .upload_part()
        .bucket(&bucket)
        .key(key)
        .upload_id(&upload_id)
        .part_number(2)
        .body(ByteStream::from(p2_bytes.clone()))
        .send()
        .await
        .unwrap();

    s3.complete_multipart_upload()
        .bucket(&bucket)
        .key(key)
        .upload_id(&upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .parts(
                    CompletedPart::builder()
                        .part_number(1)
                        .e_tag(up1.e_tag().unwrap())
                        .build(),
                )
                .parts(
                    CompletedPart::builder()
                        .part_number(2)
                        .e_tag(up2.e_tag().unwrap())
                        .build(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();

    // GetObject(partNumber=2) returns ONLY the exact 128 bytes of Part 2 + parts_count=2!
    let part2_out = s3
        .get_object()
        .bucket(&bucket)
        .key(key)
        .part_number(2)
        .send()
        .await
        .unwrap();
    assert_eq!(part2_out.parts_count(), Some(2));
    assert_eq!(part2_out.content_length(), Some(128));
    let got_bytes = part2_out.body.collect().await.unwrap().into_bytes();
    assert_eq!(got_bytes.as_ref(), p2_bytes.as_slice());

    // HeadObject(partNumber=1) reports exact 5 MiB part length.
    let head1 = s3
        .head_object()
        .bucket(&bucket)
        .key(key)
        .part_number(1)
        .send()
        .await
        .unwrap();
    assert_eq!(head1.parts_count(), Some(2));
    assert_eq!(head1.content_length(), Some(5 * 1024 * 1024));

    // Out-of-range partNumber=3 returns error!
    let err = s3
        .get_object()
        .bucket(&bucket)
        .key(key)
        .part_number(3)
        .send()
        .await;
    assert!(err.is_err(), "out-of-range partNumber must fail");
}

#[tokio::test]
async fn v6_008_dynamodb_backup_restore_and_point_in_time_recovery() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let src_table = uid("ddb-src");
    let backup_restored = uid("ddb-from-bak");
    let pitr_restored = uid("ddb-from-pitr");

    ddb.create_table()
        .table_name(&src_table)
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

    for i in 1..=3 {
        ddb.put_item()
            .table_name(&src_table)
            .item("pk", AttributeValue::S(format!("row-{i}")))
            .item("v", AttributeValue::N(i.to_string()))
            .send()
            .await
            .unwrap();
    }

    // 1. CreateBackup -> DescribeBackup -> ListBackups.
    let (st, bak) = srv
        .json_rpc(
            "DynamoDB_20120810.CreateBackup",
            &json!({ "TableName": src_table, "BackupName": "nightly-1" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateBackup failed: {bak}");
    let backup_arn = bak["BackupDetails"]["BackupArn"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(bak["BackupDetails"]["BackupStatus"], "AVAILABLE");

    let (st, list) = srv
        .json_rpc(
            "DynamoDB_20120810.ListBackups",
            &json!({ "TableName": src_table }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list["BackupSummaries"].as_array().unwrap().len(), 1);

    // 2. Enable PITR and mutate source table (delete row-1), then restore from BOTH Backup & PITR!
    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.UpdateContinuousBackups",
            &json!({
                "TableName": src_table,
                "PointInTimeRecoverySpecification": { "PointInTimeRecoveryEnabled": true }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    ddb.delete_item()
        .table_name(&src_table)
        .key("pk", AttributeValue::S("row-1".to_owned()))
        .send()
        .await
        .unwrap();

    // RestoreTableFromBackup recovers all 3 original items!
    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.RestoreTableFromBackup",
            &json!({ "TargetTableName": backup_restored, "BackupArn": backup_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let scan_bak = ddb
        .scan()
        .table_name(&backup_restored)
        .send()
        .await
        .unwrap();
    assert_eq!(scan_bak.items().len(), 3);

    // RestoreTableToPointInTime clones current 2 items when PITR enabled!
    let (st, _) = srv
        .json_rpc(
            "DynamoDB_20120810.RestoreTableToPointInTime",
            &json!({
                "SourceTableName": src_table,
                "TargetTableName": pitr_restored,
                "UseLatestRestorableTime": true
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let scan_pitr = ddb.scan().table_name(&pitr_restored).send().await.unwrap();
    assert_eq!(scan_pitr.items().len(), 2);

    // DeleteBackup cleans up backup.
    let (st, del) = srv
        .json_rpc(
            "DynamoDB_20120810.DeleteBackup",
            &json!({ "BackupArn": backup_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        del["BackupDescription"]["BackupDetails"]["BackupStatus"],
        "DELETED"
    );
}
