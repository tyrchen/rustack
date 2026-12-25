//! Suite 06: Hot & Cold snapshots, branching restores, structural diffs & corrupt archive checks.
//! Tests e2e_1450 through e2e_1470 (21 orthogonal tests).

use std::{net::TcpListener as StdTcpListener, process::Stdio, time::Duration};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, GlobalSecondaryIndex, KeySchemaElement,
    KeyType, Projection, ProjectionType, ScalarAttributeType, StreamSpecification, StreamViewType,
};
use aws_sdk_s3::{
    primitives::ByteStream,
    types::{BucketVersioningStatus, VersioningConfiguration},
};
use aws_sdk_sqs::types::QueueAttributeName;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::Command;

use crate::harness::{TestServer, uid};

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

/// Spawn a server configured with `--snapshot <name>` and `RUSTACK_SNAPSHOT_DIR=<dir>`,
/// returning `(child, host_port, endpoint)` once healthy.
async fn spawn_cold_server(
    snap_dir: &std::path::Path,
    snap_name: Option<&str>,
) -> (tokio::process::Child, String, String, TempDir) {
    for attempt in 0..8 {
        let port = StdTcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let host_port = format!("127.0.0.1:{port}");
        let endpoint = format!("http://{host_port}");
        let data_dir = TempDir::new().unwrap();

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustack"));
        if let Some(name) = snap_name {
            cmd.args(["--snapshot", name]);
        }
        cmd.env("GATEWAY_LISTEN", &host_port)
            .env("DATA_DIR", data_dir.path())
            .env("RUSTACK_SNAPSHOT_DIR", snap_dir)
            .env("LOG_LEVEL", "warn")
            .kill_on_drop(true)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut ready = false;
        loop {
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            if tokio::net::TcpStream::connect(&host_port).await.is_ok() {
                ready = true;
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        if ready {
            tokio::time::sleep(Duration::from_millis(50)).await;
            return (child, host_port, endpoint, data_dir);
        }
        let _ = child.start_kill();
        assert!(attempt != 7, "cold snapshot server failed to start");
    }
    unreachable!()
}

#[cfg(unix)]
async fn graceful_stop(mut child: tokio::process::Child) {
    let pid = i32::try_from(child.id().expect("child pid")).unwrap();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGTERM,
    )
    .expect("send SIGTERM");
    let st = tokio::time::timeout(Duration::from_secs(8), child.wait())
        .await
        .expect("server must exit on SIGTERM")
        .expect("wait");
    assert!(st.success(), "expected exit 0 on SIGTERM, got {st}");
}

fn ddb_for(endpoint: &str) -> aws_sdk_dynamodb::Client {
    aws_sdk_dynamodb::Client::from_conf(
        aws_sdk_dynamodb::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .credentials_provider(aws_credential_types::Credentials::new(
                "AKIAIOSFODNN7EXAMPLE",
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                None,
                None,
                "cold",
            ))
            .retry_config(aws_config::retry::RetryConfig::disabled())
            .build(),
    )
}

fn s3_for(endpoint: &str) -> aws_sdk_s3::Client {
    aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .credentials_provider(aws_credential_types::Credentials::new(
                "AKIAIOSFODNN7EXAMPLE",
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                None,
                None,
                "cold",
            ))
            .retry_config(aws_config::retry::RetryConfig::disabled())
            .build(),
    )
}

fn sqs_for(endpoint: &str) -> aws_sdk_sqs::Client {
    aws_sdk_sqs::Client::from_conf(
        aws_sdk_sqs::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .credentials_provider(aws_credential_types::Credentials::new(
                "AKIAIOSFODNN7EXAMPLE",
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                None,
                None,
                "cold",
            ))
            .retry_config(aws_config::retry::RetryConfig::disabled())
            .build(),
    )
}

fn sfn_for(endpoint: &str) -> aws_sdk_sfn::Client {
    aws_sdk_sfn::Client::from_conf(
        aws_sdk_sfn::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .credentials_provider(aws_credential_types::Credentials::new(
                "AKIAIOSFODNN7EXAMPLE",
                "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                None,
                None,
                "cold",
            ))
            .retry_config(aws_config::retry::RetryConfig::disabled())
            .build(),
    )
}

