//! Suite 03: Kinesis Streams, Shards, Record Routing, All 5 Shard Iterators,
//! Split/Merge & Scaling (21 tests: e2e_967..e2e_987).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use http::StatusCode;
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

async fn create_stream(srv: &TestServer, name: &str, shards: i32) -> String {
    let (st, body) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": name, "ShardCount": shards }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "CreateStream failed: {body}");
    let (st_d, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": name }),
        )
        .await;
    assert_eq!(st_d, StatusCode::OK);
    desc["StreamDescriptionSummary"]["StreamARN"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn e2e_967_kinesis_create_provisioned_and_on_demand_streams() {
    let srv = TestServer::spawn().await;
    let prov = uid("k-prov");
    let ondem = uid("k-ondem");

    let (st1, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({
                "StreamName": prov,
                "ShardCount": 3,
                "StreamModeDetails": { "StreamMode": "PROVISIONED" }
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st2, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({
                "StreamName": ondem,
                "StreamModeDetails": { "StreamMode": "ON_DEMAND" }
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (_, d1) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": prov }),
        )
        .await;
    let s1 = &d1["StreamDescription"];
    assert_eq!(s1["StreamStatus"], "ACTIVE");
    assert_eq!(s1["StreamModeDetails"]["StreamMode"], "PROVISIONED");
    assert_eq!(s1["Shards"].as_array().unwrap().len(), 3);

    let (_, d2) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": ondem }),
        )
        .await;
    let s2 = &d2["StreamDescriptionSummary"];
    assert_eq!(s2["StreamStatus"], "ACTIVE");
    assert_eq!(s2["StreamModeDetails"]["StreamMode"], "ON_DEMAND");
    assert!(s2["OpenShardCount"].as_i64().unwrap() >= 1);
}

#[tokio::test]
async fn e2e_968_kinesis_create_duplicate_stream_conflict_and_invalid_name() {
    let srv = TestServer::spawn().await;
    let name = uid("k-dup");
    let _ = create_stream(&srv, &name, 1).await;

    let (st_dup, body_dup) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": name, "ShardCount": 1 }),
        )
        .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST);
    assert!(
        body_dup["__type"]
            .as_str()
            .unwrap_or("")
            .contains("ResourceInUseException"),
        "unexpected error: {body_dup}"
    );

    let (st_empty, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": "", "ShardCount": 1 }),
        )
        .await;
    assert_eq!(st_empty, StatusCode::BAD_REQUEST);

    let long_name = "a".repeat(129);
    let (st_long, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": long_name, "ShardCount": 1 }),
        )
        .await;
    assert_eq!(st_long, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_969_kinesis_describe_stream_pagination_and_by_arn() {
    let srv = TestServer::spawn().await;
    let name = uid("k-page");
    let arn = create_stream(&srv, &name, 4).await;

    let (st1, p1) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamARN": arn, "Limit": 2 }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    let sd1 = &p1["StreamDescription"];
    let shards1 = sd1["Shards"].as_array().unwrap();
    assert_eq!(shards1.len(), 2);
    assert_eq!(sd1["HasMoreShards"], true);
    let last_id = shards1[1]["ShardId"].as_str().unwrap();

    let (st2, p2) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({
                "StreamARN": arn,
                "Limit": 2,
                "ExclusiveStartShardId": last_id
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    let sd2 = &p2["StreamDescription"];
    assert_eq!(sd2["Shards"].as_array().unwrap().len(), 2);
    assert_eq!(sd2["HasMoreShards"], false);
}

#[tokio::test]
async fn e2e_970_kinesis_list_streams_pagination_and_summaries() {
    let srv = TestServer::spawn().await;
    let mut created = Vec::new();
    for i in 0..4 {
        let name = format!("ks-page-{i}-{}", uid("s"));
        let _ = create_stream(&srv, &name, 1).await;
        created.push(name);
    }
    created.sort();

    let mut all_names = Vec::new();
    let mut start: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut req = json!({ "Limit": 2 });
        if let Some(ref s) = start {
            req["ExclusiveStartStreamName"] = json!(s);
        }
        let (st, resp) = srv.json_rpc("Kinesis_20131202.ListStreams", &req).await;
        assert_eq!(st, StatusCode::OK);
        pages += 1;
        let names = resp["StreamNames"].as_array().unwrap();
        let summaries = resp["StreamSummaries"].as_array().unwrap();
        assert_eq!(names.len(), summaries.len());
        for n in names {
            all_names.push(n.as_str().unwrap().to_owned());
        }
        if resp["HasMoreStreams"].as_bool().unwrap_or(false) {
            start = all_names.last().cloned();
        } else {
            break;
        }
    }

    assert!(pages >= 2);
    assert_eq!(all_names, created);
}

#[tokio::test]
async fn e2e_971_kinesis_put_record_explicit_hash_key_routes_exact_shard() {
    let srv = TestServer::spawn().await;
    let name = uid("k-ehk");
    let _ = create_stream(&srv, &name, 4).await;

    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": name }),
        )
        .await;
    let shards = desc["StreamDescription"]["Shards"].as_array().unwrap();
    assert_eq!(shards.len(), 4);

    for shard in shards {
        let expected_id = shard["ShardId"].as_str().unwrap();
        let start_key = shard["HashKeyRange"]["StartingHashKey"].as_str().unwrap();
        let (st, put) = srv
            .json_rpc(
                "Kinesis_20131202.PutRecord",
                &json!({
                    "StreamName": name,
                    "Data": B64.encode(expected_id.as_bytes()),
                    "PartitionKey": "ignored-when-ehk-set",
                    "ExplicitHashKey": start_key
                }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "PutRecord failed: {put}");
        assert_eq!(put["ShardId"].as_str(), Some(expected_id));
    }
}

#[tokio::test]
async fn e2e_972_kinesis_put_record_partition_key_deterministic_routing() {
    let srv = TestServer::spawn().await;
    let name = uid("k-pk");
    let _ = create_stream(&srv, &name, 4).await;

    let mut shard_id = String::new();
    let mut prev_seq = String::new();
    for i in 0..5 {
        let (st, put) = srv
            .json_rpc(
                "Kinesis_20131202.PutRecord",
                &json!({
                    "StreamName": name,
                    "Data": B64.encode(format!("msg-{i}")),
                    "PartitionKey": "same-customer-42",
                    "SequenceNumberForOrdering": if prev_seq.is_empty() {
                        Value::Null
                    } else {
                        json!(prev_seq)
                    }
                }),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "PutRecord failed: {put}");
        let sid = put["ShardId"].as_str().unwrap().to_owned();
        let seq = put["SequenceNumber"].as_str().unwrap().to_owned();
        if i == 0 {
            shard_id = sid;
        } else {
            assert_eq!(sid, shard_id);
            assert!(seq > prev_seq, "sequence numbers must increase");
        }
        prev_seq = seq;
    }

    // Empty partition key and non-numeric ExplicitHashKey must fail.
    let (st_empty_pk, _) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": name,
                "Data": B64.encode("x"),
                "PartitionKey": ""
            }),
        )
        .await;
    assert_eq!(st_empty_pk, StatusCode::BAD_REQUEST);

    let (st_bad_ehk, _) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": name,
                "Data": B64.encode("x"),
                "PartitionKey": "ok",
                "ExplicitHashKey": "not-a-number"
            }),
        )
        .await;
    assert_eq!(st_bad_ehk, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_973_kinesis_put_records_batch_multi_shard_and_ordering() {
    let srv = TestServer::spawn().await;
    let name = uid("k-batch");
    let _ = create_stream(&srv, &name, 4).await;

    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": name }),
        )
        .await;
    let shards = desc["StreamDescription"]["Shards"].as_array().unwrap();

    let mut entries = Vec::new();
    for i in 0..12 {
        let target_shard = &shards[i % 4];
        let ehk = target_shard["HashKeyRange"]["StartingHashKey"]
            .as_str()
            .unwrap();
        entries.push(json!({
            "Data": B64.encode(format!("item-{i}")),
            "PartitionKey": format!("pk-{i}"),
            "ExplicitHashKey": ehk
        }));
    }

    let (st, res) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecords",
            &json!({ "StreamName": name, "Records": entries }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "PutRecords failed: {res}");
    assert_eq!(res["FailedRecordCount"], 0);
    assert_eq!(res["Records"].as_array().unwrap().len(), 12);

    // Each of the 4 shards must hold exactly 3 records in order.
    for (idx, shard) in shards.iter().enumerate() {
        let sid = shard["ShardId"].as_str().unwrap();
        let (_, it) = srv
            .json_rpc(
                "Kinesis_20131202.GetShardIterator",
                &json!({
                    "StreamName": name,
                    "ShardId": sid,
                    "ShardIteratorType": "TRIM_HORIZON"
                }),
            )
            .await;
        let (_, got) = srv
            .json_rpc(
                "Kinesis_20131202.GetRecords",
                &json!({ "ShardIterator": it["ShardIterator"] }),
            )
            .await;
        let recs = got["Records"].as_array().unwrap();
        assert_eq!(recs.len(), 3);
        let decoded: Vec<String> = recs
            .iter()
            .map(|r| String::from_utf8(B64.decode(r["Data"].as_str().unwrap()).unwrap()).unwrap())
            .collect();
        assert_eq!(
            decoded,
            vec![
                format!("item-{idx}"),
                format!("item-{}", idx + 4),
                format!("item-{}", idx + 8)
            ]
        );
    }
}

#[tokio::test]
async fn e2e_974_kinesis_put_records_exceeding_500_limit_rejected() {
    let srv = TestServer::spawn().await;
    let name = uid("k-501");
    let _ = create_stream(&srv, &name, 1).await;

    let entries: Vec<Value> = (0..501)
        .map(|i| {
            json!({
                "Data": B64.encode("x"),
                "PartitionKey": format!("k-{i}")
            })
        })
        .collect();
    let (st, body) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecords",
            &json!({ "StreamName": name, "Records": entries }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400: {body}");
}

#[tokio::test]
async fn e2e_975_kinesis_iterator_trim_horizon_and_limit_paging() {
    let srv = TestServer::spawn().await;
    let name = uid("k-trim");
    let _ = create_stream(&srv, &name, 1).await;

    for i in 0..5 {
        let (st, _) = srv
            .json_rpc(
                "Kinesis_20131202.PutRecord",
                &json!({
                    "StreamName": name,
                    "Data": B64.encode(format!("rec-{i}")),
                    "PartitionKey": "p"
                }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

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
    let mut iter = it["ShardIterator"].as_str().unwrap().to_owned();
    let mut batch_sizes = Vec::new();
    let mut all_msgs = Vec::new();

    for _ in 0..4 {
        let (st, got) = srv
            .json_rpc(
                "Kinesis_20131202.GetRecords",
                &json!({ "ShardIterator": iter, "Limit": 2 }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        assert!(got["MillisBehindLatest"].is_number());
        let recs = got["Records"].as_array().unwrap();
        batch_sizes.push(recs.len());
        for r in recs {
            let s = String::from_utf8(B64.decode(r["Data"].as_str().unwrap()).unwrap()).unwrap();
            all_msgs.push(s);
        }
        iter = got["NextShardIterator"].as_str().unwrap().to_owned();
    }

    assert_eq!(batch_sizes, vec![2, 2, 1, 0]);
    assert_eq!(all_msgs, vec!["rec-0", "rec-1", "rec-2", "rec-3", "rec-4"]);
}

#[tokio::test]
async fn e2e_976_kinesis_iterator_latest_skips_prior_sees_future() {
    let srv = TestServer::spawn().await;
    let name = uid("k-latest");
    let _ = create_stream(&srv, &name, 1).await;

    let _ = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": name,
                "Data": B64.encode("before-latest"),
                "PartitionKey": "p"
            }),
        )
        .await;

    let (_, it) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": name,
                "ShardId": "shardId-000000000000",
                "ShardIteratorType": "LATEST"
            }),
        )
        .await;
    let (_, g1) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": it["ShardIterator"] }),
        )
        .await;
    assert!(g1["Records"].as_array().unwrap().is_empty());

    let _ = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": name,
                "Data": B64.encode("after-latest"),
                "PartitionKey": "p"
            }),
        )
        .await;

    let (_, g2) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": g1["NextShardIterator"] }),
        )
        .await;
    let recs = g2["Records"].as_array().unwrap();
    assert_eq!(recs.len(), 1);
    let body = String::from_utf8(B64.decode(recs[0]["Data"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(body, "after-latest");
}

#[tokio::test]
async fn e2e_977_kinesis_iterator_at_vs_after_sequence_number() {
    let srv = TestServer::spawn().await;
    let name = uid("k-seq");
    let _ = create_stream(&srv, &name, 1).await;

    let mut seqs = Vec::new();
    for i in 0..4 {
        let (_, put) = srv
            .json_rpc(
                "Kinesis_20131202.PutRecord",
                &json!({
                    "StreamName": name,
                    "Data": B64.encode(format!("m-{i}")),
                    "PartitionKey": "p"
                }),
            )
            .await;
        seqs.push(put["SequenceNumber"].as_str().unwrap().to_owned());
    }

    let (_, at_it) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": name,
                "ShardId": "shardId-000000000000",
                "ShardIteratorType": "AT_SEQUENCE_NUMBER",
                "StartingSequenceNumber": seqs[1]
            }),
        )
        .await;
    let (_, at_recs) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": at_it["ShardIterator"] }),
        )
        .await;
    assert_eq!(at_recs["Records"].as_array().unwrap().len(), 3);

    let (_, after_it) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": name,
                "ShardId": "shardId-000000000000",
                "ShardIteratorType": "AFTER_SEQUENCE_NUMBER",
                "StartingSequenceNumber": seqs[1]
            }),
        )
        .await;
    let (_, after_recs) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": after_it["ShardIterator"] }),
        )
        .await;
    assert_eq!(after_recs["Records"].as_array().unwrap().len(), 2);

    // Missing StartingSequenceNumber must fail.
    let (st_missing, _) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": name,
                "ShardId": "shardId-000000000000",
                "ShardIteratorType": "AT_SEQUENCE_NUMBER"
            }),
        )
        .await;
    assert_eq!(st_missing, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_978_kinesis_iterator_at_timestamp_filters_older_records() {
    let srv = TestServer::spawn().await;
    let name = uid("k-ts");
    let _ = create_stream(&srv, &name, 1).await;

    let _ = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": name,
                "Data": B64.encode("old-event"),
                "PartitionKey": "p"
            }),
        )
        .await;

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let _ = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": name,
                "Data": B64.encode("new-event"),
                "PartitionKey": "p"
            }),
        )
        .await;

    let (st, it) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": name,
                "ShardId": "shardId-000000000000",
                "ShardIteratorType": "AT_TIMESTAMP",
                "Timestamp": cutoff
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "GetShardIterator failed: {it}");

    let (_, recs) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": it["ShardIterator"] }),
        )
        .await;
    let arr = recs["Records"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    let msg = String::from_utf8(B64.decode(arr[0]["Data"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(msg, "new-event");

    // Missing Timestamp must fail.
    let (st_miss, _) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": name,
                "ShardId": "shardId-000000000000",
                "ShardIteratorType": "AT_TIMESTAMP"
            }),
        )
        .await;
    assert_eq!(st_miss, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_979_kinesis_get_records_invalid_shard_iterator_rejected() {
    let srv = TestServer::spawn().await;
    let (st, body) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": "not-a-valid-base64-iterator!!!" }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(
        body["__type"]
            .as_str()
            .unwrap_or("")
            .contains("InvalidArgumentException")
    );
}

#[tokio::test]
async fn e2e_980_kinesis_list_shards_filters_after_shard_id_and_at_latest() {
    let srv = TestServer::spawn().await;
    let name = uid("k-lsh");
    let _ = create_stream(&srv, &name, 2).await;

    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": name }),
        )
        .await;
    let s0 = &desc["StreamDescription"]["Shards"][0];
    let s0_id = s0["ShardId"].as_str().unwrap().to_owned();
    let start: u128 = s0["HashKeyRange"]["StartingHashKey"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let end: u128 = s0["HashKeyRange"]["EndingHashKey"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let mid = start + (end - start) / 2;

    let (st_sp, _) = srv
        .json_rpc(
            "Kinesis_20131202.SplitShard",
            &json!({
                "StreamName": name,
                "ShardToSplit": s0_id,
                "NewStartingHashKey": mid.to_string()
            }),
        )
        .await;
    assert_eq!(st_sp, StatusCode::OK);

    // AT_TRIM_HORIZON returns all 4 shards (1 closed + 3 open).
    let (_, all) = srv
        .json_rpc(
            "Kinesis_20131202.ListShards",
            &json!({
                "StreamName": name,
                "ShardFilter": { "Type": "AT_TRIM_HORIZON" }
            }),
        )
        .await;
    assert_eq!(all["Shards"].as_array().unwrap().len(), 4);

    // AT_LATEST returns only the 3 open shards.
    let (_, open) = srv
        .json_rpc(
            "Kinesis_20131202.ListShards",
            &json!({
                "StreamName": name,
                "ShardFilter": { "Type": "AT_LATEST" }
            }),
        )
        .await;
    assert_eq!(open["Shards"].as_array().unwrap().len(), 3);

    // AFTER_SHARD_ID skips shard 0 and returns the remaining 3 shards.
    let (_, after) = srv
        .json_rpc(
            "Kinesis_20131202.ListShards",
            &json!({
                "StreamName": name,
                "ShardFilter": { "Type": "AFTER_SHARD_ID", "ShardId": s0_id }
            }),
        )
        .await;
    let after_ids: Vec<&str> = after["Shards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["ShardId"].as_str().unwrap())
        .collect();
    assert_eq!(after_ids.len(), 3);
    assert!(!after_ids.contains(&s0_id.as_str()));
}

#[tokio::test]
async fn e2e_981_kinesis_list_shards_pagination_with_max_results() {
    let srv = TestServer::spawn().await;
    let name = uid("k-lsh-p");
    let _ = create_stream(&srv, &name, 5).await;

    let mut seen = Vec::new();
    let mut next_token: Option<String> = None;
    let mut pages = 0;
    loop {
        let mut req = json!({ "StreamName": name, "MaxResults": 2 });
        if let Some(ref tok) = next_token {
            req["NextToken"] = json!(tok);
        }
        let (st, resp) = srv.json_rpc("Kinesis_20131202.ListShards", &req).await;
        assert_eq!(st, StatusCode::OK);
        pages += 1;
        for s in resp["Shards"].as_array().unwrap() {
            seen.push(s["ShardId"].as_str().unwrap().to_owned());
        }
        next_token = resp["NextToken"].as_str().map(str::to_owned);
        if next_token.is_none() {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen.len(), 5);
}

#[tokio::test]
async fn e2e_982_kinesis_split_shard_midpoint_preserves_parent_readability() {
    let srv = TestServer::spawn().await;
    let name = uid("k-split");
    let _ = create_stream(&srv, &name, 1).await;

    let _ = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": name,
                "Data": B64.encode("before-split"),
                "PartitionKey": "pk-1"
            }),
        )
        .await;

    let mid = (u128::MAX / 2).to_string();
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.SplitShard",
            &json!({
                "StreamName": name,
                "ShardToSplit": "shardId-000000000000",
                "NewStartingHashKey": mid
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": name }),
        )
        .await;
    let shards = desc["StreamDescription"]["Shards"].as_array().unwrap();
    assert_eq!(shards.len(), 3);
    assert!(
        shards[0]["SequenceNumberRange"]["EndingSequenceNumber"].is_string(),
        "parent shard must be closed"
    );
    assert_eq!(shards[1]["ParentShardId"], "shardId-000000000000");
    assert_eq!(shards[2]["ParentShardId"], "shardId-000000000000");

    // Records written before split remain readable from closed parent shard.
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
    let (_, recs) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": it["ShardIterator"] }),
        )
        .await;
    assert_eq!(recs["Records"].as_array().unwrap().len(), 1);

    // New records route to one of the two child shards.
    let (_, put2) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": name,
                "Data": B64.encode("after-split"),
                "PartitionKey": "pk-2"
            }),
        )
        .await;
    assert_ne!(put2["ShardId"], "shardId-000000000000");
}

