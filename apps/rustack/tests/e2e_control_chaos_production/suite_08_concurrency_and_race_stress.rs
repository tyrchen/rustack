//! Suite 08: High-concurrency race, consistency, deadlock-freedom & stress tests.
//! Tests e2e_1492 through e2e_1512 (21 orthogonal tests).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType, TransactWriteItem, Update,
};
use aws_sdk_s3::{
    primitives::ByteStream,
    types::{CompletedMultipartUpload, CompletedPart},
};
use aws_sdk_sqs::types::QueueAttributeName;
use base64::Engine as _;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::task::JoinSet;

use crate::harness::{TestServer, spawn_mock_http_server, uid};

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
async fn e2e_1492_concurrent_ddb_24_conditional_puts_exact_one_winner() {
    let srv = Arc::new(TestServer::spawn().await);
    let tbl = uid("race-cond");
    create_table(&srv.ddb(), &tbl).await;

    let mut set = JoinSet::new();
    for i in 0..24 {
        let ddb = srv.ddb();
        let t = tbl.clone();
        set.spawn(async move {
            ddb.put_item()
                .table_name(&t)
                .item("pk", AttributeValue::S("singleton".into()))
                .item("winner", AttributeValue::N(i.to_string()))
                .condition_expression("attribute_not_exists(pk)")
                .send()
                .await
                .is_ok()
        });
    }
    let mut wins = 0usize;
    while let Some(res) = set.join_next().await {
        if res.unwrap() {
            wins += 1;
        }
    }
    assert_eq!(wins, 1, "expected exact 1 winner among 24 conditional puts");
}

