//! Suite 04: Kinesis Consumers, Retention Period Bounds, Encryption, Resource
//! Policies, Tags, Limits & Deletion Semantics (21 tests: e2e_988..e2e_1008).

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use http::StatusCode;
use serde_json::{Map, Value, json};

use crate::harness::{TestServer, uid};

async fn create_stream(srv: &TestServer, name: &str, shards: i32) -> String {
    let (st, body) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": name, "ShardCount": shards }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateStream failed: {body}");
    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": name }),
        )
        .await;
    desc["StreamDescriptionSummary"]["StreamARN"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn e2e_988_kinesis_register_and_describe_stream_consumer_by_arn_and_name() {
    let srv = TestServer::spawn().await;
    let name = uid("k-efo");
    let arn = create_stream(&srv, &name, 1).await;

    let (st, reg) = srv
        .json_rpc(
            "Kinesis_20131202.RegisterStreamConsumer",
            &json!({ "StreamARN": arn, "ConsumerName": "analytics-c1" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "RegisterStreamConsumer failed: {reg}");
    let c_arn = reg["Consumer"]["ConsumerARN"].as_str().unwrap().to_owned();
    assert_eq!(reg["Consumer"]["ConsumerName"], "analytics-c1");
    assert_eq!(reg["Consumer"]["ConsumerStatus"], "ACTIVE");

    let (st1, d1) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamConsumer",
            &json!({ "ConsumerARN": c_arn }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(d1["ConsumerDescription"]["StreamARN"], arn);
    assert_eq!(d1["ConsumerDescription"]["ConsumerName"], "analytics-c1");

    let (st2, d2) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamConsumer",
            &json!({ "StreamARN": arn, "ConsumerName": "analytics-c1" }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(d2["ConsumerDescription"]["ConsumerARN"], c_arn);
}

#[tokio::test]
async fn e2e_989_kinesis_register_duplicate_consumer_conflict_and_missing_stream() {
    let srv = TestServer::spawn().await;
    let name = uid("k-efo-err");
    let arn = create_stream(&srv, &name, 1).await;

    let (st1, _) = srv
        .json_rpc(
            "Kinesis_20131202.RegisterStreamConsumer",
            &json!({ "StreamARN": arn, "ConsumerName": "dup-c" }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st_dup, body_dup) = srv
        .json_rpc(
            "Kinesis_20131202.RegisterStreamConsumer",
            &json!({ "StreamARN": arn, "ConsumerName": "dup-c" }),
        )
        .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST);
    assert!(
        body_dup["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceInUseException")
    );

    let (st_miss, body_miss) = srv
        .json_rpc(
            "Kinesis_20131202.RegisterStreamConsumer",
            &json!({
                "StreamARN": "arn:aws:kinesis:us-east-1:000000000000:stream/missing-s",
                "ConsumerName": "c1"
            }),
        )
        .await;
    assert_eq!(st_miss, StatusCode::BAD_REQUEST);
    assert!(
        body_miss["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceNotFoundException")
    );
}

#[tokio::test]
async fn e2e_990_kinesis_list_stream_consumers_pagination_and_summary_count() {
    let srv = TestServer::spawn().await;
    let name = uid("k-efo-ls");
    let arn = create_stream(&srv, &name, 1).await;

    for cname in ["c-alpha", "c-beta", "c-gamma"] {
        let (st, _) = srv
            .json_rpc(
                "Kinesis_20131202.RegisterStreamConsumer",
                &json!({ "StreamARN": arn, "ConsumerName": cname }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    let (_, sum) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": name }),
        )
        .await;
    assert_eq!(sum["StreamDescriptionSummary"]["ConsumerCount"], 3);

    let (st1, p1) = srv
        .json_rpc(
            "Kinesis_20131202.ListStreamConsumers",
            &json!({ "StreamARN": arn, "MaxResults": 2 }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(p1["Consumers"].as_array().unwrap().len(), 2);
    assert!(p1["NextToken"].is_string());

    let (st2, p2) = srv
        .json_rpc(
            "Kinesis_20131202.ListStreamConsumers",
            &json!({ "StreamARN": arn, "MaxResults": 10 }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(p2["Consumers"].as_array().unwrap().len(), 3);
    assert!(p2["NextToken"].is_null());
}

#[tokio::test]
async fn e2e_991_kinesis_deregister_consumer_by_arn_and_by_name_and_404() {
    let srv = TestServer::spawn().await;
    let name = uid("k-efo-del");
    let arn = create_stream(&srv, &name, 1).await;

    let (_, r1) = srv
        .json_rpc(
            "Kinesis_20131202.RegisterStreamConsumer",
            &json!({ "StreamARN": arn, "ConsumerName": "c1" }),
        )
        .await;
    let c1_arn = r1["Consumer"]["ConsumerARN"].as_str().unwrap().to_owned();
    let _ = srv
        .json_rpc(
            "Kinesis_20131202.RegisterStreamConsumer",
            &json!({ "StreamARN": arn, "ConsumerName": "c2" }),
        )
        .await;

    let (st1, _) = srv
        .json_rpc(
            "Kinesis_20131202.DeregisterStreamConsumer",
            &json!({ "ConsumerARN": c1_arn }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st2, _) = srv
        .json_rpc(
            "Kinesis_20131202.DeregisterStreamConsumer",
            &json!({ "StreamARN": arn, "ConsumerName": "c2" }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (st_gone, body) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamConsumer",
            &json!({ "ConsumerARN": c1_arn }),
        )
        .await;
    assert_eq!(st_gone, StatusCode::BAD_REQUEST);
    assert!(
        body["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceNotFoundException")
    );

    let (_, sum) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": name }),
        )
        .await;
    assert_eq!(sum["StreamDescriptionSummary"]["ConsumerCount"], 0);
}

#[tokio::test]
async fn e2e_992_kinesis_subscribe_to_shard_returns_not_implemented() {
    let srv = TestServer::spawn().await;
    let name = uid("k-sub");
    let arn = create_stream(&srv, &name, 1).await;
    let (_, r1) = srv
        .json_rpc(
            "Kinesis_20131202.RegisterStreamConsumer",
            &json!({ "StreamARN": arn, "ConsumerName": "sub-c" }),
        )
        .await;
    let c_arn = r1["Consumer"]["ConsumerARN"].as_str().unwrap();

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.SubscribeToShard",
            &json!({
                "ConsumerARN": c_arn,
                "ShardId": "shardId-000000000000",
                "StartingPosition": { "Type": "TRIM_HORIZON" }
            }),
        )
        .await;
    assert!(st.is_client_error() || st.is_server_error());
}

#[tokio::test]
async fn e2e_993_kinesis_increase_retention_period_valid_steps() {
    let srv = TestServer::spawn().await;
    let name = uid("k-ret-inc");
    let _ = create_stream(&srv, &name, 1).await;

    for hrs in [48, 168, 8760] {
        let (st, _) = srv
            .json_rpc(
                "Kinesis_20131202.IncreaseStreamRetentionPeriod",
                &json!({ "StreamName": name, "RetentionPeriodHours": hrs }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);

        let (_, desc) = srv
            .json_rpc(
                "Kinesis_20131202.DescribeStreamSummary",
                &json!({ "StreamName": name }),
            )
            .await;
        assert_eq!(
            desc["StreamDescriptionSummary"]["RetentionPeriodHours"],
            hrs
        );
    }
}

#[tokio::test]
async fn e2e_994_kinesis_increase_retention_invalid_below_current_or_above_8760() {
    let srv = TestServer::spawn().await;
    let name = uid("k-ret-inc-err");
    let _ = create_stream(&srv, &name, 1).await;

    let (st_ok, _) = srv
        .json_rpc(
            "Kinesis_20131202.IncreaseStreamRetentionPeriod",
            &json!({ "StreamName": name, "RetentionPeriodHours": 48 }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);

    let (st_less, _) = srv
        .json_rpc(
            "Kinesis_20131202.IncreaseStreamRetentionPeriod",
            &json!({ "StreamName": name, "RetentionPeriodHours": 24 }),
        )
        .await;
    assert_eq!(st_less, StatusCode::BAD_REQUEST);

    let (st_over, _) = srv
        .json_rpc(
            "Kinesis_20131202.IncreaseStreamRetentionPeriod",
            &json!({ "StreamName": name, "RetentionPeriodHours": 8761 }),
        )
        .await;
    assert_eq!(st_over, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_995_kinesis_decrease_retention_period_valid_and_bounds() {
    let srv = TestServer::spawn().await;
    let name = uid("k-ret-dec");
    let _ = create_stream(&srv, &name, 1).await;

    let _ = srv
        .json_rpc(
            "Kinesis_20131202.IncreaseStreamRetentionPeriod",
            &json!({ "StreamName": name, "RetentionPeriodHours": 72 }),
        )
        .await;

    let (st1, _) = srv
        .json_rpc(
            "Kinesis_20131202.DecreaseStreamRetentionPeriod",
            &json!({ "StreamName": name, "RetentionPeriodHours": 48 }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    // Increasing via Decrease must fail.
    let (st_up, _) = srv
        .json_rpc(
            "Kinesis_20131202.DecreaseStreamRetentionPeriod",
            &json!({ "StreamName": name, "RetentionPeriodHours": 72 }),
        )
        .await;
    assert_eq!(st_up, StatusCode::BAD_REQUEST);

    // Below 24h minimum must fail.
    let (st_low, _) = srv
        .json_rpc(
            "Kinesis_20131202.DecreaseStreamRetentionPeriod",
            &json!({ "StreamName": name, "RetentionPeriodHours": 23 }),
        )
        .await;
    assert_eq!(st_low, StatusCode::BAD_REQUEST);

    // Decreasing to exact 24h succeeds.
    let (st_min, _) = srv
        .json_rpc(
            "Kinesis_20131202.DecreaseStreamRetentionPeriod",
            &json!({ "StreamName": name, "RetentionPeriodHours": 24 }),
        )
        .await;
    assert_eq!(st_min, StatusCode::OK);
}

#[tokio::test]
async fn e2e_996_kinesis_start_and_stop_stream_encryption_kms() {
    let srv = TestServer::spawn().await;
    let name = uid("k-enc");
    let _ = create_stream(&srv, &name, 1).await;

    let (st1, _) = srv
        .json_rpc(
            "Kinesis_20131202.StartStreamEncryption",
            &json!({
                "StreamName": name,
                "EncryptionType": "KMS",
                "KeyId": "alias/aws/kinesis"
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (_, d1) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": name }),
        )
        .await;
    assert_eq!(d1["StreamDescriptionSummary"]["EncryptionType"], "KMS");
    assert_eq!(d1["StreamDescriptionSummary"]["KeyId"], "alias/aws/kinesis");

    let (_, put) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": name,
                "Data": B64.encode("secret"),
                "PartitionKey": "p"
            }),
        )
        .await;
    assert_eq!(put["EncryptionType"], "KMS");

    let (st2, _) = srv
        .json_rpc(
            "Kinesis_20131202.StopStreamEncryption",
            &json!({
                "StreamName": name,
                "EncryptionType": "KMS",
                "KeyId": "alias/aws/kinesis"
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (_, d2) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": name }),
        )
        .await;
    assert_eq!(d2["StreamDescription"]["EncryptionType"], "NONE");
    assert!(d2["StreamDescription"]["KeyId"].is_null());
}

#[tokio::test]
async fn e2e_997_kinesis_encryption_on_missing_stream_404() {
    let srv = TestServer::spawn().await;
    let (st1, b1) = srv
        .json_rpc(
            "Kinesis_20131202.StartStreamEncryption",
            &json!({
                "StreamName": "no-such-stream",
                "EncryptionType": "KMS",
                "KeyId": "alias/aws/kinesis"
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);
    assert!(
        b1["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceNotFoundException")
    );

    let (st2, _) = srv
        .json_rpc(
            "Kinesis_20131202.StopStreamEncryption",
            &json!({
                "StreamName": "no-such-stream",
                "EncryptionType": "KMS",
                "KeyId": "alias/aws/kinesis"
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_998_kinesis_resource_policy_put_get_overwrite_delete() {
    let srv = TestServer::spawn().await;
    let name = uid("k-pol");
    let arn = create_stream(&srv, &name, 1).await;

    let pol1 = json!({
        "Version": "2012-10-17",
        "Statement": [{ "Effect": "Allow", "Principal": "*", "Action": "kinesis:GetRecords" }]
    })
    .to_string();
    let pol2 = json!({
        "Version": "2012-10-17",
        "Statement": [{ "Effect": "Deny", "Principal": "*", "Action": "kinesis:PutRecord" }]
    })
    .to_string();

    let (st1, _) = srv
        .json_rpc(
            "Kinesis_20131202.PutResourcePolicy",
            &json!({ "ResourceARN": arn, "Policy": pol1 }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (_, g1) = srv
        .json_rpc(
            "Kinesis_20131202.GetResourcePolicy",
            &json!({ "ResourceARN": arn }),
        )
        .await;
    assert_eq!(g1["Policy"].as_str(), Some(pol1.as_str()));

    let _ = srv
        .json_rpc(
            "Kinesis_20131202.PutResourcePolicy",
            &json!({ "ResourceARN": arn, "Policy": pol2 }),
        )
        .await;
    let (_, g2) = srv
        .json_rpc(
            "Kinesis_20131202.GetResourcePolicy",
            &json!({ "ResourceARN": arn }),
        )
        .await;
    assert_eq!(g2["Policy"].as_str(), Some(pol2.as_str()));

    let (st_del, _) = srv
        .json_rpc(
            "Kinesis_20131202.DeleteResourcePolicy",
            &json!({ "ResourceARN": arn }),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (_, g3) = srv
        .json_rpc(
            "Kinesis_20131202.GetResourcePolicy",
            &json!({ "ResourceARN": arn }),
        )
        .await;
    assert_eq!(g3["Policy"].as_str(), Some(""));
}

#[tokio::test]
async fn e2e_999_kinesis_resource_policy_missing_stream_404() {
    let srv = TestServer::spawn().await;
    let ghost = "arn:aws:kinesis:us-east-1:000000000000:stream/ghost-pol";
    let (st_p, _) = srv
        .json_rpc(
            "Kinesis_20131202.PutResourcePolicy",
            &json!({ "ResourceARN": ghost, "Policy": "{}" }),
        )
        .await;
    assert_eq!(st_p, StatusCode::BAD_REQUEST);

    let (st_g, _) = srv
        .json_rpc(
            "Kinesis_20131202.GetResourcePolicy",
            &json!({ "ResourceARN": ghost }),
        )
        .await;
    assert_eq!(st_g, StatusCode::BAD_REQUEST);

    let (st_d, _) = srv
        .json_rpc(
            "Kinesis_20131202.DeleteResourcePolicy",
            &json!({ "ResourceARN": ghost }),
        )
        .await;
    assert_eq!(st_d, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1000_kinesis_tags_create_with_initial_tags_and_add_overwrite() {
    let srv = TestServer::spawn().await;
    let name = uid("k-tag-init");
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({
                "StreamName": name,
                "ShardCount": 1,
                "Tags": { "env": "dev", "team": "data" }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st2, _) = srv
        .json_rpc(
            "Kinesis_20131202.AddTagsToStream",
            &json!({
                "StreamName": name,
                "Tags": { "env": "prod", "tier": "gold" }
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (_, listed) = srv
        .json_rpc(
            "Kinesis_20131202.ListTagsForStream",
            &json!({ "StreamName": name }),
        )
        .await;
    let tags = listed["Tags"].as_array().unwrap();
    assert_eq!(tags.len(), 3);
    assert_eq!(tags[0]["Key"], "env");
    assert_eq!(tags[0]["Value"], "prod");
    assert_eq!(tags[1]["Key"], "team");
    assert_eq!(tags[2]["Key"], "tier");
}

#[tokio::test]
async fn e2e_1001_kinesis_tags_pagination_limit_and_exclusive_start_key() {
    let srv = TestServer::spawn().await;
    let name = uid("k-tag-pg");
    let _ = create_stream(&srv, &name, 1).await;

    let _ = srv
        .json_rpc(
            "Kinesis_20131202.AddTagsToStream",
            &json!({
                "StreamName": name,
                "Tags": {
                    "t1": "v1", "t2": "v2", "t3": "v3", "t4": "v4", "t5": "v5"
                }
            }),
        )
        .await;

    let mut keys = Vec::new();
    let mut start: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut req = json!({ "StreamName": name, "Limit": 2 });
        if let Some(ref s) = start {
            req["ExclusiveStartTagKey"] = json!(s);
        }
        let (st, resp) = srv
            .json_rpc("Kinesis_20131202.ListTagsForStream", &req)
            .await;
        assert_eq!(st, StatusCode::OK);
        pages += 1;
        for t in resp["Tags"].as_array().unwrap() {
            keys.push(t["Key"].as_str().unwrap().to_owned());
        }
        if resp["HasMoreTags"].as_bool().unwrap_or(false) {
            start = keys.last().cloned();
        } else {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(keys, vec!["t1", "t2", "t3", "t4", "t5"]);
}

#[tokio::test]
async fn e2e_1002_kinesis_tags_remove_subset_and_exceed_50_limit_rejected() {
    let srv = TestServer::spawn().await;
    let name = uid("k-tag-50");
    let _ = create_stream(&srv, &name, 1).await;

    let _ = srv
        .json_rpc(
            "Kinesis_20131202.AddTagsToStream",
            &json!({ "StreamName": name, "Tags": { "a": "1", "b": "2", "c": "3" } }),
        )
        .await;
    let (st_rm, _) = srv
        .json_rpc(
            "Kinesis_20131202.RemoveTagsFromStream",
            &json!({ "StreamName": name, "TagKeys": ["b"] }),
        )
        .await;
    assert_eq!(st_rm, StatusCode::OK);

    let (_, listed) = srv
        .json_rpc(
            "Kinesis_20131202.ListTagsForStream",
            &json!({ "StreamName": name }),
        )
        .await;
    assert_eq!(listed["Tags"].as_array().unwrap().len(), 2);

    let mut too_many = Map::new();
    for i in 0..50 {
        too_many.insert(format!("k{i:02}"), Value::String("v".to_owned()));
    }
    let (st_lim, _) = srv
        .json_rpc(
            "Kinesis_20131202.AddTagsToStream",
            &json!({ "StreamName": name, "Tags": Value::Object(too_many) }),
        )
        .await;
    assert_eq!(st_lim, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1003_kinesis_describe_limits_reflects_open_shards_across_streams() {
    let srv = TestServer::spawn().await;

    let (st0, l0) = srv
        .json_rpc("Kinesis_20131202.DescribeLimits", &json!({}))
        .await;
    assert_eq!(st0, StatusCode::OK);
    assert!(l0["ShardLimit"].as_i64().unwrap() >= 100);
    let base = l0["OpenShardCount"].as_i64().unwrap();

    let s1 = uid("lim-a");
    let s2 = uid("lim-b");
    let _ = create_stream(&srv, &s1, 2).await;
    let _ = create_stream(&srv, &s2, 3).await;

    let (_, l1) = srv
        .json_rpc("Kinesis_20131202.DescribeLimits", &json!({}))
        .await;
    assert_eq!(l1["OpenShardCount"].as_i64().unwrap(), base + 5);

    let _ = srv
        .json_rpc(
            "Kinesis_20131202.DeleteStream",
            &json!({ "StreamName": s1 }),
        )
        .await;
    let (_, l2) = srv
        .json_rpc("Kinesis_20131202.DescribeLimits", &json!({}))
        .await;
    assert_eq!(l2["OpenShardCount"].as_i64().unwrap(), base + 3);
}

#[tokio::test]
async fn e2e_1004_kinesis_describe_stream_missing_stream_404() {
    let srv = TestServer::spawn().await;
    for (op, payload) in [
        (
            "Kinesis_20131202.DescribeStream",
            json!({ "StreamName": "missing" }),
        ),
        (
            "Kinesis_20131202.DescribeStreamSummary",
            json!({ "StreamName": "missing" }),
        ),
        (
            "Kinesis_20131202.ListShards",
            json!({ "StreamName": "missing" }),
        ),
        (
            "Kinesis_20131202.PutRecord",
            json!({ "StreamName": "missing", "Data": B64.encode("a"), "PartitionKey": "p" }),
        ),
        (
            "Kinesis_20131202.GetShardIterator",
            json!({
                "StreamName": "missing",
                "ShardId": "shardId-000000000000",
                "ShardIteratorType": "TRIM_HORIZON"
            }),
        ),
    ] {
        let (st, body) = srv.json_rpc(op, &payload).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{op}: {body}");
        assert!(
            body["__type"]
                .as_str()
                .unwrap_or("")
                .contains("ResourceNotFoundException"),
            "{op}: {body}"
        );
    }
}

#[tokio::test]
async fn e2e_1005_kinesis_delete_stream_by_name_and_by_arn() {
    let srv = TestServer::spawn().await;
    let s1 = uid("k-del-n");
    let s2 = uid("k-del-a");
    let _ = create_stream(&srv, &s1, 1).await;
    let arn2 = create_stream(&srv, &s2, 1).await;

    let (st1, _) = srv
        .json_rpc(
            "Kinesis_20131202.DeleteStream",
            &json!({ "StreamName": s1 }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st2, _) = srv
        .json_rpc(
            "Kinesis_20131202.DeleteStream",
            &json!({ "StreamARN": arn2 }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (_, listed) = srv
        .json_rpc("Kinesis_20131202.ListStreams", &json!({}))
        .await;
    assert!(listed["StreamNames"].as_array().is_none_or(Vec::is_empty));

    let (st_again, _) = srv
        .json_rpc(
            "Kinesis_20131202.DeleteStream",
            &json!({ "StreamName": s1 }),
        )
        .await;
    assert_eq!(st_again, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1006_kinesis_delete_stream_invalidates_existing_shard_iterator() {
    let srv = TestServer::spawn().await;
    let name = uid("k-del-it");
    let _ = create_stream(&srv, &name, 1).await;
    let _ = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({ "StreamName": name, "Data": B64.encode("hi"), "PartitionKey": "p" }),
        )
        .await;
    let (_, it) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": name,
                "ShardId": "shardId-000000000000",
                "ShardIteratorType": "TRIM_HORIZON"
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "Kinesis_20131202.DeleteStream",
            &json!({ "StreamName": name }),
        )
        .await;

    let (st, body) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": it["ShardIterator"] }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(
        body["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceNotFoundException")
    );
}

#[tokio::test]
async fn e2e_1007_kinesis_describe_stream_consumer_missing_params_validation() {
    let srv = TestServer::spawn().await;
    let name = uid("k-efo-val");
    let arn = create_stream(&srv, &name, 1).await;

    let (st1, _) = srv
        .json_rpc("Kinesis_20131202.DescribeStreamConsumer", &json!({}))
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    let (st2, _) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamConsumer",
            &json!({ "StreamARN": arn }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);

    let (st3, _) = srv
        .json_rpc("Kinesis_20131202.DeregisterStreamConsumer", &json!({}))
        .await;
    assert_eq!(st3, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1008_kinesis_closed_shard_rejects_merge_or_split_on_closed_shard() {
    let srv = TestServer::spawn().await;
    let name = uid("k-closed");
    let _ = create_stream(&srv, &name, 1).await;

    let mid = (u128::MAX / 2).to_string();
    let (st_sp, _) = srv
        .json_rpc(
            "Kinesis_20131202.SplitShard",
            &json!({
                "StreamName": name,
                "ShardToSplit": "shardId-000000000000",
                "NewStartingHashKey": mid
            }),
        )
        .await;
    assert_eq!(st_sp, StatusCode::OK);

    // Splitting the already-closed parent shard must fail.
    let (st_sp2, _) = srv
        .json_rpc(
            "Kinesis_20131202.SplitShard",
            &json!({
                "StreamName": name,
                "ShardToSplit": "shardId-000000000000",
                "NewStartingHashKey": mid
            }),
        )
        .await;
    assert_eq!(st_sp2, StatusCode::BAD_REQUEST);

    // Merging involving the closed parent shard must fail.
    let (st_mg, _) = srv
        .json_rpc(
            "Kinesis_20131202.MergeShards",
            &json!({
                "StreamName": name,
                "ShardToMerge": "shardId-000000000000",
                "AdjacentShardToMerge": "shardId-000000000001"
            }),
        )
        .await;
    assert_eq!(st_mg, StatusCode::BAD_REQUEST);
}