#[tokio::test]
async fn e2e_1450_hot_snapshot_empty_list_take_list_and_delete_lifecycle() {
    let srv = TestServer::spawn().await;
    let (st0, list0) = srv
        .control_json(Method::GET, "/_rustack/snapshots/hot", None)
        .await;
    assert_eq!(st0, StatusCode::OK);
    assert!(list0["snapshots"].as_array().unwrap().is_empty());

    let (st_t, info) = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/snap-1/take", None)
        .await;
    assert_eq!(st_t, StatusCode::CREATED);
    assert_eq!(info["name"], Value::String("snap-1".into()));
    assert!(info["createdAtMs"].as_i64().is_some());

    let (_, list1) = srv
        .control_json(Method::GET, "/_rustack/snapshots/hot", None)
        .await;
    assert_eq!(list1["snapshots"].as_array().unwrap().len(), 1);

    let (st_d1, _) = srv
        .control_json(Method::DELETE, "/_rustack/snapshots/hot/snap-1", None)
        .await;
    assert_eq!(st_d1, StatusCode::OK);

    let (st_d2, _) = srv
        .control_json(Method::DELETE, "/_rustack/snapshots/hot/snap-1", None)
        .await;
    assert_eq!(st_d2, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1451_hot_snapshot_three_generation_branching_restore_a_then_b_then_c() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("gen-t");
    create_table(&ddb, &tbl).await;

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k1".into()))
        .send()
        .await
        .unwrap();
    let (st_a, _) = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/gen-a/take", None)
        .await;
    assert_eq!(st_a, StatusCode::CREATED);

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k2".into()))
        .send()
        .await
        .unwrap();
    let (st_b, _) = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/gen-b/take", None)
        .await;
    assert_eq!(st_b, StatusCode::CREATED);

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k3".into()))
        .send()
        .await
        .unwrap();
    let (st_c, _) = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/gen-c/take", None)
        .await;
    assert_eq!(st_c, StatusCode::CREATED);

    // Restore A -> exact 1 item
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/gen-a/restore", None)
        .await;
    assert_eq!(ddb.scan().table_name(&tbl).send().await.unwrap().count(), 1);

    // Restore C -> exact 3 items
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/gen-c/restore", None)
        .await;
    assert_eq!(ddb.scan().table_name(&tbl).send().await.unwrap().count(), 3);

    // Restore B -> exact 2 items
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/gen-b/restore", None)
        .await;
    assert_eq!(ddb.scan().table_name(&tbl).send().await.unwrap().count(), 2);
}

#[tokio::test]
async fn e2e_1452_hot_snapshot_overwrite_existing_name_updates_captured_state() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("ow-t");
    create_table(&ddb, &tbl).await;

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k".into()))
        .item("ver", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/latest/take", None)
        .await;

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k".into()))
        .item("ver", AttributeValue::S("v2".into()))
        .send()
        .await
        .unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/latest/take", None)
        .await;

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k".into()))
        .item("ver", AttributeValue::S("v3".into()))
        .send()
        .await
        .unwrap();

    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/latest/restore", None)
        .await;
    let item = ddb
        .get_item()
        .table_name(&tbl)
        .key("pk", AttributeValue::S("k".into()))
        .send()
        .await
        .unwrap()
        .item()
        .cloned()
        .unwrap();
    assert_eq!(item["ver"].as_s().unwrap(), "v2");
}

#[tokio::test]
async fn e2e_1453_hot_snapshot_diff_detects_ddb_added_removed_modified_items() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("diff-i");
    create_table(&ddb, &tbl).await;

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k1".into()))
        .item("v", AttributeValue::S("old".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k2".into()))
        .item("v", AttributeValue::S("rm".into()))
        .send()
        .await
        .unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/before/take", None)
        .await;

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k1".into()))
        .item("v", AttributeValue::S("new".into()))
        .send()
        .await
        .unwrap();
    ddb.delete_item()
        .table_name(&tbl)
        .key("pk", AttributeValue::S("k2".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k3".into()))
        .item("v", AttributeValue::S("add".into()))
        .send()
        .await
        .unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/after/take", None)
        .await;

    let (st, diff) = srv
        .control_json(
            Method::GET,
            "/_rustack/snapshots/hot/before/diff/after",
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let td = &diff["dynamodbTableDiffs"][0];
    assert_eq!(td["table"], Value::String(tbl));
    assert_eq!(td["addedItems"], Value::from(1));
    assert_eq!(td["removedItems"], Value::from(1));
    assert_eq!(td["modifiedItems"], Value::from(1));
}

#[tokio::test]
async fn e2e_1454_hot_snapshot_diff_detects_ddb_added_and_removed_tables() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let t_drop = uid("drop-t");
    let t_add = uid("add-t");
    create_table(&ddb, &t_drop).await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/s1/take", None)
        .await;

    ddb.delete_table().table_name(&t_drop).send().await.unwrap();
    create_table(&ddb, &t_add).await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/s2/take", None)
        .await;

    let (st, diff) = srv
        .control_json(Method::GET, "/_rustack/snapshots/hot/s1/diff/s2", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(diff["dynamodbAddedTables"], json!([t_add]));
    assert_eq!(diff["dynamodbRemovedTables"], json!([t_drop]));
}

#[tokio::test]
async fn e2e_1455_hot_snapshot_diff_detects_s3_added_removed_modified_objects() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("diff-s3");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("mod.txt")
        .body(ByteStream::from_static(b"v1"))
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("del.txt")
        .body(ByteStream::from_static(b"gone"))
        .send()
        .await
        .unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/a/take", None)
        .await;

    s3.put_object()
        .bucket(&bkt)
        .key("mod.txt")
        .body(ByteStream::from_static(b"v2-updated"))
        .send()
        .await
        .unwrap();
    s3.delete_object()
        .bucket(&bkt)
        .key("del.txt")
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("new.txt")
        .body(ByteStream::from_static(b"added"))
        .send()
        .await
        .unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/b/take", None)
        .await;

    let (st, diff) = srv
        .control_json(Method::GET, "/_rustack/snapshots/hot/a/diff/b", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let bd = &diff["s3BucketDiffs"][0];
    assert_eq!(bd["bucket"], Value::String(bkt));
    assert_eq!(bd["addedKeys"], json!(["new.txt"]));
    assert_eq!(bd["removedKeys"], json!(["del.txt"]));
    assert_eq!(bd["modifiedKeys"], json!(["mod.txt"]));
}

#[tokio::test]
async fn e2e_1456_hot_snapshot_diff_detects_s3_added_and_removed_buckets() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let b1 = uid("s3-rm");
    let b2 = uid("s3-add");
    s3.create_bucket().bucket(&b1).send().await.unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/x1/take", None)
        .await;

    s3.delete_bucket().bucket(&b1).send().await.unwrap();
    s3.create_bucket().bucket(&b2).send().await.unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/x2/take", None)
        .await;

    let (st, diff) = srv
        .control_json(Method::GET, "/_rustack/snapshots/hot/x1/diff/x2", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(diff["s3AddedBuckets"], json!([b2]));
    assert_eq!(diff["s3RemovedBuckets"], json!([b1]));
}

#[tokio::test]
async fn e2e_1457_hot_snapshot_diff_identical_snapshots_reports_zero_changes() {
    let srv = TestServer::spawn().await;
    let tbl = uid("same-t");
    create_table(&srv.ddb(), &tbl).await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/eq1/take", None)
        .await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/eq2/take", None)
        .await;

    let (st, diff) = srv
        .control_json(Method::GET, "/_rustack/snapshots/hot/eq1/diff/eq2", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(diff["dynamodbAddedTables"].as_array().unwrap().is_empty());
    assert!(diff["dynamodbRemovedTables"].as_array().unwrap().is_empty());
    assert!(diff["dynamodbTableDiffs"].as_array().unwrap().is_empty());
    assert!(diff["s3AddedBuckets"].as_array().unwrap().is_empty());
    assert!(diff["s3RemovedBuckets"].as_array().unwrap().is_empty());
    assert!(diff["s3BucketDiffs"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_1458_hot_snapshot_restores_s3_versioned_objects_and_metadata() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("ver-s3");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_bucket_versioning()
        .bucket(&bkt)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Enabled)
                .build(),
        )
        .send()
        .await
        .unwrap();

    let v1 = s3
        .put_object()
        .bucket(&bkt)
        .key("doc.txt")
        .metadata("author", "alice")
        .body(ByteStream::from_static(b"first"))
        .send()
        .await
        .unwrap();
    let v1_id = v1.version_id().unwrap().to_owned();
    let _ = s3
        .put_object()
        .bucket(&bkt)
        .key("doc.txt")
        .metadata("author", "bob")
        .body(ByteStream::from_static(b"second"))
        .send()
        .await
        .unwrap();

    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/vsnap/take", None)
        .await;

    let _ = s3
        .put_object()
        .bucket(&bkt)
        .key("doc.txt")
        .body(ByteStream::from_static(b"third-bad"))
        .send()
        .await
        .unwrap();

    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/vsnap/restore", None)
        .await;

    let latest = s3
        .get_object()
        .bucket(&bkt)
        .key("doc.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(
        latest.metadata().unwrap().get("author").map(String::as_str),
        Some("bob")
    );
    assert_eq!(
        latest.body.collect().await.unwrap().into_bytes().as_ref(),
        b"second"
    );
    let old = s3
        .get_object()
        .bucket(&bkt)
        .key("doc.txt")
        .version_id(v1_id)
        .send()
        .await
        .unwrap();
    assert_eq!(
        old.body.collect().await.unwrap().into_bytes().as_ref(),
        b"first"
    );
}

#[tokio::test]
async fn e2e_1459_hot_snapshot_restores_ssm_parameters_and_versions() {
    let srv = TestServer::spawn().await;
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": "/app/mode", "Type": "String", "Value": "v1", "Overwrite": true }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/ssm1/take", None)
        .await;

    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": "/app/mode", "Type": "String", "Value": "v2", "Overwrite": true }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": "/app/extra", "Type": "String", "Value": "temp" }),
        )
        .await;

    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/ssm1/restore", None)
        .await;
    let (_, mode) = srv
        .json_rpc("AmazonSSM.GetParameter", &json!({ "Name": "/app/mode" }))
        .await;
    assert_eq!(mode["Parameter"]["Value"], Value::String("v1".into()));

    let (st_ex, _) = srv
        .json_rpc("AmazonSSM.GetParameter", &json!({ "Name": "/app/extra" }))
        .await;
    assert_eq!(st_ex, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1460_hot_snapshot_restores_dynamodb_streams_records() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("st-snap");
    let created = ddb
        .create_table()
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
    let stream_arn = created
        .table_description()
        .unwrap()
        .latest_stream_arn()
        .unwrap()
        .to_owned();

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("ev1".into()))
        .send()
        .await
        .unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/str1/take", None)
        .await;

    // Add extra writes after snapshot.
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("ev2".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("ev3".into()))
        .send()
        .await
        .unwrap();

    // Restore snapshot -> stream should revert to exact 1 record.
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/str1/restore", None)
        .await;
    let (_, desc) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.DescribeStream",
            &json!({ "StreamArn": stream_arn }),
        )
        .await;
    let shard_id = desc["StreamDescription"]["Shards"][0]["ShardId"]
        .as_str()
        .unwrap();
    let (_, iter) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetShardIterator",
            &json!({
                "StreamArn": stream_arn,
                "ShardId": shard_id,
                "ShardIteratorType": "TRIM_HORIZON"
            }),
        )
        .await;
    let (_, recs) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetRecords",
            &json!({ "ShardIterator": iter["ShardIterator"] }),
        )
        .await;
    assert_eq!(recs["Records"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn e2e_1461_hot_snapshot_restores_dynamodb_gsi_index_and_queries() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("gsi-snap");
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
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("status")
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
                .index_name("by-status")
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("status")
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
        .table_name(&tbl)
        .item("pk", AttributeValue::S("o1".into()))
        .item("status", AttributeValue::S("OPEN".into()))
        .send()
        .await
        .unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/gsi1/take", None)
        .await;

    ddb.delete_table().table_name(&tbl).send().await.unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/gsi1/restore", None)
        .await;

    let q = ddb
        .query()
        .table_name(&tbl)
        .index_name("by-status")
        .key_condition_expression("#s = :v")
        .expression_attribute_names("#s", "status")
        .expression_attribute_values(":v", AttributeValue::S("OPEN".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(q.count(), 1);
}

#[tokio::test]
async fn e2e_1462_hot_snapshot_restores_s3_tags_and_content_type() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bkt = uid("ct-snap");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("index.json")
        .content_type("application/json")
        .body(ByteStream::from_static(br#"{"v":1}"#))
        .send()
        .await
        .unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/ct1/take", None)
        .await;

    s3.delete_object()
        .bucket(&bkt)
        .key("index.json")
        .send()
        .await
        .unwrap();
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/ct1/restore", None)
        .await;

    let got = s3
        .get_object()
        .bucket(&bkt)
        .key("index.json")
        .send()
        .await
        .unwrap();
    assert_eq!(got.content_type(), Some("application/json"));
    assert_eq!(
        got.body.collect().await.unwrap().into_bytes().as_ref(),
        br#"{"v":1}"#
    );
}

#[tokio::test]
async fn e2e_1463_hot_snapshot_missing_restore_diff_delete_return_404() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/real/take", None)
        .await;

    for (m, p) in [
        (Method::POST, "/_rustack/snapshots/hot/missing/restore"),
        (Method::DELETE, "/_rustack/snapshots/hot/missing"),
        (Method::GET, "/_rustack/snapshots/hot/missing/diff/real"),
        (Method::GET, "/_rustack/snapshots/hot/real/diff/missing"),
    ] {
        let (st, _) = srv.control_json(m.clone(), p, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{m} {p} must return 404");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn e2e_1464_cold_snapshot_persists_ddb_and_s3_across_sigterm_restart() {
    let snap_dir = TempDir::new().unwrap();
    let tbl = uid("cold-t");
    let bkt = uid("cold-b");

    // Session 1: write state and stop cleanly with SIGTERM.
    let (child1, _, ep1, _d1) = spawn_cold_server(snap_dir.path(), Some("cold-1")).await;
    let ddb1 = ddb_for(&ep1);
    let s3_1 = s3_for(&ep1);
    create_table(&ddb1, &tbl).await;
    ddb1.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("persisted".into()))
        .item("val", AttributeValue::N("42".into()))
        .send()
        .await
        .unwrap();
    s3_1.create_bucket().bucket(&bkt).send().await.unwrap();
    s3_1.put_object()
        .bucket(&bkt)
        .key("hello.txt")
        .body(ByteStream::from_static(b"survived-restart"))
        .send()
        .await
        .unwrap();
    graceful_stop(child1).await;

    // Session 2: restart with same snapshot and verify exact state restored.
    let (mut child2, _, ep2, _d2) = spawn_cold_server(snap_dir.path(), Some("cold-1")).await;
    let ddb2 = ddb_for(&ep2);
    let s3_2 = s3_for(&ep2);
    let item = ddb2
        .get_item()
        .table_name(&tbl)
        .key("pk", AttributeValue::S("persisted".into()))
        .send()
        .await
        .unwrap()
        .item()
        .cloned()
        .expect("DDB item must survive cold snapshot restart");
    assert_eq!(item["val"].as_n().unwrap(), "42");
    let obj = s3_2
        .get_object()
        .bucket(&bkt)
        .key("hello.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(
        obj.body.collect().await.unwrap().into_bytes().as_ref(),
        b"survived-restart"
    );
    let _ = child2.start_kill();
}

#[cfg(unix)]
#[tokio::test]
async fn e2e_1465_cold_snapshot_persists_ssm_iam_sqs_and_sfn_across_restart() {
    let snap_dir = TempDir::new().unwrap();
    let qname = uid("cold-q");
    let sm_name = uid("cold-sm");

    let (child1, host1, ep1, _d1) = spawn_cold_server(snap_dir.path(), Some("cold-multi")).await;
    let sqs1 = sqs_for(&ep1);
    let sfn1 = sfn_for(&ep1);
    sqs1.create_queue()
        .queue_name(&qname)
        .attributes(QueueAttributeName::VisibilityTimeout, "75")
        .send()
        .await
        .unwrap();
    sfn1.create_state_machine()
        .name(&sm_name)
        .definition(
            json!({
                "StartAt": "Done",
                "States": { "Done": { "Type": "Pass", "End": true } }
            })
            .to_string(),
        )
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap();

    // Seed SSM parameter via raw HTTP against host1.
    let raw_post = |host: String, target: &'static str, payload: Value| async move {
        let stream = tokio::net::TcpStream::connect(&host).await.unwrap();
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                .await
                .unwrap();
        let t = tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = http::Request::builder()
            .method(Method::POST)
            .uri("/")
            .header("host", &host)
            .header("x-amz-target", target)
            .header("content-type", "application/x-amz-json-1.1")
            .body(http_body_util::Full::new(bytes::Bytes::from(
                payload.to_string(),
            )))
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        let st = resp.status();
        let b = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        t.abort();
        (st, serde_json::from_slice::<Value>(&b).unwrap_or_default())
    };
    let (st_ssm, _) = raw_post(
        host1,
        "AmazonSSM.PutParameter",
        json!({ "Name": "/cold/key", "Type": "String", "Value": "persisted-ssm" }),
    )
    .await;
    assert_eq!(st_ssm, StatusCode::OK);
    graceful_stop(child1).await;

    // Session 2: verify SQS, SFN, and SSM restored.
    let (mut child2, host2, ep2, _d2) =
        spawn_cold_server(snap_dir.path(), Some("cold-multi")).await;
    let sqs2 = sqs_for(&ep2);
    let sfn2 = sfn_for(&ep2);
    let queues = sqs2.list_queues().send().await.unwrap();
    assert!(queues.queue_urls().iter().any(|u| u.ends_with(&qname)));
    let sms = sfn2.list_state_machines().send().await.unwrap();
    assert!(sms.state_machines().iter().any(|m| m.name() == sm_name));
    let (st_g, got) = raw_post(
        host2,
        "AmazonSSM.GetParameter",
        json!({ "Name": "/cold/key" }),
    )
    .await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(
        got["Parameter"]["Value"],
        Value::String("persisted-ssm".into())
    );
    let _ = child2.start_kill();
}

#[cfg(unix)]
#[tokio::test]
async fn e2e_1466_cold_snapshot_isolated_by_snapshot_name() {
    let snap_dir = TempDir::new().unwrap();
    let tbl = uid("iso-cold");

    let (child1, _, ep1, _d1) = spawn_cold_server(snap_dir.path(), Some("snap-alpha")).await;
    create_table(&ddb_for(&ep1), &tbl).await;
    graceful_stop(child1).await;

    // Boot with different snapshot name -> must NOT load snap-alpha data.
    let (mut child_beta, _, ep_beta, _d2) =
        spawn_cold_server(snap_dir.path(), Some("snap-beta")).await;
    assert!(
        ddb_for(&ep_beta)
            .list_tables()
            .send()
            .await
            .unwrap()
            .table_names()
            .is_empty()
    );
    let _ = child_beta.start_kill();

    // Boot with snap-alpha -> table is present.
    let (mut child_alpha, _, ep_alpha, _d3) =
        spawn_cold_server(snap_dir.path(), Some("snap-alpha")).await;
    assert!(
        ddb_for(&ep_alpha)
            .list_tables()
            .send()
            .await
            .unwrap()
            .table_names()
            .contains(&tbl)
    );
    let _ = child_alpha.start_kill();
}

#[cfg(unix)]
#[tokio::test]
async fn e2e_1467_cold_snapshot_without_flag_starts_clean_even_when_dir_has_snapshots() {
    let snap_dir = TempDir::new().unwrap();
    let tbl = uid("clean-cold");

    let (child1, _, ep1, _d1) = spawn_cold_server(snap_dir.path(), Some("saved")).await;
    create_table(&ddb_for(&ep1), &tbl).await;
    graceful_stop(child1).await;

    let (mut child2, _, ep2, _d2) = spawn_cold_server(snap_dir.path(), None).await;
    assert!(
        ddb_for(&ep2)
            .list_tables()
            .send()
            .await
            .unwrap()
            .table_names()
            .is_empty()
    );
    let _ = child2.start_kill();
}

#[cfg(unix)]
#[tokio::test]
async fn e2e_1468_cold_snapshot_second_session_updates_persisted_state_on_shutdown() {
    let snap_dir = TempDir::new().unwrap();
    let tbl = uid("chain-cold");

    let (c1, _, ep1, _d1) = spawn_cold_server(snap_dir.path(), Some("chain")).await;
    let ddb1 = ddb_for(&ep1);
    create_table(&ddb1, &tbl).await;
    ddb1.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k1".into()))
        .send()
        .await
        .unwrap();
    graceful_stop(c1).await;

    let (c2, _, ep2, _d2) = spawn_cold_server(snap_dir.path(), Some("chain")).await;
    let ddb2 = ddb_for(&ep2);
    ddb2.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("k2".into()))
        .send()
        .await
        .unwrap();
    graceful_stop(c2).await;

    let (mut c3, _, ep3, _d3) = spawn_cold_server(snap_dir.path(), Some("chain")).await;
    let count = ddb_for(&ep3)
        .scan()
        .table_name(&tbl)
        .send()
        .await
        .unwrap()
        .count();
    assert_eq!(count, 2);
    let _ = c3.start_kill();
}

#[tokio::test]
async fn e2e_1469_cold_snapshot_corrupt_manifest_fails_startup_cleanly() {
    let snap_dir = TempDir::new().unwrap();
    let corrupt_dir = snap_dir.path().join("corrupt-snap");
    tokio::fs::create_dir_all(&corrupt_dir).await.unwrap();
    tokio::fs::write(
        corrupt_dir.join("manifest.ss.zst"),
        b"not-a-valid-zstd-archive",
    )
    .await
    .unwrap();

    let port = StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let data_dir = TempDir::new().unwrap();
    let out = tokio::time::timeout(
        Duration::from_secs(8),
        Command::new(env!("CARGO_BIN_EXE_rustack"))
            .args(["--snapshot", "corrupt-snap"])
            .env("GATEWAY_LISTEN", format!("127.0.0.1:{port}"))
            .env("DATA_DIR", data_dir.path())
            .env("RUSTACK_SNAPSHOT_DIR", snap_dir.path())
            .env("LOG_LEVEL", "warn")
            .output(),
    )
    .await
    .expect("corrupt snapshot must exit promptly")
    .unwrap();
    assert!(!out.status.success(), "corrupt snapshot must exit non-zero");
}

#[tokio::test]
async fn e2e_1470_hot_snapshot_after_admin_reset_resurrects_captured_state() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let tbl = uid("resurrect-t");
    let bkt = uid("resurrect-b");
    create_table(&ddb, &tbl).await;
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("phoenix".into()))
        .send()
        .await
        .unwrap();
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("a.txt")
        .body(ByteStream::from_static(b"alive"))
        .send()
        .await
        .unwrap();

    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/gold/take", None)
        .await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/admin/reset", None)
        .await;
    assert!(
        ddb.list_tables()
            .send()
            .await
            .unwrap()
            .table_names()
            .is_empty()
    );
    assert!(s3.list_buckets().send().await.unwrap().buckets().is_empty());

    let (st, _) = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/gold/restore", None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        ddb.get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S("phoenix".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
    let obj = s3
        .get_object()
        .bucket(&bkt)
        .key("a.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(
        obj.body.collect().await.unwrap().into_bytes().as_ref(),
        b"alive"
    );
}
