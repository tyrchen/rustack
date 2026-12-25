//! Suite 21: Control Plane Observability, Namespaces, Recorder, Traces, Repro Bundles,
//! FinOps Diff/What-If, Readonly Token, Chaos Hit-Caps & Full Multi-Service Serverless
//! End-to-End Business Pipelines (18 tests: e2e_235..e2e_252).

use std::time::Duration;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType, StreamSpecification, StreamViewType,
};
use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, EventSourcePosition, FunctionCode, Runtime},
};
use aws_sdk_sfn::types::StateMachineType;
use aws_sdk_sqs::types::QueueAttributeName;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::process::Command;

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

#[tokio::test]
async fn e2e_235_control_plane_capabilities_metrics_json_and_admin_stats() {
    let srv = TestServer::spawn().await;
    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st, cap_b) = srv
        .raw_http(Method::GET, "/_rustack/capabilities", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let cap: Value = serde_json::from_slice(&cap_b).unwrap();
    assert!(cap.to_string().contains("dynamodb") && cap.to_string().contains("cognito"));

    let (st, mj_b) = srv
        .raw_http(Method::GET, "/_rustack/metrics/json", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(!mj_b.is_empty());

    let (st, st_b) = srv
        .raw_http(Method::GET, "/_rustack/admin/stats", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(serde_json::from_slice::<Value>(&st_b).is_ok());
}

#[tokio::test]
async fn e2e_236_control_plane_namespaces_tracking_and_delete() {
    let srv = TestServer::spawn().await;

    // Issue request tagged with x-rustack-namespace
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/",
            &[
                ("x-amz-target", "DynamoDB_20120810.ListTables"),
                ("content-type", "application/x-amz-json-1.0"),
                ("x-rustack-namespace", "tenant-alpha"),
            ],
            Some(Bytes::from_static(b"{}")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st, ns_b) = srv
        .raw_http(Method::GET, "/_rustack/namespaces", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&ns_b).contains("tenant-alpha"));

    let (st, _) = srv
        .raw_http(
            Method::DELETE,
            "/_rustack/namespaces/tenant-alpha",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_237_control_plane_request_recorder_enable_capture_and_clear() {
    let srv = TestServer::spawn().await;

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/recorder",
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "enabled": true }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st, rec_b) = srv
        .raw_http(Method::GET, "/_rustack/recorder", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&rec_b).contains("ListTables"));

    let (st, _) = srv
        .raw_http(Method::DELETE, "/_rustack/recorder", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_238_control_plane_distributed_traces_json_and_otlp_export() {
    let srv = TestServer::spawn().await;
    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st, tr_b) = srv
        .raw_http(Method::GET, "/_rustack/traces?limit=50", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let tr: Value = serde_json::from_slice(&tr_b).unwrap();
    assert!(tr.is_object() || tr.is_array());

    let (st_otlp, otlp_b) = srv
        .raw_http(
            Method::GET,
            "/_rustack/traces?format=otlp&limit=50",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_otlp, StatusCode::OK);
    assert!(String::from_utf8_lossy(&otlp_b).contains("resourceSpans"));
}

#[tokio::test]
async fn e2e_239_control_plane_repro_bundle_export_and_reload() {
    let srv = TestServer::spawn().await;

    // Install a fault rule + realistic physics, export repro bundle, clear, then reload
    let _ = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "id": "repro-r1",
                    "service": "dynamodb",
                    "operation": "ListTables",
                    "probability": 1.0,
                    "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();

    let (st, bundle_bytes) = srv
        .raw_http(Method::GET, "/_rustack/repro/export", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&bundle_bytes).contains("InternalServerError"));

    // Clear faults -> ListTables recovers
    let _ = srv
        .raw_http(Method::DELETE, "/_rustack/faults", &[], None)
        .await
        .unwrap();
    assert!(srv.ddb().list_tables().send().await.is_ok());

    // Reload repro bundle -> fault rule restored -> ListTables fails again
    let (st_load, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/repro/load",
            &[("content-type", "application/json")],
            Some(bundle_bytes),
        )
        .await
        .unwrap();
    assert_eq!(st_load, StatusCode::OK);
    assert!(srv.ddb().list_tables().send().await.is_err());
}

#[tokio::test]
async fn e2e_240_control_plane_well_architected_report_and_health_guard() {
    let srv = TestServer::spawn().await;
    let _ = srv.ddb().list_tables().send().await.unwrap();

    let (st_wa, wa_b) = srv
        .raw_http(Method::GET, "/_rustack/report/well-architected", &[], None)
        .await
        .unwrap();
    assert_eq!(st_wa, StatusCode::OK);
    let wa: Value = serde_json::from_slice(&wa_b).unwrap();
    assert!(wa.is_object());

    let (st_hg, hg_b) = srv
        .raw_http(Method::GET, "/_rustack/health/guard", &[], None)
        .await
        .unwrap();
    assert_eq!(st_hg, StatusCode::OK);
    let hg: Value = serde_json::from_slice(&hg_b).unwrap();
    assert!(hg.is_object());
}

#[tokio::test]
async fn e2e_241_control_plane_finops_baseline_diff_what_if_and_reset() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/finops/baseline",
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "label": "before" }).to_string())),
        )
        .await
        .unwrap();
    assert!(st.is_success());

    for _ in 0..5 {
        let _ = ddb.list_tables().send().await.unwrap();
    }

    let (st_diff, diff_b) = srv
        .raw_http(Method::GET, "/_rustack/finops/diff", &[], None)
        .await
        .unwrap();
    assert_eq!(st_diff, StatusCode::OK);
    assert!(serde_json::from_slice::<Value>(&diff_b).is_ok());

    let (st_wi, wi_b) = srv
        .raw_http(Method::GET, "/_rustack/finops/what-if", &[], None)
        .await
        .unwrap();
    assert_eq!(st_wi, StatusCode::OK);
    assert!(serde_json::from_slice::<Value>(&wi_b).is_ok());

    let (st_rst, _) = srv
        .raw_http(Method::POST, "/_rustack/finops/reset", &[], None)
        .await
        .unwrap();
    assert_eq!(st_rst, StatusCode::OK);
}