#[tokio::test]
async fn e2e_983_kinesis_split_shard_out_of_range_and_invalid_hash_rejected() {
    let srv = TestServer::spawn().await;
    let name = uid("k-split-err");
    let _ = create_stream(&srv, &name, 2).await;

    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": name }),
        )
        .await;
    let s0 = &desc["StreamDescription"]["Shards"][0];
    let s1 = &desc["StreamDescription"]["Shards"][1];
    let s0_start = s0["HashKeyRange"]["StartingHashKey"].as_str().unwrap();
    let s1_end = s1["HashKeyRange"]["EndingHashKey"].as_str().unwrap();

    // Equal to start hash key -> rejected.
    let (st1, _) = srv
        .json_rpc(
            "Kinesis_20131202.SplitShard",
            &json!({
                "StreamName": name,
                "ShardToSplit": "shardId-000000000000",
                "NewStartingHashKey": s0_start
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    // Beyond shard 0 ending hash key -> rejected.
    let (st2, _) = srv
        .json_rpc(
            "Kinesis_20131202.SplitShard",
            &json!({
                "StreamName": name,
                "ShardToSplit": "shardId-000000000000",
                "NewStartingHashKey": s1_end
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);

    // Non-numeric hash key -> rejected.
    let (st3, _) = srv
        .json_rpc(
            "Kinesis_20131202.SplitShard",
            &json!({
                "StreamName": name,
                "ShardToSplit": "shardId-000000000000",
                "NewStartingHashKey": "abc"
            }),
        )
        .await;
    assert_eq!(st3, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_984_kinesis_merge_shards_adjacent_combines_hash_ranges() {
    let srv = TestServer::spawn().await;
    let name = uid("k-merge");
    let _ = create_stream(&srv, &name, 2).await;

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.MergeShards",
            &json!({
                "StreamName": name,
                "ShardToMerge": "shardId-000000000000",
                "AdjacentShardToMerge": "shardId-000000000001"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": name }),
        )
        .await;
    let shards = desc["StreamDescription"]["Shards"].as_array().unwrap();
    assert_eq!(shards.len(), 3);
    assert!(shards[0]["SequenceNumberRange"]["EndingSequenceNumber"].is_string());
    assert!(shards[1]["SequenceNumberRange"]["EndingSequenceNumber"].is_string());
    let merged = &shards[2];
    assert_eq!(merged["ParentShardId"], "shardId-000000000000");
    assert_eq!(merged["AdjacentParentShardId"], "shardId-000000000001");
    assert_eq!(merged["HashKeyRange"]["StartingHashKey"], "0");
    assert_eq!(
        merged["HashKeyRange"]["EndingHashKey"],
        u128::MAX.to_string()
    );
}

#[tokio::test]
async fn e2e_985_kinesis_merge_shards_non_adjacent_rejected() {
    let srv = TestServer::spawn().await;
    let name = uid("k-m-err");
    let _ = create_stream(&srv, &name, 3).await;

    let (st_non_adj, body) = srv
        .json_rpc(
            "Kinesis_20131202.MergeShards",
            &json!({
                "StreamName": name,
                "ShardToMerge": "shardId-000000000000",
                "AdjacentShardToMerge": "shardId-000000000002"
            }),
        )
        .await;
    assert_eq!(st_non_adj, StatusCode::BAD_REQUEST);
    assert!(
        body["__type"]
            .as_str()
            .unwrap_or("")
            .contains("InvalidArgumentException")
    );

    let (st_missing, _) = srv
        .json_rpc(
            "Kinesis_20131202.MergeShards",
            &json!({
                "StreamName": name,
                "ShardToMerge": "shardId-000000000000",
                "AdjacentShardToMerge": "shardId-000000000099"
            }),
        )
        .await;
    assert_eq!(st_missing, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_986_kinesis_update_shard_count_returns_counts_and_arn() {
    let srv = TestServer::spawn().await;
    let name = uid("k-scale");
    let arn = create_stream(&srv, &name, 2).await;

    let (st, resp) = srv
        .json_rpc(
            "Kinesis_20131202.UpdateShardCount",
            &json!({
                "StreamName": name,
                "TargetShardCount": 4,
                "ScalingType": "UNIFORM_SCALING"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "UpdateShardCount failed: {resp}");
    assert_eq!(resp["CurrentShardCount"], 2);
    assert_eq!(resp["TargetShardCount"], 4);
    assert_eq!(resp["StreamName"], name);
    assert_eq!(resp["StreamARN"], arn);
}

#[tokio::test]
async fn e2e_987_kinesis_put_record_binary_base64_payload_roundtrip() {
    let srv = TestServer::spawn().await;
    let name = uid("k-bin");
    let _ = create_stream(&srv, &name, 1).await;

    let raw_bytes: Vec<u8> = (0u8..=255u8).collect();
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": name,
                "Data": B64.encode(&raw_bytes),
                "PartitionKey": "bin-key"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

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
    let (_, got) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": it["ShardIterator"] }),
        )
        .await;
    let decoded = B64
        .decode(got["Records"][0]["Data"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded, raw_bytes);
}
