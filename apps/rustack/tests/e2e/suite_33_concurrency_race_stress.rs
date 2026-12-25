//! Suite 33: Concurrency, Race Conditions & Stress Isolation — Parallel Atomic Counters,
//! Disjoint BatchWrites, TransactWrite Conservation, S3 Versioning Races, SQS/FIFO/SNS/Kinesis
//! Fan-in, Cognito/KMS/SSM/Secrets/CloudWatch/Logs/SFN Concurrency & Snapshot/Clock Stability
//! (18 tests: e2e_451..e2e_468).

use std::{collections::HashSet, sync::Arc, time::Duration};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType, TransactWriteItem, Update, WriteRequest,
};
use aws_sdk_s3::{
    primitives::ByteStream,
    types::{BucketVersioningStatus, VersioningConfiguration},
};
use aws_sdk_sfn::types::StateMachineType;
use aws_sdk_sqs::types::QueueAttributeName;
use base64::Engine as _;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::task::JoinSet;

use super::harness::{TestServer, uid};

async fn create_simple_table(ddb: &aws_sdk_dynamodb::Client, name: &str) {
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
async fn e2e_451_concurrent_ddb_atomic_counter_32_writers_exact_sum() {
    let srv = Arc::new(TestServer::spawn().await);
    let table = uid("race-cnt");
    create_simple_table(&srv.ddb(), &table).await;

    srv.ddb()
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("counter".into()))
        .item("n", AttributeValue::N("0".into()))
        .send()
        .await
        .unwrap();

    let mut set = JoinSet::new();
    for _ in 0..32 {
        let s = Arc::clone(&srv);
        let t = table.clone();
        set.spawn(async move {
            s.ddb()
                .update_item()
                .table_name(&t)
                .key("pk", AttributeValue::S("counter".into()))
                .update_expression("SET n = n + :one")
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
        .table_name(&table)
        .key("pk", AttributeValue::S("counter".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(got.item().unwrap()["n"].as_n().unwrap(), "32");
}

#[tokio::test]
async fn e2e_452_concurrent_ddb_20_batch_writes_zero_lost_rows() {
    let srv = Arc::new(TestServer::spawn().await);
    let table = uid("race-bw");
    create_simple_table(&srv.ddb(), &table).await;

    let mut set = JoinSet::new();
    for worker in 0..20_u32 {
        let s = Arc::clone(&srv);
        let t = table.clone();
        set.spawn(async move {
            let mut reqs = Vec::with_capacity(5);
            for i in 0..5_u32 {
                let put = aws_sdk_dynamodb::types::PutRequest::builder()
                    .item("pk", AttributeValue::S(format!("w{worker}-k{i}")))
                    .item("val", AttributeValue::N(format!("{i}")))
                    .build()
                    .unwrap();
                reqs.push(WriteRequest::builder().put_request(put).build());
            }
            let out = s
                .ddb()
                .batch_write_item()
                .request_items(&t, reqs)
                .send()
                .await
                .unwrap();
            assert!(
                out.unprocessed_items()
                    .is_none_or(|m| m.get(&t).is_none_or(Vec::is_empty))
            );
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let scanned = srv.ddb().scan().table_name(&table).send().await.unwrap();
    assert_eq!(scanned.count(), 100);
}

#[tokio::test]
async fn e2e_453_concurrent_ddb_transact_write_transfers_conserve_total_balance() {
    let srv = Arc::new(TestServer::spawn().await);
    let table = uid("race-tx");
    create_simple_table(&srv.ddb(), &table).await;

    for (acct, bal) in [("acct-a", "1000"), ("acct-b", "1000")] {
        srv.ddb()
            .put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(acct.into()))
            .item("bal", AttributeValue::N(bal.into()))
            .send()
            .await
            .unwrap();
    }

    let mut set = JoinSet::new();
    for i in 0..16_u32 {
        let s = Arc::clone(&srv);
        let t = table.clone();
        set.spawn(async move {
            let (from, to) = if i % 2 == 0 {
                ("acct-a", "acct-b")
            } else {
                ("acct-b", "acct-a")
            };
            let u1 = Update::builder()
                .table_name(&t)
                .key("pk", AttributeValue::S(from.into()))
                .update_expression("SET bal = bal - :amt")
                .condition_expression("bal >= :amt")
                .expression_attribute_values(":amt", AttributeValue::N("10".into()))
                .build()
                .unwrap();
            let u2 = Update::builder()
                .table_name(&t)
                .key("pk", AttributeValue::S(to.into()))
                .update_expression("SET bal = bal + :amt")
                .expression_attribute_values(":amt", AttributeValue::N("10".into()))
                .build()
                .unwrap();
            // Even if a transient conflict occurs under contention, conservation must hold
            let _ = s
                .ddb()
                .transact_write_items()
                .transact_items(TransactWriteItem::builder().update(u1).build())
                .transact_items(TransactWriteItem::builder().update(u2).build())
                .send()
                .await;
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let a: i64 = srv
        .ddb()
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("acct-a".into()))
        .send()
        .await
        .unwrap()
        .item()
        .unwrap()["bal"]
        .as_n()
        .unwrap()
        .parse()
        .unwrap();
    let b: i64 = srv
        .ddb()
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("acct-b".into()))
        .send()
        .await
        .unwrap()
        .item()
        .unwrap()["bal"]
        .as_n()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(a + b, 2000, "conservation violated: a={a}, b={b}");
}

#[tokio::test]
async fn e2e_454_concurrent_s3_20_distinct_puts_list_exact_count() {
    let srv = Arc::new(TestServer::spawn().await);
    let bucket = uid("race-s3");
    srv.s3()
        .create_bucket()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();

    let mut set = JoinSet::new();
    for i in 0..20_u32 {
        let s = Arc::clone(&srv);
        let b = bucket.clone();
        set.spawn(async move {
            s.s3()
                .put_object()
                .bucket(&b)
                .key(format!("obj/{i:02}.txt"))
                .body(ByteStream::from(format!("payload-{i}").into_bytes()))
                .send()
                .await
                .unwrap();
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let listed = srv
        .s3()
        .list_objects_v2()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.contents().len(), 20);
}

#[tokio::test]
async fn e2e_455_concurrent_s3_16_versioned_puts_same_key_produce_16_unique_versions() {
    let srv = Arc::new(TestServer::spawn().await);
    let bucket = uid("race-ver");
    srv.s3()
        .create_bucket()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();
    srv.s3()
        .put_bucket_versioning()
        .bucket(&bucket)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Enabled)
                .build(),
        )
        .send()
        .await
        .unwrap();

    let mut set = JoinSet::new();
    for i in 0..16_u32 {
        let s = Arc::clone(&srv);
        let b = bucket.clone();
        set.spawn(async move {
            let out = s
                .s3()
                .put_object()
                .bucket(&b)
                .key("shared.txt")
                .body(ByteStream::from(format!("rev-{i}").into_bytes()))
                .send()
                .await
                .unwrap();
            out.version_id().unwrap().to_owned()
        });
    }
    let mut returned_ids = HashSet::new();
    while let Some(res) = set.join_next().await {
        returned_ids.insert(res.unwrap());
    }
    assert_eq!(returned_ids.len(), 16);

    let listed = srv
        .s3()
        .list_object_versions()
        .bucket(&bucket)
        .prefix("shared.txt")
        .send()
        .await
        .unwrap();
    assert_eq!(listed.versions().len(), 16);
}

#[tokio::test]
async fn e2e_456_concurrent_sqs_16_producers_and_4_consumers_receive_each_once() {
    let srv = Arc::new(TestServer::spawn().await);
    let q_url = srv
        .sqs()
        .create_queue()
        .queue_name(uid("race-sqs"))
        .attributes(QueueAttributeName::VisibilityTimeout, "30")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let mut producers = JoinSet::new();
    for i in 0..16_u32 {
        let s = Arc::clone(&srv);
        let u = q_url.clone();
        producers.spawn(async move {
            s.sqs()
                .send_message()
                .queue_url(&u)
                .message_body(format!("job-{i}"))
                .send()
                .await
                .unwrap();
        });
    }
    while let Some(res) = producers.join_next().await {
        res.unwrap();
    }

    let mut consumers = JoinSet::new();
    for _ in 0..4 {
        let s = Arc::clone(&srv);
        let u = q_url.clone();
        consumers.spawn(async move {
            let mut got = Vec::new();
            for _ in 0..8 {
                let recv = s
                    .sqs()
                    .receive_message()
                    .queue_url(&u)
                    .max_number_of_messages(5)
                    .send()
                    .await
                    .unwrap();
                let msgs = recv.messages();
                if msgs.is_empty() {
                    break;
                }
                for m in msgs {
                    got.push(m.body().unwrap().to_owned());
                    s.sqs()
                        .delete_message()
                        .queue_url(&u)
                        .receipt_handle(m.receipt_handle().unwrap())
                        .send()
                        .await
                        .unwrap();
                }
            }
            got
        });
    }

    let mut all = Vec::new();
    while let Some(res) = consumers.join_next().await {
        all.extend(res.unwrap());
    }
    assert_eq!(all.len(), 16, "expected 16 total deliveries, got {all:?}");
    let unique: HashSet<String> = all.into_iter().collect();
    assert_eq!(unique.len(), 16, "duplicate message delivery detected");
}

#[tokio::test]
async fn e2e_457_concurrent_sqs_fifo_4_groups_preserve_per_group_order() {
    let srv = Arc::new(TestServer::spawn().await);
    let q_url = srv
        .sqs()
        .create_queue()
        .queue_name(format!("{}.fifo", uid("race-fifo")))
        .attributes(QueueAttributeName::FifoQueue, "true")
        .attributes(QueueAttributeName::ContentBasedDeduplication, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // 4 concurrent workers, each sending 4 strictly ordered messages within its own group
    let mut producers = JoinSet::new();
    for g in 0..4_u32 {
        let s = Arc::clone(&srv);
        let u = q_url.clone();
        producers.spawn(async move {
            for seq in 0..4_u32 {
                s.sqs()
                    .send_message()
                    .queue_url(&u)
                    .message_group_id(format!("grp-{g}"))
                    .message_body(format!("grp-{g}:{seq}"))
                    .send()
                    .await
                    .unwrap();
            }
        });
    }
    while let Some(res) = producers.join_next().await {
        res.unwrap();
    }

    let mut per_group: std::collections::HashMap<String, Vec<u32>> =
        std::collections::HashMap::new();
    for _ in 0..24 {
        let recv = srv
            .sqs()
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        if recv.messages().is_empty() {
            break;
        }
        for m in recv.messages() {
            let body = m.body().unwrap();
            let (grp, seq) = body.split_once(':').unwrap();
            per_group
                .entry(grp.to_owned())
                .or_default()
                .push(seq.parse::<u32>().unwrap());
            srv.sqs()
                .delete_message()
                .queue_url(&q_url)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await
                .unwrap();
        }
    }

    assert_eq!(per_group.len(), 4);
    for g in 0..4_u32 {
        assert_eq!(per_group[&format!("grp-{g}")], vec![0, 1, 2, 3]);
    }
}

#[tokio::test]
async fn e2e_458_concurrent_sns_16_publishes_all_delivered_to_sqs() {
    let srv = Arc::new(TestServer::spawn().await);
    let q_url = srv
        .sqs()
        .create_queue()
        .queue_name(uid("race-sns-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = srv
        .sqs()
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let (st, top_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={}", uid("race-top")),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let topic_arn = extract_xml_tag(&top_xml, "TopicArn").unwrap();
    let enc_t: String = form_urlencoded::byte_serialize(topic_arn.as_bytes()).collect();
    let enc_q: String = form_urlencoded::byte_serialize(q_arn.as_bytes()).collect();
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=Subscribe&TopicArn={enc_t}&Protocol=sqs&Endpoint={enc_q}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let mut set = JoinSet::new();
    for i in 0..16_u32 {
        let s = Arc::clone(&srv);
        let et = enc_t.clone();
        set.spawn(async move {
            let (st, _) = s
                .form_rpc(
                    "sns",
                    &format!("Action=Publish&TopicArn={et}&Message=ev-{i}"),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let mut received = HashSet::new();
    for _ in 0..20 {
        let recv = srv
            .sqs()
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        for m in recv.messages() {
            let v: Value = serde_json::from_str(m.body().unwrap()).unwrap();
            received.insert(v["Message"].as_str().unwrap().to_owned());
            srv.sqs()
                .delete_message()
                .queue_url(&q_url)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await
                .unwrap();
        }
        if received.len() == 16 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(received.len(), 16);
}

#[tokio::test]
async fn e2e_459_concurrent_kinesis_16_put_records_across_2_shards_all_readable() {
    let srv = Arc::new(TestServer::spawn().await);
    let stream = uid("race-kin");
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 2 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let mut set = JoinSet::new();
    for i in 0..16_u32 {
        let s = Arc::clone(&srv);
        let st_name = stream.clone();
        set.spawn(async move {
            let data = base64::engine::general_purpose::STANDARD.encode(format!("rec-{i}"));
            let (st, _) = s
                .json_rpc(
                    "Kinesis_20131202.PutRecord",
                    &json!({
                        "StreamName": st_name,
                        "PartitionKey": format!("pk-{i}"),
                        "Data": data
                    }),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let (st, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": stream }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let shards = desc["StreamDescription"]["Shards"].as_array().unwrap();
    assert_eq!(shards.len(), 2);

    let mut payloads = HashSet::new();
    for sh in shards {
        let shard_id = sh["ShardId"].as_str().unwrap();
        let (_, iter_v) = srv
            .json_rpc(
                "Kinesis_20131202.GetShardIterator",
                &json!({
                    "StreamName": stream,
                    "ShardId": shard_id,
                    "ShardIteratorType": "TRIM_HORIZON"
                }),
            )
            .await;
        let it = iter_v["ShardIterator"].as_str().unwrap();
        let (_, recs) = srv
            .json_rpc(
                "Kinesis_20131202.GetRecords",
                &json!({ "ShardIterator": it, "Limit": 100 }),
            )
            .await;
        for r in recs["Records"].as_array().unwrap() {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(r["Data"].as_str().unwrap())
                .unwrap();
            payloads.insert(String::from_utf8(raw).unwrap());
        }
    }
    assert_eq!(payloads.len(), 16);
}

#[tokio::test]
async fn e2e_460_concurrent_cognito_12_signups_and_logins_issue_independent_jwts() {
    let srv = Arc::new(TestServer::spawn().await);
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("race-cog") }),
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

    let mut set = JoinSet::new();
    for i in 0..12_u32 {
        let s = Arc::clone(&srv);
        let pid = pool_id.clone();
        let cid = client_id.clone();
        set.spawn(async move {
            let user = format!("user-{i}");
            let (st1, _) = s
                .json_rpc(
                    "AWSCognitoIdentityProviderService.SignUp",
                    &json!({ "ClientId": cid, "Username": user, "Password": "Password1!" }),
                )
                .await;
            assert_eq!(st1, StatusCode::OK);
            let (st2, _) = s
                .json_rpc(
                    "AWSCognitoIdentityProviderService.AdminConfirmSignUp",
                    &json!({ "UserPoolId": pid, "Username": user }),
                )
                .await;
            assert_eq!(st2, StatusCode::OK);
            let (st3, auth) = s
                .json_rpc(
                    "AWSCognitoIdentityProviderService.InitiateAuth",
                    &json!({
                        "ClientId": cid,
                        "AuthFlow": "USER_PASSWORD_AUTH",
                        "AuthParameters": { "USERNAME": user, "PASSWORD": "Password1!" }
                    }),
                )
                .await;
            assert_eq!(st3, StatusCode::OK);
            let access = auth["AuthenticationResult"]["AccessToken"]
                .as_str()
                .unwrap()
                .to_owned();
            let (st4, me) = s
                .json_rpc(
                    "AWSCognitoIdentityProviderService.GetUser",
                    &json!({ "AccessToken": access }),
                )
                .await;
            assert_eq!(st4, StatusCode::OK);
            assert_eq!(me["Username"].as_str().unwrap(), user);
            access
        });
    }

    let mut tokens = HashSet::new();
    while let Some(res) = set.join_next().await {
        tokens.insert(res.unwrap());
    }
    assert_eq!(tokens.len(), 12);
}

#[tokio::test]
async fn e2e_461_concurrent_kms_16_encrypt_decrypt_across_2_cmks_zero_corruption() {
    let srv = Arc::new(TestServer::spawn().await);
    let (_, k1) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let (_, k2) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let id1 = k1["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let id2 = k2["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let arn1 = k1["KeyMetadata"]["Arn"].as_str().unwrap().to_owned();
    let arn2 = k2["KeyMetadata"]["Arn"].as_str().unwrap().to_owned();

    let mut set = JoinSet::new();
    for i in 0..16_u32 {
        let s = Arc::clone(&srv);
        let (kid, expected_arn) = if i % 2 == 0 {
            (id1.clone(), arn1.clone())
        } else {
            (id2.clone(), arn2.clone())
        };
        set.spawn(async move {
            let msg = format!("secret-payload-{i}");
            let pt_b64 = base64::engine::general_purpose::STANDARD.encode(&msg);
            let (st1, enc) = s
                .json_rpc(
                    "TrentService.Encrypt",
                    &json!({ "KeyId": kid, "Plaintext": pt_b64 }),
                )
                .await;
            assert_eq!(st1, StatusCode::OK);
            let ct = enc["CiphertextBlob"].as_str().unwrap();
            let (st2, dec) = s
                .json_rpc("TrentService.Decrypt", &json!({ "CiphertextBlob": ct }))
                .await;
            assert_eq!(st2, StatusCode::OK);
            let out = base64::engine::general_purpose::STANDARD
                .decode(dec["Plaintext"].as_str().unwrap())
                .unwrap();
            assert_eq!(String::from_utf8(out).unwrap(), msg);
            assert_eq!(dec["KeyId"].as_str().unwrap(), expected_arn);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }
}

#[tokio::test]
async fn e2e_462_concurrent_ssm_16_overwrites_version_monotonically_reaches_16() {
    let srv = Arc::new(TestServer::spawn().await);
    let param = format!("/race/{}", uid("p"));

    let mut set = JoinSet::new();
    for i in 0..16_u32 {
        let s = Arc::clone(&srv);
        let p = param.clone();
        set.spawn(async move {
            let (st, res) = s
                .json_rpc(
                    "AmazonSSM.PutParameter",
                    &json!({
                        "Name": p,
                        "Type": "String",
                        "Value": format!("v-{i}"),
                        "Overwrite": true
                    }),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
            res["Version"].as_u64().unwrap()
        });
    }
    let mut versions = HashSet::new();
    while let Some(res) = set.join_next().await {
        versions.insert(res.unwrap());
    }
    assert_eq!(versions.len(), 16);
    assert_eq!(*versions.iter().max().unwrap(), 16);
}

#[tokio::test]
async fn e2e_463_concurrent_secrets_manager_16_put_secret_values_all_versions_clean() {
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
    for i in 0..16_u32 {
        let s = Arc::clone(&srv);
        let n = name.clone();
        set.spawn(async move {
            let (st, out) = s
                .json_rpc(
                    "secretsmanager.PutSecretValue",
                    &json!({
                        "SecretId": n,
                        "SecretString": format!("rev-{i}"),
                        "VersionStages": [format!("STAGE_{i}")]
                    }),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
            out["VersionId"].as_str().unwrap().to_owned()
        });
    }
    let mut vids = HashSet::new();
    while let Some(res) = set.join_next().await {
        vids.insert(res.unwrap());
    }
    assert_eq!(vids.len(), 16);

    let (st, listed) = srv
        .json_rpc(
            "secretsmanager.ListSecretVersionIds",
            &json!({ "SecretId": name, "IncludeDeprecated": true }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(listed["Versions"].as_array().unwrap().len() >= 16);
}

#[tokio::test]
async fn e2e_464_concurrent_cloudwatch_16_put_metric_data_exact_sum_and_count() {
    let srv = Arc::new(TestServer::spawn().await);
    let ns = uid("RaceNS");

    let mut set = JoinSet::new();
    for _ in 0..16 {
        let s = Arc::clone(&srv);
        let n = ns.clone();
        set.spawn(async move {
            let (st, _) = s
                .form_rpc(
                    "monitoring",
                    &format!(
                        "Action=PutMetricData&Namespace={n}&MetricData.member.1.\
                         MetricName=Requests&MetricData.member.1.Value=1"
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
                "Action=GetMetricStatistics&Namespace={ns}&MetricName=Requests&\
                 StartTime=2020-01-01T00:00:00Z&EndTime=2099-01-01T00:00:00Z&Period=3600&\
                 Statistics.member.1=Sum&Statistics.member.2=SampleCount"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        xml.contains("<Sum>16") && xml.contains("<SampleCount>16"),
        "xml={xml}"
    );
}

#[tokio::test]
async fn e2e_465_concurrent_logs_16_put_log_events_across_4_streams_all_filtered() {
    let srv = Arc::new(TestServer::spawn().await);
    let group = format!("/race/{}", uid("lg"));
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    for s_idx in 0..4 {
        let (st, _) = srv
            .json_rpc(
                "Logs_20140328.CreateLogStream",
                &json!({ "logGroupName": group, "logStreamName": format!("s-{s_idx}") }),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mut set = JoinSet::new();
    for i in 0..16_u32 {
        let s = Arc::clone(&srv);
        let g = group.clone();
        set.spawn(async move {
            let (st, _) = s
                .json_rpc(
                    "Logs_20140328.PutLogEvents",
                    &json!({
                        "logGroupName": g,
                        "logStreamName": format!("s-{}", i % 4),
                        "logEvents": [{ "timestamp": now_ms + i64::from(i), "message": format!("RACE_EVT_{i}") }]
                    }),
                )
                .await;
            assert_eq!(st, StatusCode::OK);
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let (st, filtered) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({ "logGroupName": group, "filterPattern": "RACE_EVT_" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(filtered["events"].as_array().unwrap().len(), 16);
}

#[tokio::test]
async fn e2e_466_concurrent_sfn_16_executions_all_succeed_with_isolated_outputs() {
    let srv = Arc::new(TestServer::spawn().await);
    let def = json!({
        "StartAt": "PassVal",
        "States": {
            "PassVal": {
                "Type": "Pass",
                "Parameters": {
                    "echo.$": "$.id"
                },
                "End": true
            }
        }
    })
    .to_string();
    let sm_arn = srv
        .sfn()
        .create_state_machine()
        .name(uid("race-sfn"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .r#type(StateMachineType::Standard)
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let mut set = JoinSet::new();
    for i in 0..16_u32 {
        let s = Arc::clone(&srv);
        let arn = sm_arn.clone();
        set.spawn(async move {
            let exec_arn = s
                .sfn()
                .start_execution()
                .state_machine_arn(&arn)
                .name(format!("exec-{i}"))
                .input(json!({ "id": i }).to_string())
                .send()
                .await
                .unwrap()
                .execution_arn()
                .to_owned();
            for _ in 0..40 {
                let d = s
                    .sfn()
                    .describe_execution()
                    .execution_arn(&exec_arn)
                    .send()
                    .await
                    .unwrap();
                if d.status().as_str() == "SUCCEEDED" {
                    let out: Value = serde_json::from_str(d.output().unwrap()).unwrap();
                    assert_eq!(out["echo"].as_u64().unwrap(), u64::from(i));
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("execution exec-{i} timed out");
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }
}

#[tokio::test]
async fn e2e_467_concurrent_ddb_and_s3_writes_during_hot_snapshot_no_deadlock_clean_restore() {
    let srv = Arc::new(TestServer::spawn().await);
    let table = uid("snap-tbl");
    let bucket = uid("snap-bkt");
    create_simple_table(&srv.ddb(), &table).await;
    srv.s3()
        .create_bucket()
        .bucket(&bucket)
        .send()
        .await
        .unwrap();

    // Seed baseline item that must exist in snapshot
    srv.ddb()
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("baseline".into()))
        .send()
        .await
        .unwrap();

    let s_w = Arc::clone(&srv);
    let t_w = table.clone();
    let b_w = bucket.clone();
    let writer = tokio::spawn(async move {
        for i in 0..12_u32 {
            s_w.ddb()
                .put_item()
                .table_name(&t_w)
                .item("pk", AttributeValue::S(format!("k-{i}")))
                .send()
                .await
                .unwrap();
            s_w.s3()
                .put_object()
                .bucket(&b_w)
                .key(format!("f-{i}.txt"))
                .body(ByteStream::from_static(b"ok"))
                .send()
                .await
                .unwrap();
        }
    });

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/midflight/take",
            &[],
            None,
        )
        .await
        .unwrap();
    assert!(st.is_success());
    writer.await.unwrap();

    // Mutate after snapshot, then restore
    srv.ddb()
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("post-snap".into()))
        .send()
        .await
        .unwrap();

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/midflight/restore",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    assert!(
        srv.ddb()
            .get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("baseline".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
    assert!(
        srv.ddb()
            .get_item()
            .table_name(&table)
            .key("pk", AttributeValue::S("post-snap".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
}

#[tokio::test]
async fn e2e_468_concurrent_simclock_advances_alongside_ddb_and_sqs_reads_lock_free_stability() {
    let srv = Arc::new(TestServer::spawn().await);
    let table = uid("clk-tbl");
    create_simple_table(&srv.ddb(), &table).await;
    let q_url = srv
        .sqs()
        .create_queue()
        .queue_name(uid("clk-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let mut set = JoinSet::new();
    for _ in 0..8 {
        let s = Arc::clone(&srv);
        set.spawn(async move {
            for _ in 0..4 {
                s.advance_clock(10, false).await;
            }
        });
    }
    for i in 0..8_u32 {
        let s = Arc::clone(&srv);
        let t = table.clone();
        let u = q_url.clone();
        set.spawn(async move {
            s.ddb()
                .put_item()
                .table_name(&t)
                .item("pk", AttributeValue::S(format!("k-{i}")))
                .send()
                .await
                .unwrap();
            let _ = s
                .sqs()
                .receive_message()
                .queue_url(&u)
                .send()
                .await
                .unwrap();
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let (st, clk_b) = srv
        .raw_http(Method::GET, "/_rustack/clock", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let clk: Value = serde_json::from_slice(&clk_b).unwrap();
    assert_eq!(clk["offsetMs"].as_i64().unwrap(), 320_000);
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_owned())
}