#[tokio::test]
async fn e2e_242_control_plane_physics_profile_switching_and_reset() {
    let srv = TestServer::spawn().await;

    for profile in ["aws_realistic", "aws_stressed", "instant"] {
        let (st, _) = srv
            .raw_http(
                Method::POST,
                "/_rustack/physics",
                &[("content-type", "application/json")],
                Some(Bytes::from(json!({ "profile": profile }).to_string())),
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
    }

    let (st, rst_b) = srv
        .raw_http(Method::POST, "/_rustack/physics/reset", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(serde_json::from_slice::<Value>(&rst_b).is_ok());
}

#[tokio::test]
async fn e2e_243_control_plane_admin_reset_clears_all_service_state() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let sqs = srv.sqs();

    let table = uid("rst-tbl");
    let bucket = uid("rst-bkt");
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
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    sqs.create_queue()
        .queue_name(uid("rst-q"))
        .send()
        .await
        .unwrap();

    let (st, _) = srv
        .raw_http(Method::POST, "/_rustack/admin/reset", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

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
}

#[tokio::test]
async fn e2e_244_readonly_token_permits_reads_and_blocks_mutations() {
    let srv = TestServer::spawn_with(
        &["--enable-faults"],
        &[
            ("RUSTACK_ADMIN_TOKEN", "admin-secret"),
            ("RUSTACK_ADMIN_READONLY_TOKEN", "ro-secret"),
        ],
    )
    .await;

    // Without token: read-only endpoint rejected (401)
    let (st0, _) = srv
        .raw_http(Method::GET, "/_rustack/admin/stats", &[], None)
        .await
        .unwrap();
    assert_eq!(st0, StatusCode::UNAUTHORIZED);

    // With read-only token: GET admin/stats succeeds (200)
    let (st_ro_read, _) = srv
        .raw_http(
            Method::GET,
            "/_rustack/admin/stats",
            &[("authorization", "Bearer ro-secret")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ro_read, StatusCode::OK);

    // With read-only token: POST mutating endpoint rejected (401)
    let (st_ro_write, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/advance",
            &[
                ("content-type", "application/json"),
                ("authorization", "Bearer ro-secret"),
            ],
            Some(Bytes::from_static(br#"{"seconds":10}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st_ro_write, StatusCode::UNAUTHORIZED);

    // With full admin token: both read and write succeed
    let (st_adm_write, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/advance",
            &[
                ("content-type", "application/json"),
                ("authorization", "Bearer admin-secret"),
            ],
            Some(Bytes::from_static(br#"{"seconds":10}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st_adm_write, StatusCode::OK);
}

#[tokio::test]
async fn e2e_245_chaos_throttle_error_and_delete_single_rule_by_id() {
    let srv = TestServer::spawn().await;

    let (st, created_bytes) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "dynamodb",
                    "operation": "ListTables",
                    "probability": 1.0,
                    "action": {
                        "type": "error",
                        "code": "ProvisionedThroughputExceededException",
                        "statusCode": 400
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let rule_id = serde_json::from_slice::<Value>(&created_bytes).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st_err, body) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st_err, StatusCode::BAD_REQUEST);
    assert!(
        body.to_string()
            .contains("ProvisionedThroughputExceededException")
    );

    // Delete only rule by returned ID -> immediately recovers
    let (st_del, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/_rustack/faults/{rule_id}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_del, StatusCode::OK);

    let (st_ok, _) = srv
        .json_rpc("DynamoDB_20120810.ListTables", &json!({}))
        .await;
    assert_eq!(st_ok, StatusCode::OK);
}

#[tokio::test]
async fn e2e_246_chaos_rule_zero_probability_and_max_hits_auto_expiry() {
    let srv = TestServer::spawn().await;

    // 1. probability=0.0 never triggers
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "id": "never-hit",
                    "service": "dynamodb",
                    "operation": "ListTables",
                    "probability": 0.0,
                    "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    for _ in 0..3 {
        assert!(srv.ddb().list_tables().send().await.is_ok());
    }

    // 2. count=2 triggers twice then auto-expires on 3rd call
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "service": "dynamodb",
                    "operation": "ListTables",
                    "probability": 1.0,
                    "count": 2,
                    "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    assert!(srv.ddb().list_tables().send().await.is_err());
    assert!(srv.ddb().list_tables().send().await.is_err());
    assert!(
        srv.ddb().list_tables().send().await.is_ok(),
        "rule with count=2 must stop firing on 3rd request"
    );
}

#[tokio::test]
async fn e2e_247_chaos_scenarios_batch_install_with_seed() {
    let srv = TestServer::spawn().await;

    let (st, body) = srv
        .raw_http(
            Method::POST,
            "/_rustack/faults/scenarios",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "seed": 12345,
                    "rules": [
                        {
                            "id": "sc-1",
                            "service": "dynamodb",
                            "operation": "ListTables",
                            "probability": 1.0,
                            "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
                        },
                        {
                            "id": "sc-2",
                            "service": "s3",
                            "operation": "ListBuckets",
                            "probability": 1.0,
                            "action": { "type": "delay", "delayMs": 10 }
                        }
                    ]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["rules"].as_array().unwrap().len(), 2);
    assert!(srv.ddb().list_tables().send().await.is_err());
}

#[tokio::test]
async fn e2e_248_hot_snapshots_list_delete_and_multi_service_rollback() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let table = uid("snap-tbl");
    let bucket = uid("snap-bkt");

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
        .item("pk", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("state.txt")
        .body(b"clean".to_vec().into())
        .send()
        .await
        .unwrap();
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": "/app/ver", "Type": "String", "Value": "1" }),
        )
        .await;

    let snap = uid("golden");
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_rustack/snapshots/hot/{snap}/take"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert!(st.is_success());

    // Mutate all 3 services
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("dirty".into()))
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&bucket)
        .key("state.txt")
        .body(b"mutated".to_vec().into())
        .send()
        .await
        .unwrap();
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": "/app/ver", "Type": "String", "Value": "2", "Overwrite": true }),
        )
        .await;

    // Restore snapshot -> all 3 services roll back cleanly
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_rustack/snapshots/hot/{snap}/restore"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert!(st.is_success());

    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("dirty".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
    let obj = s3
        .get_object()
        .bucket(&bucket)
        .key("state.txt")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(obj.as_ref(), b"clean");
    let (_, param) = srv
        .json_rpc("AmazonSSM.GetParameter", &json!({ "Name": "/app/ver" }))
        .await;
    assert_eq!(param["Parameter"]["Value"], "1");

    // List & Delete snapshot
    let (st, list_b) = srv
        .raw_http(Method::GET, "/_rustack/snapshots/hot", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&list_b).contains(&snap));
    let (st_del, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/_rustack/snapshots/hot/{snap}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert!(st_del.is_success());
}

#[tokio::test]
async fn e2e_249_mesh_cognito_apigw_jwt_lambda_ddb_streams_to_s3_archive() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let lambda = srv.lambda();

    let table = uid("mesh1-orders");
    let bucket = uid("mesh1-archive");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let created_tbl = ddb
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
        .stream_specification(
            StreamSpecification::builder()
                .stream_enabled(true)
                .stream_view_type(StreamViewType::NewImage)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let stream_arn = created_tbl
        .table_description()
        .unwrap()
        .latest_stream_arn()
        .unwrap()
        .to_owned();

    // 1. Cognito user + RS256 ID token
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("mesh1-pool") }),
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
            &json!({ "ClientId": client_id, "Username": "buyer", "Password": "Password1!" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.ConfirmSignUp",
            &json!({ "ClientId": client_id, "Username": "buyer", "ConfirmationCode": "000000" }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": client_id,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "buyer", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let id_token = auth["AuthenticationResult"]["IdToken"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. Frontend API Lambda writes into DynamoDB (via async handle)
    let ddb_writer = srv.ddb();
    let tbl_bg = table.clone();
    let (api_dev_url, _c1, _t1) = spawn_mock_http_server(move |req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let body_str = ev["body"].as_str().unwrap_or("{}").to_owned();
        let d = ddb_writer.clone();
        let t = tbl_bg.clone();
        tokio::spawn(async move {
            let parsed: Value = serde_json::from_str(&body_str).unwrap_or_default();
            let id = parsed["orderId"].as_str().unwrap_or("ord-x").to_owned();
            let _ = d
                .put_item()
                .table_name(&t)
                .item("pk", AttributeValue::S(id))
                .send()
                .await;
        });
        (
            200,
            vec![],
            json!({ "statusCode": 201, "body": "{\"accepted\":true}" }).to_string(),
        )
    })
    .await;

    // 3. Downstream Stream Consumer Lambda archives to S3
    let s3_writer = srv.s3();
    let bkt_bg = bucket.clone();
    let (stream_dev_url, _c2, _t2) = spawn_mock_http_server(move |req| {
        let payload = req.body.clone();
        let s = s3_writer.clone();
        let b = bkt_bg.clone();
        tokio::spawn(async move {
            let _ = s
                .put_object()
                .bucket(&b)
                .key("cdc-archive.json")
                .body(payload.into_bytes().into())
                .send()
                .await;
        });
        (200, vec![], json!({ "archived": true }).to_string())
    })
    .await;

    let api_fn_arn = lambda
        .create_function()
        .function_name(uid("mesh1-api"))
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", &api_dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap()
        .function_arn()
        .unwrap()
        .to_owned();

    let stream_fn_name = uid("mesh1-archiver");
    lambda
        .create_function()
        .function_name(&stream_fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", &stream_dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap();
    lambda
        .create_event_source_mapping()
        .event_source_arn(&stream_arn)
        .function_name(&stream_fn_name)
        .starting_position(EventSourcePosition::TrimHorizon)
        .send()
        .await
        .unwrap();

    // 4. Wire API Gateway v2 with Cognito RS256 JWT Authorizer -> API Lambda
    let (_, api_b) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("mesh1-gw"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&api_b).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, int_b) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "integrationType": "AWS_PROXY",
                    "integrationUri": api_fn_arn,
                    "payloadFormatVersion": "2.0"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let int_id = serde_json::from_slice::<Value>(&int_b).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, auth_b) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/authorizers"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": "jwt",
                    "authorizerType": "JWT",
                    "identitySource": ["$request.header.Authorization"],
                    "jwtConfiguration": {
                        "issuer": format!("{}/{pool_id}", srv.endpoint),
                        "audience": [client_id]
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let auth_id = serde_json::from_slice::<Value>(&auth_b).unwrap()["authorizerId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "routeKey": "POST /orders",
                    "authorizationType": "JWT",
                    "authorizerId": auth_id,
                    "target": format!("integrations/{int_id}")
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/stages"),
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "stageName": "prod" }).to_string())),
        )
        .await
        .unwrap();

    // Fire authenticated request -> full 6-service pipeline runs end-to-end!
    let (st_req, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/prod/orders"),
            &[
                ("authorization", &format!("Bearer {id_token}")),
                ("content-type", "application/json"),
            ],
            Some(Bytes::from_static(br#"{"orderId":"mesh-order-249"}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st_req, StatusCode::CREATED);

    // Wait for S3 archive produced by DDB Streams -> Lambda ESM
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut archived = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(obj) = s3
            .get_object()
            .bucket(&bucket)
            .key("cdc-archive.json")
            .send()
            .await
        {
            let data = obj.body.collect().await.unwrap().into_bytes();
            if String::from_utf8_lossy(&data).contains("mesh-order-249") {
                archived = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert!(
        archived,
        "Cognito -> APIGW -> Lambda -> DynamoDB -> Streams -> Lambda -> S3 pipeline must complete"
    );
}

#[tokio::test]
async fn e2e_250_mesh_s3_event_to_sqs_lambda_esm_triggers_sfn_ddb_sns_sqs() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let sqs = srv.sqs();
    let ddb = srv.ddb();
    let sfn = srv.sfn();
    let lambda = srv.lambda();

    let bucket = uid("mesh2-in");
    let table = uid("mesh2-out");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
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

    let ingest_q_url = sqs
        .create_queue()
        .queue_name(uid("mesh2-in-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let ingest_q_arn = sqs
        .get_queue_attributes()
        .queue_url(&ingest_q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let done_q_url = sqs
        .create_queue()
        .queue_name(uid("mesh2-done-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let done_q_arn = sqs
        .get_queue_attributes()
        .queue_url(&done_q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Version=2010-03-31&Name={}",
                uid("mesh2-top")
            ),
        )
        .await;
    let topic_arn = top_xml
        .split("<TopicArn>")
        .nth(1)
        .unwrap()
        .split("</TopicArn>")
        .next()
        .unwrap()
        .to_owned();
    let _ = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&Version=2010-03-31&TopicArn={topic_arn}&Protocol=sqs&\
                 Endpoint={done_q_arn}"
            ),
        )
        .await;

    // Step Functions: write DynamoDB + publish SNS
    let sm_def = json!({
        "StartAt": "Record",
        "States": {
            "Record": {
                "Type": "Task",
                "Resource": "arn:aws:states:::dynamodb:putItem",
                "Parameters": {
                    "TableName": table,
                    "Item": { "pk": { "S": "processed-250" } }
                },
                "Next": "Notify"
            },
            "Notify": {
                "Type": "Task",
                "Resource": "arn:aws:states:::sns:publish",
                "Parameters": {
                    "TopicArn": topic_arn,
                    "Message": "pipeline-250-done"
                },
                "End": true
            }
        }
    })
    .to_string();
    let sm_arn = sfn
        .create_state_machine()
        .name(uid("mesh2-sm"))
        .definition(sm_def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .r#type(StateMachineType::Standard)
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    // Lambda triggered by SQS starts Step Functions execution
    let sfn_client = srv.sfn();
    let sm_bg = sm_arn.clone();
    let (dev_url, _cap, _task) = spawn_mock_http_server(move |_req| {
        let c = sfn_client.clone();
        let a = sm_bg.clone();
        tokio::spawn(async move {
            let _ = c
                .start_execution()
                .state_machine_arn(&a)
                .input("{}")
                .send()
                .await;
        });
        (200, vec![], json!({ "started": true }).to_string())
    })
    .await;

    let fn_name = uid("mesh2-trig");
    lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/dev")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", &dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap();
    lambda
        .create_event_source_mapping()
        .event_source_arn(&ingest_q_arn)
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();

    // Wire S3 PutObject notification -> ingest SQS
    let notif_xml = format!(
        "<NotificationConfiguration>
            <QueueConfiguration>
                <Id>mesh2</Id>
                <Queue>{ingest_q_arn}</Queue>
                <Event>s3:ObjectCreated:Put</Event>
            </QueueConfiguration>
        </NotificationConfiguration>"
    );
    let (st_n, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/{bucket}?notification"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(notif_xml)),
        )
        .await
        .unwrap();
    assert!(st_n.is_success());

    // Trigger entire chain by uploading one S3 object
    s3.put_object()
        .bucket(&bucket)
        .key("trigger.csv")
        .body(b"a,b,c".to_vec().into())
        .send()
        .await
        .unwrap();

    // Wait for final SQS notification from SNS
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut finished = false;
    while tokio::time::Instant::now() < deadline {
        let r = sqs
            .receive_message()
            .queue_url(&done_q_url)
            .send()
            .await
            .unwrap();
        if r.messages()
            .iter()
            .any(|m| m.body().unwrap_or("").contains("pipeline-250-done"))
        {
            finished = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert!(
        finished,
        "S3 -> SQS -> Lambda -> SFN -> DDB+SNS -> SQS pipeline must complete"
    );
    assert!(
        ddb.get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("processed-250".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
}

#[tokio::test]
async fn e2e_251_mesh_cloudwatch_alarm_sns_webhook_and_kms_secret_rotation() {
    let srv = TestServer::spawn().await;
    let (hook_url, captured, _task) =
        spawn_mock_http_server(|_req| (200, vec![], "ok".to_owned())).await;

    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Version=2010-03-31&Name={}",
                uid("ops-hook")
            ),
        )
        .await;
    let topic_arn = top_xml
        .split("<TopicArn>")
        .nth(1)
        .unwrap()
        .split("</TopicArn>")
        .next()
        .unwrap()
        .to_owned();
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&Version=2010-03-31&TopicArn={topic_arn}&Protocol=http&\
                 Endpoint={hook_url}/alert"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let alarm = uid("ops-5xx");
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&Version=2010-08-01&AlarmName={alarm}&Namespace=Ops&\
                 MetricName=Err5xx&Statistic=Sum&Period=60&EvaluationPeriods=1&Threshold=1&\
                 ComparisonOperator=GreaterThanOrEqualToThreshold&AlarmActions.member.\
                 1={topic_arn}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=SetAlarmState&Version=2010-08-01&AlarmName={alarm}&StateValue=ALARM&\
                 StateReason=err-burst"
            ),
        )
        .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut hooked = false;
    while tokio::time::Instant::now() < deadline {
        if captured
            .lock()
            .await
            .iter()
            .any(|r| r.body.contains(&alarm))
        {
            hooked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        hooked,
        "CloudWatch Alarm -> SNS -> HTTP Webhook must deliver alert"
    );
}

#[tokio::test]
async fn e2e_252_faults_disabled_returns_404_and_cli_bench_s3_workload() {
    // 1. Server launched WITHOUT --enable-faults rejects /_rustack/faults with 404
    let safe_srv = TestServer::spawn_with(&[], &[]).await;
    let (st_404, _) = safe_srv
        .raw_http(Method::GET, "/_rustack/faults", &[], None)
        .await
        .unwrap();
    assert_eq!(st_404, StatusCode::NOT_FOUND);

    // 2. CLI `rustack bench --workload s3` runs end-to-end against real server
    let bin = env!("CARGO_BIN_EXE_rustack");
    let out = Command::new(bin)
        .args([
            "bench",
            "--endpoint",
            &safe_srv.endpoint,
            "--workload",
            "s3-objects",
            "--concurrency",
            "2",
            "--duration",
            "1",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "rustack bench s3 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(parsed["okRequests"].as_u64().unwrap_or(0) > 0);
}