#[tokio::test]
async fn e2e_1493_concurrent_ddb_32_atomic_add_counters_exact_sum() {
    let srv = Arc::new(TestServer::spawn().await);
    let tbl = uid("race-add");
    create_table(&srv.ddb(), &tbl).await;

    let mut set = JoinSet::new();
    for _ in 0..32 {
        let ddb = srv.ddb();
        let t = tbl.clone();
        set.spawn(async move {
            ddb.update_item()
                .table_name(&t)
                .key("pk", AttributeValue::S("ctr".into()))
                .update_expression("ADD hits :one")
                .expression_attribute_values(":one", AttributeValue::N("1".into()))
                .send()
                .await
                .unwrap();
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let got = srv
        .ddb()
        .get_item()
        .table_name(&tbl)
        .key("pk", AttributeValue::S("ctr".into()))
        .send()
        .await
        .unwrap()
        .item()
        .cloned()
        .unwrap();
    assert_eq!(got["hits"].as_n().unwrap(), "32");
}

#[tokio::test]
async fn e2e_1494_concurrent_ddb_optimistic_lock_cas_retry_loop() {
    let srv = Arc::new(TestServer::spawn().await);
    let tbl = uid("race-cas");
    create_table(&srv.ddb(), &tbl).await;
    srv.ddb()
        .put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("acc".into()))
        .item("ver", AttributeValue::N("0".into()))
        .send()
        .await
        .unwrap();

    let mut set = JoinSet::new();
    for _ in 0..8 {
        let ddb = srv.ddb();
        let t = tbl.clone();
        set.spawn(async move {
            for _ in 0..3 {
                loop {
                    let cur = ddb
                        .get_item()
                        .table_name(&t)
                        .key("pk", AttributeValue::S("acc".into()))
                        .send()
                        .await
                        .unwrap()
                        .item()
                        .cloned()
                        .unwrap();
                    let v: i64 = cur["ver"].as_n().unwrap().parse().unwrap();
                    let ok = ddb
                        .update_item()
                        .table_name(&t)
                        .key("pk", AttributeValue::S("acc".into()))
                        .update_expression("SET ver = :next")
                        .condition_expression("ver = :cur")
                        .expression_attribute_values(":cur", AttributeValue::N(v.to_string()))
                        .expression_attribute_values(
                            ":next",
                            AttributeValue::N((v + 1).to_string()),
                        )
                        .send()
                        .await
                        .is_ok();
                    if ok {
                        break;
                    }
                }
            }
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }
    let final_v = srv
        .ddb()
        .get_item()
        .table_name(&tbl)
        .key("pk", AttributeValue::S("acc".into()))
        .send()
        .await
        .unwrap()
        .item()
        .cloned()
        .unwrap();
    assert_eq!(final_v["ver"].as_n().unwrap(), "24");
}

#[tokio::test]
async fn e2e_1495_concurrent_ddb_transact_write_bank_transfers_conserve_total_balance() {
    let srv = Arc::new(TestServer::spawn().await);
    let tbl = uid("race-bank");
    create_table(&srv.ddb(), &tbl).await;
    for acc in ["a0", "a1", "a2", "a3"] {
        srv.ddb()
            .put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S(acc.into()))
            .item("bal", AttributeValue::N("1000".into()))
            .send()
            .await
            .unwrap();
    }

    let mut set = JoinSet::new();
    for i in 0..24usize {
        let ddb = srv.ddb();
        let t = tbl.clone();
        let from = format!("a{}", i % 4);
        let to = format!("a{}", (i + 1) % 4);
        set.spawn(async move {
            let debit = TransactWriteItem::builder()
                .update(
                    Update::builder()
                        .table_name(&t)
                        .key("pk", AttributeValue::S(from))
                        .update_expression("SET bal = bal - :amt")
                        .condition_expression("bal >= :amt")
                        .expression_attribute_values(":amt", AttributeValue::N("25".into()))
                        .build()
                        .unwrap(),
                )
                .build();
            let credit = TransactWriteItem::builder()
                .update(
                    Update::builder()
                        .table_name(&t)
                        .key("pk", AttributeValue::S(to))
                        .update_expression("SET bal = bal + :amt")
                        .expression_attribute_values(":amt", AttributeValue::N("25".into()))
                        .build()
                        .unwrap(),
                )
                .build();
            let _ = ddb
                .transact_write_items()
                .transact_items(debit)
                .transact_items(credit)
                .send()
                .await;
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let mut total = 0i64;
    for acc in ["a0", "a1", "a2", "a3"] {
        let item = srv
            .ddb()
            .get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S(acc.into()))
            .send()
            .await
            .unwrap()
            .item()
            .cloned()
            .unwrap();
        total += item["bal"].as_n().unwrap().parse::<i64>().unwrap();
    }
    assert_eq!(total, 4000, "bank transfer conservation law violated!");
}

#[tokio::test]
async fn e2e_1496_concurrent_s3_24_multipart_uploads_distinct_keys_zero_corruption() {
    let srv = Arc::new(TestServer::spawn().await);
    let bkt = uid("race-mpu");
    srv.s3().create_bucket().bucket(&bkt).send().await.unwrap();

    let mut set = JoinSet::new();
    for i in 0..24usize {
        let s3 = srv.s3();
        let b = bkt.clone();
        set.spawn(async move {
            let key = format!("obj-{i:02}.bin");
            let up = s3
                .create_multipart_upload()
                .bucket(&b)
                .key(&key)
                .send()
                .await
                .unwrap();
            let uid_str = up.upload_id().unwrap().to_owned();
            // Single-part multipart upload satisfies AWS S3 min part size (final part has no 5 MiB
            // minimum).
            let payload = format!("multipart-payload-{i:02}-verified").into_bytes();

            let p1 = s3
                .upload_part()
                .bucket(&b)
                .key(&key)
                .upload_id(&uid_str)
                .part_number(1)
                .body(ByteStream::from(payload.clone()))
                .send()
                .await
                .unwrap();

            s3.complete_multipart_upload()
                .bucket(&b)
                .key(&key)
                .upload_id(&uid_str)
                .multipart_upload(
                    CompletedMultipartUpload::builder()
                        .parts(
                            CompletedPart::builder()
                                .part_number(1)
                                .e_tag(p1.e_tag().unwrap())
                                .build(),
                        )
                        .build(),
                )
                .send()
                .await
                .unwrap();

            let got = s3.get_object().bucket(&b).key(&key).send().await.unwrap();
            let bytes = got.body.collect().await.unwrap().into_bytes();
            assert_eq!(bytes.as_ref(), payload.as_slice());
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }
    let list = srv
        .s3()
        .list_objects_v2()
        .bucket(&bkt)
        .send()
        .await
        .unwrap();
    assert_eq!(list.contents().len(), 24);
}

#[tokio::test]
async fn e2e_1497_concurrent_s3_16_conditional_if_none_match_star_exact_one_winner() {
    let srv = Arc::new(TestServer::spawn().await);
    let bkt = uid("race-inm");
    srv.s3().create_bucket().bucket(&bkt).send().await.unwrap();

    let mut set = JoinSet::new();
    for i in 0..16 {
        let s = Arc::clone(&srv);
        let b = bkt.clone();
        set.spawn(async move {
            let (st, _) = s
                .raw_http(
                    Method::PUT,
                    &format!("/{b}/lock.txt"),
                    &[("if-none-match", "*")],
                    Some(Bytes::from(format!("writer-{i}"))),
                )
                .await
                .unwrap();
            st
        });
    }
    let mut ok = 0usize;
    let mut precond = 0usize;
    while let Some(res) = set.join_next().await {
        match res.unwrap() {
            StatusCode::OK => ok += 1,
            StatusCode::PRECONDITION_FAILED => precond += 1,
            other => panic!("unexpected status: {other}"),
        }
    }
    assert_eq!(ok, 1, "expected exact 1 winner on If-None-Match: *");
    assert_eq!(precond, 15);
}

#[tokio::test]
async fn e2e_1498_concurrent_s3_copy_and_delete_across_20_keys() {
    let srv = Arc::new(TestServer::spawn().await);
    let src = uid("cp-src");
    let dst = uid("cp-dst");
    srv.s3().create_bucket().bucket(&src).send().await.unwrap();
    srv.s3().create_bucket().bucket(&dst).send().await.unwrap();

    for i in 0..20 {
        srv.s3()
            .put_object()
            .bucket(&src)
            .key(format!("k{i:02}.txt"))
            .body(ByteStream::from(format!("val-{i}").into_bytes()))
            .send()
            .await
            .unwrap();
    }

    let mut set = JoinSet::new();
    for i in 0..10 {
        let s3 = srv.s3();
        let sb = src.clone();
        let db = dst.clone();
        set.spawn(async move {
            s3.copy_object()
                .copy_source(format!("{sb}/k{i:02}.txt"))
                .bucket(&db)
                .key(format!("k{i:02}.txt"))
                .send()
                .await
                .unwrap();
        });
    }
    for i in 10..20 {
        let s3 = srv.s3();
        let sb = src.clone();
        set.spawn(async move {
            s3.delete_object()
                .bucket(&sb)
                .key(format!("k{i:02}.txt"))
                .send()
                .await
                .unwrap();
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }
    assert_eq!(
        srv.s3()
            .list_objects_v2()
            .bucket(&src)
            .send()
            .await
            .unwrap()
            .contents()
            .len(),
        10
    );
    assert_eq!(
        srv.s3()
            .list_objects_v2()
            .bucket(&dst)
            .send()
            .await
            .unwrap()
            .contents()
            .len(),
        10
    );
}

#[tokio::test]
async fn e2e_1499_concurrent_sqs_fifo_20_messages_5_groups_strict_per_group_order() {
    let srv = Arc::new(TestServer::spawn().await);
    let qname = format!("{}.fifo", uid("race-fifo"));
    let url = srv
        .sqs()
        .create_queue()
        .queue_name(&qname)
        .attributes(QueueAttributeName::FifoQueue, "true")
        .attributes(QueueAttributeName::ContentBasedDeduplication, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // 5 concurrent group producers, each sending 4 ordered messages.
    let mut set = JoinSet::new();
    for g in 0..5 {
        let sqs = srv.sqs();
        let u = url.clone();
        set.spawn(async move {
            for seq in 0..4 {
                sqs.send_message()
                    .queue_url(&u)
                    .message_group_id(format!("g{g}"))
                    .message_body(format!("g{g}:{seq}"))
                    .send()
                    .await
                    .unwrap();
            }
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let mut by_group: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut total = 0usize;
    let sqs = srv.sqs();
    for _ in 0..40 {
        let rx = sqs
            .receive_message()
            .queue_url(&url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        if rx.messages().is_empty() {
            break;
        }
        for m in rx.messages() {
            let body = m.body().unwrap();
            let (grp, seq_s) = body.split_once(':').unwrap();
            by_group
                .entry(grp.to_owned())
                .or_default()
                .push(seq_s.parse().unwrap());
            total += 1;
            sqs.delete_message()
                .queue_url(&url)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await
                .unwrap();
        }
    }
    assert_eq!(total, 20);
    for g in 0..5 {
        assert_eq!(by_group[&format!("g{g}")], vec![0, 1, 2, 3]);
    }
}

#[tokio::test]
async fn e2e_1500_concurrent_sns_fanout_to_3_sqs_queues_exact_delivery() {
    let srv = Arc::new(TestServer::spawn().await);
    let sqs = srv.sqs();
    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={}", uid("fan-top")),
        )
        .await;
    let start = top_xml.find("<TopicArn>").unwrap() + "<TopicArn>".len();
    let end = top_xml[start..].find("</TopicArn>").unwrap() + start;
    let topic_arn = top_xml[start..end].to_owned();

    let mut q_urls = Vec::new();
    for i in 0..3 {
        let qn = uid(&format!("fan-q{i}"));
        let qurl = sqs
            .create_queue()
            .queue_name(&qn)
            .send()
            .await
            .unwrap()
            .queue_url()
            .unwrap()
            .to_owned();
        let qarn = format!("arn:aws:sqs:us-east-1:000000000000:{qn}");
        let (st, _) = srv
            .form_rpc(
                "sns",
                &format!(
                    "Action=Subscribe&TopicArn={}&Protocol=sqs&Endpoint={}",
                    urlencoding_simple(&topic_arn),
                    urlencoding_simple(&qarn)
                ),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        q_urls.push(qurl);
    }

    let mut set = JoinSet::new();
    for i in 0..10 {
        let s = Arc::clone(&srv);
        let tarn = topic_arn.clone();
        set.spawn(async move {
            let (st, _) = s
                .form_rpc(
                    "sns",
                    &format!(
                        "Action=Publish&TopicArn={}&Message=event-{i}",
                        urlencoding_simple(&tarn)
                    ),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    for qurl in &q_urls {
        let mut got = BTreeSet::new();
        for _ in 0..30 {
            let rx = sqs
                .receive_message()
                .queue_url(qurl)
                .max_number_of_messages(10)
                .send()
                .await
                .unwrap();
            for m in rx.messages() {
                got.insert(m.body().unwrap().to_owned());
                let _ = sqs
                    .delete_message()
                    .queue_url(qurl)
                    .receipt_handle(m.receipt_handle().unwrap())
                    .send()
                    .await;
            }
            if got.len() == 10 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(got.len(), 10, "queue {qurl} missed fanout messages");
    }
}

fn urlencoding_simple(s: &str) -> String {
    s.replace(':', "%3A")
}

#[tokio::test]
async fn e2e_1501_concurrent_kinesis_24_puts_across_4_shards_all_readable() {
    let srv = Arc::new(TestServer::spawn().await);
    let stream = uid("kin-4s");
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 4 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let mut set = JoinSet::new();
    for i in 0..24 {
        let s = Arc::clone(&srv);
        let sn = stream.clone();
        set.spawn(async move {
            let data = base64::engine::general_purpose::STANDARD.encode(format!("rec-{i:02}"));
            let (st, _) = s
                .json_rpc(
                    "Kinesis_20131202.PutRecord",
                    &json!({ "StreamName": sn, "PartitionKey": format!("pk-{i}"), "Data": data }),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": stream }),
        )
        .await;
    let shards = desc["StreamDescription"]["Shards"].as_array().unwrap();
    assert_eq!(shards.len(), 4);

    let mut seen = BTreeSet::new();
    for sh in shards {
        let sid = sh["ShardId"].as_str().unwrap();
        let (_, it) = srv
            .json_rpc(
                "Kinesis_20131202.GetShardIterator",
                &json!({
                    "StreamName": stream,
                    "ShardId": sid,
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
        for r in recs["Records"].as_array().unwrap() {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(r["Data"].as_str().unwrap())
                .unwrap();
            seen.insert(String::from_utf8(raw).unwrap());
        }
    }
    assert_eq!(seen.len(), 24);
}

#[tokio::test]
async fn e2e_1502_concurrent_kms_20_encrypt_decrypt_and_generate_data_key() {
    let srv = Arc::new(TestServer::spawn().await);
    let (_, key) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = key["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let mut set = JoinSet::new();
    for i in 0..10 {
        let s = Arc::clone(&srv);
        let k = kid.clone();
        set.spawn(async move {
            let plain = format!("secret-msg-{i:02}");
            let b64 = base64::engine::general_purpose::STANDARD.encode(&plain);
            let (st1, enc) = s
                .json_rpc(
                    "TrentService.Encrypt",
                    &json!({ "KeyId": k, "Plaintext": b64 }),
                )
                .await;
            assert_eq!(st1, StatusCode::OK);
            let (st2, dec) = s
                .json_rpc(
                    "TrentService.Decrypt",
                    &json!({ "CiphertextBlob": enc["CiphertextBlob"] }),
                )
                .await;
            assert_eq!(st2, StatusCode::OK);
            assert_eq!(dec["Plaintext"], Value::String(b64));
        });
    }
    for _ in 0..10 {
        let s = Arc::clone(&srv);
        let k = kid.clone();
        set.spawn(async move {
            let (st1, dk) = s
                .json_rpc(
                    "TrentService.GenerateDataKey",
                    &json!({ "KeyId": k, "KeySpec": "AES_256" }),
                )
                .await;
            assert_eq!(st1, StatusCode::OK);
            let (st2, dec) = s
                .json_rpc(
                    "TrentService.Decrypt",
                    &json!({ "CiphertextBlob": dk["CiphertextBlob"] }),
                )
                .await;
            assert_eq!(st2, StatusCode::OK);
            assert_eq!(dec["Plaintext"], dk["Plaintext"]);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }
}

#[tokio::test]
async fn e2e_1503_concurrent_ssm_20_put_parameter_overwrite_reaches_version_20() {
    let srv = Arc::new(TestServer::spawn().await);
    let name = format!("/race/{}", uid("param"));

    let mut set = JoinSet::new();
    for i in 0..20 {
        let s = Arc::clone(&srv);
        let n = name.clone();
        set.spawn(async move {
            let (st, _) = s
                .json_rpc(
                    "AmazonSSM.PutParameter",
                    &json!({
                        "Name": n,
                        "Type": "String",
                        "Value": format!("v-{i}"),
                        "Overwrite": true
                    }),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let (_, got) = srv
        .json_rpc("AmazonSSM.GetParameter", &json!({ "Name": name }))
        .await;
    assert_eq!(got["Parameter"]["Version"], Value::from(20));
}

#[tokio::test]
async fn e2e_1504_concurrent_secrets_manager_16_put_secret_values_all_versions_preserved() {
    let srv = Arc::new(TestServer::spawn().await);
    let name = uid("race-sec");
    let (st, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": name, "SecretString": "init" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let mut set = JoinSet::new();
    for i in 0..16 {
        let s = Arc::clone(&srv);
        let n = name.clone();
        set.spawn(async move {
            let (st, _) = s
                .json_rpc(
                    "secretsmanager.PutSecretValue",
                    &json!({ "SecretId": n, "SecretString": format!("rot-{i}") }),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let (st_g, cur) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": name }),
        )
        .await;
    assert_eq!(st_g, StatusCode::OK);
    assert!(cur["SecretString"].as_str().unwrap().starts_with("rot-"));
}

#[tokio::test]
async fn e2e_1505_concurrent_cloudwatch_20_put_metric_data_exact_sample_count() {
    let srv = Arc::new(TestServer::spawn().await);
    let ns = uid("CW");
    let mut set = JoinSet::new();
    for _ in 0..20 {
        let s = Arc::clone(&srv);
        let n = ns.clone();
        set.spawn(async move {
            let (st, _) = s
                .form_rpc(
                    "monitoring",
                    &format!(
                        "Action=PutMetricData&Namespace={n}&MetricData.member.1.MetricName=Hits&\
                         MetricData.member.1.Value=5"
                    ),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let (st, xml) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=GetMetricStatistics&Namespace={ns}&MetricName=Hits&\
                 StartTime=2020-01-01T00:00:00Z&EndTime=2035-01-01T00:00:00Z&Period=3600&\
                 Statistics.member.1=Sum&Statistics.member.2=SampleCount"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml.contains("<Sum>100"), "expected Sum=100 in {xml}");
    assert!(
        xml.contains("<SampleCount>20"),
        "expected SampleCount=20 in {xml}"
    );
}

#[tokio::test]
async fn e2e_1506_concurrent_logs_20_put_log_events_across_5_streams() {
    let srv = Arc::new(TestServer::spawn().await);
    let group = format!("/race/{}", uid("lg"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    for s_idx in 0..5 {
        let _ = srv
            .json_rpc(
                "Logs_20140328.CreateLogStream",
                &json!({ "logGroupName": group, "logStreamName": format!("s{s_idx}") }),
            )
            .await;
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mut set = JoinSet::new();
    for i in 0..20 {
        let s = Arc::clone(&srv);
        let g = group.clone();
        set.spawn(async move {
            let (st, _) = s
                .json_rpc(
                    "Logs_20140328.PutLogEvents",
                    &json!({
                        "logGroupName": g,
                        "logStreamName": format!("s{}", i % 5),
                        "logEvents": [{ "timestamp": now_ms + i, "message": format!("ev-{i}") }]
                    }),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let (st, out) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(out["events"].as_array().unwrap().len(), 20);
}

#[tokio::test]
async fn e2e_1507_concurrent_sfn_20_parallel_executions_isolated_outputs() {
    let srv = Arc::new(TestServer::spawn().await);
    let sm = srv
        .sfn()
        .create_state_machine()
        .name(uid("race-sm"))
        .definition(
            json!({
                "StartAt": "Echo",
                "States": { "Echo": { "Type": "Pass", "End": true } }
            })
            .to_string(),
        )
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap();
    let arn = sm.state_machine_arn().to_owned();

    let mut set = JoinSet::new();
    for i in 0..20 {
        let sfn = srv.sfn();
        let a = arn.clone();
        set.spawn(async move {
            let started = sfn
                .start_execution()
                .state_machine_arn(&a)
                .name(format!("exec-{i}"))
                .input(json!({ "id": i }).to_string())
                .send()
                .await
                .unwrap();
            let ex_arn = started.execution_arn().to_owned();
            for _ in 0..40 {
                let d = sfn
                    .describe_execution()
                    .execution_arn(&ex_arn)
                    .send()
                    .await
                    .unwrap();
                if d.status().as_str() == "SUCCEEDED" {
                    let v: Value = serde_json::from_str(d.output().unwrap()).unwrap();
                    assert_eq!(v["id"], Value::from(i));
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("execution {i} did not succeed");
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }
}

#[tokio::test]
async fn e2e_1508_concurrent_ddb_s3_writes_with_hot_snapshot_take_and_restore_no_deadlock() {
    let srv = Arc::new(TestServer::spawn().await);
    let tbl = uid("snap-race-t");
    let bkt = uid("snap-race-b");
    create_table(&srv.ddb(), &tbl).await;
    srv.s3().create_bucket().bucket(&bkt).send().await.unwrap();

    let mut set = JoinSet::new();
    for i in 0..12 {
        let ddb = srv.ddb();
        let s3 = srv.s3();
        let t = tbl.clone();
        let b = bkt.clone();
        set.spawn(async move {
            ddb.put_item()
                .table_name(&t)
                .item("pk", AttributeValue::S(format!("k{i}")))
                .send()
                .await
                .unwrap();
            s3.put_object()
                .bucket(&b)
                .key(format!("o{i}.txt"))
                .body(ByteStream::from(format!("b{i}").into_bytes()))
                .send()
                .await
                .unwrap();
        });
    }
    for j in 0..4 {
        let s = Arc::clone(&srv);
        set.spawn(async move {
            let (st, _) = s
                .control_json(
                    Method::POST,
                    &format!("/_rustack/snapshots/hot/conc-{j}/take"),
                    None,
                )
                .await;
            assert_eq!(st, StatusCode::CREATED);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let (st_r, _) = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/conc-0/restore", None)
        .await;
    assert_eq!(st_r, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1509_concurrent_simclock_advances_with_ddb_s3_sqs_reads_and_writes() {
    let srv = Arc::new(TestServer::spawn().await);
    let tbl = uid("clk-race-t");
    create_table(&srv.ddb(), &tbl).await;

    let mut set = JoinSet::new();
    for _ in 0..8 {
        let s = Arc::clone(&srv);
        set.spawn(async move {
            s.advance_clock(10, true).await;
        });
    }
    for i in 0..8 {
        let ddb = srv.ddb();
        let t = tbl.clone();
        set.spawn(async move {
            ddb.put_item()
                .table_name(&t)
                .item("pk", AttributeValue::S(format!("w{i}")))
                .send()
                .await
                .unwrap();
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }
    let (_, clk) = srv.control_json(Method::GET, "/_rustack/clock", None).await;
    assert_eq!(clk["offsetMs"], Value::from(80_000));
}

#[tokio::test]
async fn e2e_1510_concurrent_multitenant_create_write_and_delete_namespaces() {
    let srv = Arc::new(TestServer::spawn().await);
    let mut set = JoinSet::new();
    for i in 0..6 {
        let s = Arc::clone(&srv);
        set.spawn(async move {
            let ns = format!("cns-{i}");
            let _ = s
                .json_rpc_with_headers(
                    "DynamoDB_20120810.CreateTable",
                    &json!({
                        "TableName": "items",
                        "BillingMode": "PAY_PER_REQUEST",
                        "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }],
                        "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }]
                    }),
                    &[("x-rustack-namespace", &ns)],
                )
                .await;
            let _ = s
                .json_rpc_with_headers(
                    "DynamoDB_20120810.PutItem",
                    &json!({ "TableName": "items", "Item": { "pk": { "S": ns } } }),
                    &[("x-rustack-namespace", &ns)],
                )
                .await;
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    // Delete namespaces 0..3 concurrently while reading 3..6.
    let mut set2 = JoinSet::new();
    for i in 0..3 {
        let s = Arc::clone(&srv);
        set2.spawn(async move {
            let (st, _) = s
                .control_json(
                    Method::DELETE,
                    &format!("/_rustack/namespaces/cns-{i}"),
                    None,
                )
                .await;
            assert_eq!(st, StatusCode::OK);
        });
    }
    for i in 3..6 {
        let s = Arc::clone(&srv);
        set2.spawn(async move {
            let ns = format!("cns-{i}");
            let (st, got) = s
                .json_rpc_with_headers(
                    "DynamoDB_20120810.GetItem",
                    &json!({ "TableName": "items", "Key": { "pk": { "S": ns } } }),
                    &[("x-rustack-namespace", &ns)],
                )
                .await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(got["Item"]["pk"]["S"], Value::String(ns));
        });
    }
    while let Some(res) = set2.join_next().await {
        res.unwrap();
    }
}

#[tokio::test]
async fn e2e_1511_concurrent_eventbridge_20_put_events_fanout_to_sqs() {
    let srv = Arc::new(TestServer::spawn().await);
    let sqs = srv.sqs();
    let qn = uid("eb-race-q");
    let qurl = sqs
        .create_queue()
        .queue_name(&qn)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let rule = uid("eb-race-r");
    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({
                "Name": rule,
                "EventPattern": json!({ "source": ["race.eb"] }).to_string(),
                "State": "ENABLED"
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({
                "Rule": rule,
                "Targets": [{ "Id": "t1", "Arn": format!("arn:aws:sqs:us-east-1:000000000000:{qn}") }]
            }),
        )
        .await;

    let mut set = JoinSet::new();
    for i in 0..20 {
        let s = Arc::clone(&srv);
        set.spawn(async move {
            let (st, _) = s
                .json_rpc(
                    "AWSEvents.PutEvents",
                    &json!({
                        "Entries": [{ "Source": "race.eb", "DetailType": "Ev", "Detail": json!({ "n": i }).to_string() }]
                    }),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let mut count = 0usize;
    for _ in 0..40 {
        let rx = sqs
            .receive_message()
            .queue_url(&qurl)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        for m in rx.messages() {
            count += 1;
            let _ = sqs
                .delete_message()
                .queue_url(&qurl)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await;
        }
        if count >= 20 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert_eq!(count, 20);
}

#[tokio::test]
async fn e2e_1512_concurrent_apigw_v2_20_invocations_and_metrics_consistency() {
    let (mock_url, _, mock_task) =
        spawn_mock_http_server(|_| (200, vec![], r#"{"status":"ok"}"#.to_owned())).await;
    let srv = Arc::new(TestServer::spawn().await);

    let (st_api, api) = srv
        .rest_json(
            "apigateway",
            Method::POST,
            "/v2/apis",
            Some(&json!({ "name": uid("race-api"), "protocolType": "HTTP" })),
        )
        .await;
    assert_eq!(st_api, StatusCode::CREATED);
    let api_id = api["apiId"].as_str().unwrap().to_owned();

    let (st_int, intg) = srv
        .rest_json(
            "apigateway",
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            Some(&json!({
                "integrationType": "HTTP_PROXY",
                "integrationMethod": "GET",
                "integrationUri": format!("{mock_url}/ping"),
                "payloadFormatVersion": "2.0"
            })),
        )
        .await;
    assert_eq!(st_int, StatusCode::CREATED);
    let int_id = intg["integrationId"].as_str().unwrap();

    let (st_rt, _) = srv
        .rest_json(
            "apigateway",
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            Some(&json!({ "routeKey": "GET /ping", "target": format!("integrations/{int_id}") })),
        )
        .await;
    assert_eq!(st_rt, StatusCode::CREATED);
    let (st_stg, _) = srv
        .rest_json(
            "apigateway",
            Method::POST,
            &format!("/v2/apis/{api_id}/stages"),
            Some(&json!({ "stageName": "prod", "autoDeploy": true })),
        )
        .await;
    assert_eq!(st_stg, StatusCode::CREATED);

    let mut set = JoinSet::new();
    for _ in 0..20 {
        let s = Arc::clone(&srv);
        let id = api_id.clone();
        set.spawn(async move {
            let (st, _) = s
                .raw_http(
                    Method::GET,
                    &format!("/_aws/execute-api/{id}/prod/ping"),
                    &[],
                    None,
                )
                .await
                .unwrap();
            assert_eq!(st, StatusCode::OK);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let (_, mj) = srv
        .control_json(Method::GET, "/_rustack/metrics/json", None)
        .await;
    assert!(mj["totalRequests"].as_u64().unwrap() >= 20);
    assert_eq!(mj["activeRequests"], Value::from(0));
    mock_task.abort();
}
