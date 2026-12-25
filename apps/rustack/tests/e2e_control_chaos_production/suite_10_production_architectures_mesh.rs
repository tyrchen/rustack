//! Suite 10: 21 distinct realistic multi-service production architecture scenarios (4-8 AWS
//! services each). Tests e2e_1534 through e2e_1554 (21 orthogonal tests).

use std::{net::TcpListener as StdTcpListener, process::Stdio, time::Duration};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType, Put,
    ScalarAttributeType, StreamSpecification, StreamViewType, TimeToLiveSpecification,
    TransactWriteItem, Update,
};
use aws_sdk_s3::{
    primitives::ByteStream,
    types::{
        Event as S3Event, NotificationConfiguration, QueueConfiguration, RestoreRequest,
        StorageClass,
    },
};
use aws_sdk_sqs::types::QueueAttributeName;
use base64::Engine as _;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::process::Command;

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

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_owned())
}

async fn poll_sqs_one(sqs: &aws_sdk_sqs::Client, url: &str) -> Option<String> {
    for _ in 0..30 {
        let rx = sqs.receive_message().queue_url(url).send().await.unwrap();
        if let Some(m) = rx.messages().first() {
            let body = m.body().unwrap_or("").to_owned();
            let _ = sqs
                .delete_message()
                .queue_url(url)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await;
            return Some(body);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

async fn wait_sfn_done(sfn: &aws_sdk_sfn::Client, arn: &str) -> Value {
    for _ in 0..60 {
        let d = sfn
            .describe_execution()
            .execution_arn(arn)
            .send()
            .await
            .unwrap();
        let st = d.status().as_str();
        if st == "SUCCEEDED" || st == "FAILED" {
            return json!({
                "status": st,
                "output": d.output().unwrap_or("")
            });
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    panic!("SFN execution {arn} timed out");
}

#[tokio::test]
async fn e2e_1534_arch_order_saga_with_compensation_inventory_rollback_and_audit() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let sqs = srv.sqs();
    let sfn = srv.sfn();

    let inv_tbl = uid("saga-inv");
    create_table(&ddb, &inv_tbl).await;
    let qn = uid("saga-comp-q");
    let qurl = sqs
        .create_queue()
        .queue_name(&qn)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let log_grp = format!("/saga/{}", uid("audit"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": log_grp }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogStream",
            &json!({ "logGroupName": log_grp, "logStreamName": "s1" }),
        )
        .await;

    // SFN Saga: ReserveInventory (DDB Put) -> ChargePayment (Fail) -> Catch -> Rollback (DDB Put
    // status=ROLLED_BACK + SQS notify)
    let def = json!({
        "StartAt": "ReserveInventory",
        "States": {
            "ReserveInventory": {
                "Type": "Task",
                "Resource": "arn:aws:states:::dynamodb:putItem",
                "Parameters": {
                    "TableName": inv_tbl,
                    "Item": { "pk": { "S": "ord-99" }, "state": { "S": "RESERVED" } }
                },
                "Next": "ChargePayment"
            },
            "ChargePayment": {
                "Type": "Task",
                "Resource": "arn:aws:states:::dynamodb:getItem",
                "Parameters": {
                    "TableName": "missing-payments-table",
                    "Key": { "pk": { "S": "ord-99" } }
                },
                "Catch": [{ "ErrorEquals": ["States.ALL"], "Next": "CompensateInventory" }],
                "End": true
            },
            "CompensateInventory": {
                "Type": "Task",
                "Resource": "arn:aws:states:::dynamodb:putItem",
                "Parameters": {
                    "TableName": inv_tbl,
                    "Item": { "pk": { "S": "ord-99" }, "state": { "S": "COMPENSATED" } }
                },
                "Next": "NotifyCompensation"
            },
            "NotifyCompensation": {
                "Type": "Task",
                "Resource": "arn:aws:states:::sqs:sendMessage",
                "Parameters": { "QueueUrl": qurl, "MessageBody": "ord-99:COMPENSATED" },
                "End": true
            }
        }
    });

    let sm = sfn
        .create_state_machine()
        .name(uid("saga-sm"))
        .definition(def.to_string())
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap();
    let ex = sfn
        .start_execution()
        .state_machine_arn(sm.state_machine_arn())
        .input("{}")
        .send()
        .await
        .unwrap();
    let res = wait_sfn_done(&sfn, ex.execution_arn()).await;
    assert_eq!(res["status"], Value::String("SUCCEEDED".into()));

    // Verify DDB compensation + SQS notification + write CW Logs audit record.
    let item = ddb
        .get_item()
        .table_name(&inv_tbl)
        .key("pk", AttributeValue::S("ord-99".into()))
        .send()
        .await
        .unwrap()
        .item()
        .cloned()
        .unwrap();
    assert_eq!(item["state"].as_s().unwrap(), "COMPENSATED");
    let msg = poll_sqs_one(&sqs, &qurl).await.expect("compensation msg");
    assert_eq!(msg, "ord-99:COMPENSATED");

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let (st_l, _) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": log_grp,
                "logStreamName": "s1",
                "logEvents": [{ "timestamp": now_ms, "message": msg }]
            }),
        )
        .await;
    assert_eq!(st_l, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1535_arch_iot_telemetry_kinesis_ddb_cw_metric_alarm_sns_sqs() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let sqs = srv.sqs();

    // 1. Setup Kinesis + DDB + SNS -> SQS + CW Alarm
    let stream = uid("iot-kin");
    let _ = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 1 }),
        )
        .await;
    let tbl = uid("iot-ddb");
    create_table(&ddb, &tbl).await;
    let qn = uid("iot-alert-q");
    let qurl = sqs
        .create_queue()
        .queue_name(&qn)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={}", uid("iot-top")),
        )
        .await;
    let topic_arn = extract_xml_tag(&top_xml, "TopicArn").unwrap();
    let qarn = format!("arn:aws:sqs:us-east-1:000000000000:{qn}");
    let _ = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={}&Protocol=sqs&Endpoint={}",
                topic_arn.replace(':', "%3A"),
                qarn.replace(':', "%3A")
            ),
        )
        .await;
    let ns = uid("IoT");
    let alarm = uid("OverTemp");
    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&AlarmName={alarm}&Namespace={ns}&MetricName=TempC&\
                 Statistic=Maximum&Period=60&EvaluationPeriods=1&Threshold=80&\
                 ComparisonOperator=GreaterThanThreshold&AlarmActions.member.1={}",
                topic_arn.replace(':', "%3A")
            ),
        )
        .await;

    // 2. Device ingests telemetry into Kinesis
    let payload = json!({ "device": "dev-42", "temp": 95.5 }).to_string();
    let _ = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": stream,
                "PartitionKey": "dev-42",
                "Data": base64::engine::general_purpose::STANDARD.encode(&payload)
            }),
        )
        .await;

    // 3. Consumer reads Kinesis -> updates DDB -> publishes CW metric breaching 80C
    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": stream }),
        )
        .await;
    let sid = desc["StreamDescription"]["Shards"][0]["ShardId"]
        .as_str()
        .unwrap();
    let (_, it) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({ "StreamName": stream, "ShardId": sid, "ShardIteratorType": "TRIM_HORIZON" }),
        )
        .await;
    let (_, recs) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": it["ShardIterator"] }),
        )
        .await;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(recs["Records"][0]["Data"].as_str().unwrap())
        .unwrap();
    let ev: Value = serde_json::from_slice(&raw).unwrap();

    ddb.put_item()
        .table_name(&tbl)
        .item(
            "pk",
            AttributeValue::S(ev["device"].as_str().unwrap().into()),
        )
        .item("temp", AttributeValue::N(ev["temp"].to_string()))
        .send()
        .await
        .unwrap();
    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricData&Namespace={ns}&MetricData.member.1.MetricName=TempC&\
                 MetricData.member.1.Value={}",
                ev["temp"]
            ),
        )
        .await;

    let alert = poll_sqs_one(&sqs, &qurl)
        .await
        .expect("alarm SNS->SQS alert");
    assert!(alert.contains(&alarm) || alert.contains("ALARM"), "{alert}");
}

#[tokio::test]
async fn e2e_1536_arch_multitenant_saas_cognito_apigw_jwt_namespaced_ddb_and_s3() {
    let (mock_url, _, mock_task) =
        spawn_mock_http_server(|_| (200, vec![], r#"{"authorized":true}"#.to_owned())).await;
    let srv = TestServer::spawn().await;

    // 1. Cognito UserPool + user login -> JWT
    let (_, pool) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPool",
            &json!({ "PoolName": uid("saas-pool") }),
        )
        .await;
    let pid = pool["UserPool"]["Id"].as_str().unwrap();
    let (_, cl) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.CreateUserPoolClient",
            &json!({ "UserPoolId": pid, "ClientName": "web" }),
        )
        .await;
    let cid = cl["UserPoolClient"]["ClientId"].as_str().unwrap();
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.SignUp",
            &json!({ "ClientId": cid, "Username": "acme-admin", "Password": "Password1!" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.AdminConfirmSignUp",
            &json!({ "UserPoolId": pid, "Username": "acme-admin" }),
        )
        .await;
    let (_, auth) = srv
        .json_rpc(
            "AWSCognitoIdentityProviderService.InitiateAuth",
            &json!({
                "ClientId": cid,
                "AuthFlow": "USER_PASSWORD_AUTH",
                "AuthParameters": { "USERNAME": "acme-admin", "PASSWORD": "Password1!" }
            }),
        )
        .await;
    let jwt = auth["AuthenticationResult"]["IdToken"].as_str().unwrap();

    // 2. API Gateway v2 HTTP API with JWT authorizer
    let (_, api) = srv
        .rest_json(
            "apigateway",
            Method::POST,
            "/v2/apis",
            Some(&json!({ "name": uid("saas-api"), "protocolType": "HTTP" })),
        )
        .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, authz) = srv
        .rest_json(
            "apigateway",
            Method::POST,
            &format!("/v2/apis/{api_id}/authorizers"),
            Some(&json!({
                "name": "cog-jwt",
                "authorizerType": "JWT",
                "identitySource": ["$request.header.Authorization"],
                "jwtConfiguration": {
                    "audience": [cid],
                    "issuer": format!("{}/{pid}", srv.endpoint)
                }
            })),
        )
        .await;
    let authz_id = authz["authorizerId"].as_str().unwrap();
    let (_, intg) = srv
        .rest_json(
            "apigateway",
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            Some(&json!({
                "integrationType": "HTTP_PROXY",
                "integrationMethod": "GET",
                "integrationUri": format!("{mock_url}/tenant"),
                "payloadFormatVersion": "2.0"
            })),
        )
        .await;
    let _ = srv
        .rest_json(
            "apigateway",
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            Some(&json!({
                "routeKey": "GET /tenant",
                "authorizationType": "JWT",
                "authorizerId": authz_id,
                "target": format!("integrations/{}", intg["integrationId"].as_str().unwrap())
            })),
        )
        .await;
    let _ = srv
        .rest_json(
            "apigateway",
            Method::POST,
            &format!("/v2/apis/{api_id}/stages"),
            Some(&json!({ "stageName": "v1", "autoDeploy": true })),
        )
        .await;

    let (st_unauth, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/v1/tenant"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);
    let (st_ok, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/v1/tenant"),
            &[("authorization", &format!("Bearer {jwt}"))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);

    // 3. Tenant-isolated DDB & S3 write
    let _ = srv
        .json_rpc_with_headers(
            "DynamoDB_20120810.CreateTable",
            &json!({
                "TableName": "records",
                "BillingMode": "PAY_PER_REQUEST",
                "AttributeDefinitions": [{ "AttributeName": "pk", "AttributeType": "S" }],
                "KeySchema": [{ "AttributeName": "pk", "KeyType": "HASH" }]
            }),
            &[("x-rustack-namespace", "acme")],
        )
        .await;
    let _ = srv
        .raw_http(
            Method::PUT,
            "/docs",
            &[("x-rustack-namespace", "acme")],
            None,
        )
        .await
        .unwrap();
    let (_, ns) = srv
        .control_json(Method::GET, "/_rustack/namespaces", None)
        .await;
    assert!(ns.to_string().contains("acme"));
    mock_task.abort();
}

#[tokio::test]
async fn e2e_1537_arch_encrypted_secrets_rotation_kms_secrets_ssm_eventbridge_sqs() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let qn = uid("rot-q");
    let qurl = sqs
        .create_queue()
        .queue_name(&qn)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let rule = uid("rot-rule");
    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({
                "Name": rule,
                "EventPattern": json!({ "source": ["sec.rotator"] }).to_string(),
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

    // 1. KMS CMK encrypts rotated DB password
    let (_, key) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = key["KeyMetadata"]["KeyId"].as_str().unwrap();
    let new_pw = "RotatedP@ss2026!";
    let (_, enc) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({
                "KeyId": kid,
                "Plaintext": base64::engine::general_purpose::STANDARD.encode(new_pw),
                "EncryptionContext": { "service": "billing" }
            }),
        )
        .await;
    let blob = enc["CiphertextBlob"].as_str().unwrap();

    // 2. Store in Secrets Manager & SSM SecureString
    let sec_name = uid("db-prod");
    let _ = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({ "Name": sec_name, "SecretString": blob }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": "/prod/db/cipher", "Type": "SecureString", "Value": blob, "KeyId": kid }),
        )
        .await;

    // 3. Emit EventBridge rotation event -> SQS subscriber fetches & decrypts
    let _ = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({
                "Entries": [{
                    "Source": "sec.rotator",
                    "DetailType": "SecretRotated",
                    "Detail": json!({ "secret": sec_name }).to_string()
                }]
            }),
        )
        .await;
    let ev = poll_sqs_one(&sqs, &qurl).await.expect("rotation event");
    assert!(ev.contains(&sec_name));

    let (_, fetched) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": sec_name }),
        )
        .await;
    let (_, dec) = srv
        .json_rpc(
            "TrentService.Decrypt",
            &json!({
                "CiphertextBlob": fetched["SecretString"],
                "EncryptionContext": { "service": "billing" }
            }),
        )
        .await;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(dec["Plaintext"].as_str().unwrap())
        .unwrap();
    assert_eq!(String::from_utf8(raw).unwrap(), new_pw);
}

#[tokio::test]
async fn e2e_1538_arch_s3_media_pipeline_event_sqs_ddb_catalog_and_cloudfront_invalidation() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let sqs = srv.sqs();
    let ddb = srv.ddb();

    let in_bkt = uid("media-in");
    let out_bkt = uid("media-out");
    let catalog = uid("media-cat");
    let qn = uid("media-q");
    s3.create_bucket().bucket(&in_bkt).send().await.unwrap();
    s3.create_bucket().bucket(&out_bkt).send().await.unwrap();
    create_table(&ddb, &catalog).await;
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

    // Wire S3 -> SQS event notification
    s3.put_bucket_notification_configuration()
        .bucket(&in_bkt)
        .notification_configuration(
            NotificationConfiguration::builder()
                .queue_configurations(
                    QueueConfiguration::builder()
                        .queue_arn(&qarn)
                        .events(S3Event::S3ObjectCreatedPut)
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();

    // Create CloudFront distribution fronting output bucket
    let cf_xml = format!(
        r#"<DistributionConfig xmlns="http://cloudfront.amazonaws.com/doc/2020-05-31/">
            <CallerReference>ref-1</CallerReference>
            <Comment>media-cdn</Comment>
            <Enabled>true</Enabled>
            <Origins>
                <Quantity>1</Quantity>
                <Items>
                    <Origin>
                        <Id>s3-origin</Id>
                        <DomainName>{out_bkt}.s3.amazonaws.com</DomainName>
                        <S3OriginConfig><OriginAccessIdentity/></S3OriginConfig>
                    </Origin>
                </Items>
            </Origins>
            <DefaultCacheBehavior>
                <TargetOriginId>s3-origin</TargetOriginId>
                <ViewerProtocolPolicy>allow-all</ViewerProtocolPolicy>
                <MinTTL>0</MinTTL>
                <ForwardedValues><QueryString>false</QueryString><Cookies><Forward>none</Forward></Cookies></ForwardedValues>
            </DefaultCacheBehavior>
        </DistributionConfig>"#
    );
    let (st_cf, cf_resp) = srv
        .raw_http(
            Method::POST,
            "/2020-05-31/distribution",
            &[
                ("content-type", "application/xml"),
                (
                    "authorization",
                    "AWS4-HMAC-SHA256 Credential=test/20260101/us-east-1/cloudfront/aws4_request, \
                     SignedHeaders=host, Signature=00",
                ),
            ],
            Some(Bytes::from(cf_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_cf, StatusCode::CREATED);
    let dist_id = extract_xml_tag(&String::from_utf8_lossy(&cf_resp), "Id").unwrap();

    // Upload raw asset -> S3 event hits SQS -> worker writes transcoded asset, updates DDB,
    // invalidates CloudFront
    s3.put_object()
        .bucket(&in_bkt)
        .key("raw/hero.png")
        .body(ByteStream::from_static(b"PNG-DATA"))
        .send()
        .await
        .unwrap();
    let notif = poll_sqs_one(&sqs, &qurl).await.expect("S3->SQS event");
    assert!(notif.contains("raw/hero.png"), "{notif}");

    s3.put_object()
        .bucket(&out_bkt)
        .key("cdn/hero.webp")
        .body(ByteStream::from_static(b"WEBP-OPTIMIZED"))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&catalog)
        .item("pk", AttributeValue::S("hero".into()))
        .item("cdnKey", AttributeValue::S("cdn/hero.webp".into()))
        .send()
        .await
        .unwrap();

    let inv_xml = r#"<InvalidationBatch xmlns="http://cloudfront.amazonaws.com/doc/2020-05-31/">
        <Paths><Quantity>1</Quantity><Items><Path>/cdn/hero.webp</Path></Items></Paths>
        <CallerReference>inv-1</CallerReference>
    </InvalidationBatch>"#;
    let (st_inv, _) = srv
        .raw_http(
            Method::POST,
            &format!("/2020-05-31/distribution/{dist_id}/invalidation"),
            &[
                ("content-type", "application/xml"),
                (
                    "authorization",
                    "AWS4-HMAC-SHA256 Credential=test/20260101/us-east-1/cloudfront/aws4_request, \
                     SignedHeaders=host, Signature=00",
                ),
            ],
            Some(Bytes::from_static(inv_xml.as_bytes())),
        )
        .await
        .unwrap();
    assert_eq!(st_inv, StatusCode::CREATED);
}

#[tokio::test]
async fn e2e_1539_arch_eventbridge_dlq_recovery_and_ddb_reconciliation() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let ddb = srv.ddb();

    let bus = uid("dr-bus");
    let _ = srv
        .json_rpc("AWSEvents.CreateEventBus", &json!({ "Name": bus }))
        .await;
    let qn = uid("dr-q");
    let qurl = sqs
        .create_queue()
        .queue_name(&qn)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let rule = uid("dr-rule");
    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({
                "Name": rule,
                "EventBusName": bus,
                "EventPattern": json!({ "source": ["dr.orders"] }).to_string(),
                "State": "ENABLED"
            }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({
                "Rule": rule,
                "EventBusName": bus,
                "Targets": [{ "Id": "t1", "Arn": format!("arn:aws:sqs:us-east-1:000000000000:{qn}") }]
            }),
        )
        .await;

    // Archive events on custom bus
    let (_, desc_bus) = srv
        .json_rpc("AWSEvents.DescribeEventBus", &json!({ "Name": bus }))
        .await;
    let bus_arn = desc_bus["Arn"].as_str().unwrap();
    let (st_arc, _) = srv
        .json_rpc(
            "AWSEvents.CreateArchive",
            &json!({ "ArchiveName": uid("dr-arc"), "EventSourceArn": bus_arn }),
        )
        .await;
    assert_eq!(st_arc, StatusCode::OK);

    // Emit event -> verify SQS delivery -> reconcile into DDB
    let _ = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({
                "Entries": [{
                    "EventBusName": bus,
                    "Source": "dr.orders",
                    "DetailType": "OrderPlaced",
                    "Detail": json!({ "orderId": "o-55" }).to_string()
                }]
            }),
        )
        .await;
    let msg = poll_sqs_one(&sqs, &qurl).await.expect("event delivered");
    assert!(msg.contains("o-55"));

    let tbl = uid("dr-recon");
    create_table(&ddb, &tbl).await;
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("o-55".into()))
        .item("reconciled", AttributeValue::Bool(true))
        .send()
        .await
        .unwrap();
    assert!(
        ddb.get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S("o-55".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_some()
    );
}

#[tokio::test]
async fn e2e_1540_arch_ses_transactional_campaign_templates_s3_and_logs_audit() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let ddb = srv.ddb();

    let (st_v, _) = srv
        .form_rpc(
            "email",
            "Action=VerifyEmailIdentity&EmailAddress=noreply@shop.test",
        )
        .await;
    assert_eq!(st_v, StatusCode::OK);

    let (st_s, xml) = srv
        .form_rpc(
            "email",
            "Action=SendEmail&Source=noreply@shop.test&Destination.ToAddresses.member.1=buyer@\
             shop.test&Message.Subject.Data=OrderConfirmed&Message.Body.Text.\
             Data=Thanks+for+order+77",
        )
        .await;
    assert_eq!(st_s, StatusCode::OK);
    let msg_id = extract_xml_tag(&xml, "MessageId").expect("SES MessageId");

    // Record in DDB, archive MIME summary in S3, emit CW Logs audit
    let tbl = uid("ses-camp");
    let bkt = uid("ses-arc");
    let grp = format!("/ses/{}", uid("audit"));
    create_table(&ddb, &tbl).await;
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": grp }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogStream",
            &json!({ "logGroupName": grp, "logStreamName": "s" }),
        )
        .await;

    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S(msg_id.clone()))
        .item("recipient", AttributeValue::S("buyer@shop.test".into()))
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key(format!("sent/{msg_id}.txt"))
        .body(ByteStream::from_static(b"Thanks for order 77"))
        .send()
        .await
        .unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": grp,
                "logStreamName": "s",
                "logEvents": [{ "timestamp": now_ms, "message": format!("SENT {msg_id}") }]
            }),
        )
        .await;

    let (_, filtered) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({ "logGroupName": grp, "filterPattern": "SENT" }),
        )
        .await;
    assert_eq!(filtered["events"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn e2e_1541_arch_cw_logs_metric_filter_alarm_sns_sqs_incident_paging() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let pager_q = uid("pager-q");
    let audit_q = uid("audit-q");
    let pager_url = sqs
        .create_queue()
        .queue_name(&pager_q)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let audit_url = sqs
        .create_queue()
        .queue_name(&audit_q)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={}", uid("inc-top")),
        )
        .await;
    let topic_arn = extract_xml_tag(&top_xml, "TopicArn").unwrap();
    for q in [&pager_q, &audit_q] {
        let qarn = format!("arn:aws:sqs:us-east-1:000000000000:{q}");
        let _ = srv
            .form_rpc(
                "sns",
                &format!(
                    "Action=Subscribe&TopicArn={}&Protocol=sqs&Endpoint={}",
                    topic_arn.replace(':', "%3A"),
                    qarn.replace(':', "%3A")
                ),
            )
            .await;
    }

    let grp = format!("/app/{}", uid("prod"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": grp }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogStream",
            &json!({ "logGroupName": grp, "logStreamName": "web" }),
        )
        .await;
    let ns = uid("AppErr");
    let (st_mf, _) = srv
        .json_rpc(
            "Logs_20140328.PutMetricFilter",
            &json!({
                "logGroupName": grp,
                "filterName": "err-count",
                "filterPattern": "ERROR",
                "metricTransformations": [{
                    "metricName": "Errors",
                    "metricNamespace": ns,
                    "metricValue": "1"
                }]
            }),
        )
        .await;
    assert_eq!(st_mf, StatusCode::OK);

    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&AlarmName={}&Namespace={ns}&MetricName=Errors&\
                 Statistic=Sum&Period=60&EvaluationPeriods=1&Threshold=1&\
                 ComparisonOperator=GreaterThanOrEqualToThreshold&AlarmActions.member.1={}",
                uid("ErrAlarm"),
                topic_arn.replace(':', "%3A")
            ),
        )
        .await;

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let (st_le, _) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": grp,
                "logStreamName": "web",
                "logEvents": [
                    { "timestamp": now_ms + 1, "message": "ERROR database connection lost" },
                    { "timestamp": now_ms + 2, "message": "ERROR retry exhausted" }
                ]
            }),
        )
        .await;
    assert_eq!(st_le, StatusCode::OK);
    // Publish observed error count to CW to trigger alarm fanout.
    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricData&Namespace={ns}&MetricData.member.1.MetricName=Errors&\
                 MetricData.member.1.Value=2"
            ),
        )
        .await;

    assert!(poll_sqs_one(&sqs, &pager_url).await.is_some());
    assert!(poll_sqs_one(&sqs, &audit_url).await.is_some());
}

#[tokio::test]
async fn e2e_1542_arch_sfn_map_fanout_writing_ddb_sqs_and_s3_artifacts() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let sqs = srv.sqs();
    let s3 = srv.s3();
    let sfn = srv.sfn();

    let tbl = uid("map-ddb");
    let bkt = uid("map-s3");
    let qn = uid("map-sqs");
    create_table(&ddb, &tbl).await;
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    let qurl = sqs
        .create_queue()
        .queue_name(&qn)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let def = json!({
        "StartAt": "FanoutOrders",
        "States": {
            "FanoutOrders": {
                "Type": "Map",
                "ItemsPath": "$.orders",
                "ItemProcessor": {
                    "StartAt": "SaveDdb",
                    "States": {
                        "SaveDdb": {
                            "Type": "Task",
                            "Resource": "arn:aws:states:::dynamodb:putItem",
                            "Parameters": {
                                "TableName": tbl,
                                "Item": { "pk": { "S.$": "$.id" } }
                            },
                            "ResultPath": null,
                            "Next": "Enqueue"
                        },
                        "Enqueue": {
                            "Type": "Task",
                            "Resource": "arn:aws:states:::sqs:sendMessage",
                            "Parameters": { "QueueUrl": qurl, "MessageBody.$": "$.id" },
                            "End": true
                        }
                    }
                },
                "End": true
            }
        }
    });

    let sm = sfn
        .create_state_machine()
        .name(uid("map-sm"))
        .definition(def.to_string())
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap();
    let ex = sfn
        .start_execution()
        .state_machine_arn(sm.state_machine_arn())
        .input(json!({ "orders": [{"id":"m1"},{"id":"m2"},{"id":"m3"},{"id":"m4"}] }).to_string())
        .send()
        .await
        .unwrap();
    let res = wait_sfn_done(&sfn, ex.execution_arn()).await;
    assert_eq!(res["status"], Value::String("SUCCEEDED".into()));
    assert_eq!(ddb.scan().table_name(&tbl).send().await.unwrap().count(), 4);

    // Archive batch summary in S3.
    s3.put_object()
        .bucket(&bkt)
        .key("summary.json")
        .body(ByteStream::from(
            res["output"].as_str().unwrap().as_bytes().to_vec(),
        ))
        .send()
        .await
        .unwrap();
    assert!(
        s3.head_object()
            .bucket(&bkt)
            .key("summary.json")
            .send()
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn e2e_1543_arch_zero_trust_iam_enforce_sts_assume_role_kms_encryption_context() {
    let srv = TestServer::spawn_with(&["--iam-mode", "enforce"], &[]).await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/iam/policies",
            Some(&json!({
                "name": "zero-trust-kms",
                "document": {
                    "Version": "2012-10-17",
                    "Statement": [{
                        "Effect": "Allow",
                        "Action": ["sts:*", "kms:CreateKey", "kms:Encrypt", "kms:Decrypt"],
                        "Resource": "*"
                    }]
                }
            })),
        )
        .await;

    let (st_sts, xml) = srv
        .form_rpc(
            "sts",
            "Action=AssumeRole&RoleArn=arn:aws:iam::000000000000:role/crypto&RoleSessionName=zt",
        )
        .await;
    assert_eq!(st_sts, StatusCode::OK);
    let ak = extract_xml_tag(&xml, "AccessKeyId").unwrap();
    let tok = extract_xml_tag(&xml, "SessionToken").unwrap();
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={ak}/20260101/us-east-1/kms/aws4_request, \
         SignedHeaders=host, Signature=00"
    );

    let (st_k, key) = srv
        .json_rpc_with_headers(
            "TrentService.CreateKey",
            &json!({}),
            &[("authorization", &auth), ("x-amz-security-token", &tok)],
        )
        .await;
    assert_eq!(st_k, StatusCode::OK);
    let kid = key["KeyMetadata"]["KeyId"].as_str().unwrap();

    let b64 = base64::engine::general_purpose::STANDARD.encode("classified");
    let (st_e, enc) = srv
        .json_rpc_with_headers(
            "TrentService.Encrypt",
            &json!({ "KeyId": kid, "Plaintext": b64, "EncryptionContext": { "tenant": "t1" } }),
            &[("authorization", &auth), ("x-amz-security-token", &tok)],
        )
        .await;
    assert_eq!(st_e, StatusCode::OK);

    // Wrong EncryptionContext fails, exact context succeeds.
    let (st_bad, _) = srv
        .json_rpc_with_headers(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": enc["CiphertextBlob"], "EncryptionContext": { "tenant": "t2" } }),
            &[("authorization", &auth), ("x-amz-security-token", &tok)],
        )
        .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);

    let (st_good, dec) = srv
        .json_rpc_with_headers(
            "TrentService.Decrypt",
            &json!({ "CiphertextBlob": enc["CiphertextBlob"], "EncryptionContext": { "tenant": "t1" } }),
            &[("authorization", &auth), ("x-amz-security-token", &tok)],
        )
        .await;
    assert_eq!(st_good, StatusCode::OK);
    assert_eq!(dec["Plaintext"], Value::String(b64));

    let (_, audit) = srv
        .control_json(Method::GET, "/_rustack/iam/audit", None)
        .await;
    assert_eq!(audit["denied"], Value::from(0));
}

#[tokio::test]
async fn e2e_1544_arch_chaos_game_day_drill_repro_export_reset_reload_verify() {
    let srv = TestServer::spawn_with(&["--enable-faults", "--chaos-seed", "9001"], &[]).await;
    let _ = srv
        .control_json(
            Method::PUT,
            "/_rustack/physics",
            Some(&json!({ "profile": "aws_realistic" })),
        )
        .await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults/scenarios",
            Some(&json!({
                "seed": 9001,
                "rules": [
                    { "service": "dynamodb", "operation": "ListTables", "action": { "type": "error", "code": "ServiceUnavailable", "statusCode": 503 } },
                    { "service": "s3", "operation": "ListBuckets", "action": { "type": "error", "code": "SlowDown", "statusCode": 503 } }
                ]
            })),
        )
        .await;
    assert!(srv.ddb().list_tables().send().await.is_err());
    assert!(srv.s3().list_buckets().send().await.is_err());

    let (_, bundle) = srv
        .control_json(Method::GET, "/_rustack/repro/export", None)
        .await;
    let _ = srv
        .control_json(Method::DELETE, "/_rustack/faults", None)
        .await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/admin/reset", None)
        .await;
    assert!(srv.ddb().list_tables().send().await.is_ok());

    let (st, loaded) = srv
        .control_json(Method::POST, "/_rustack/repro/load", Some(&bundle))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(loaded["installedFaults"], Value::from(2));
    assert!(srv.ddb().list_tables().send().await.is_err());
    assert!(srv.s3().list_buckets().send().await.is_err());
}

#[tokio::test]
async fn e2e_1545_arch_finops_ci_regression_gate_baseline_spike_diff_what_if_and_wa_report() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let tbl = uid("gate-t");
    let bkt = uid("gate-b");
    create_table(&ddb, &tbl).await;
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("seed".into()))
        .send()
        .await
        .unwrap();

    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/finops/baseline",
            Some(&json!({ "label": "main" })),
        )
        .await;

    // Expensive regression: repeated full Scans + large S3 egress.
    for i in 0..10 {
        ddb.put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S(format!("k{i}")))
            .item("blob", AttributeValue::S("Z".repeat(2048)))
            .send()
            .await
            .unwrap();
    }
    for _ in 0..5 {
        let _ = ddb.scan().table_name(&tbl).send().await.unwrap();
    }
    s3.put_object()
        .bucket(&bkt)
        .key("dump.bin")
        .body(ByteStream::from(vec![b'E'; 65_536]))
        .send()
        .await
        .unwrap();
    for _ in 0..4 {
        let _ = s3
            .get_object()
            .bucket(&bkt)
            .key("dump.bin")
            .send()
            .await
            .unwrap()
            .body
            .collect()
            .await
            .unwrap();
    }

    let (_, diff) = srv
        .control_json(Method::GET, "/_rustack/finops/diff", None)
        .await;
    assert!(diff["deltaMonthlyUsd"].as_f64().unwrap() > 0.0);
    let (_, wi) = srv
        .control_json(Method::GET, "/_rustack/finops/what-if", None)
        .await;
    assert!(!wi["scenarios"].as_array().unwrap().is_empty());
    let (_, wa) = srv
        .control_json(Method::GET, "/_rustack/report/well-architected", None)
        .await;
    assert_eq!(wa["finopsDiff"]["baselineLabel"], "main");
}

#[tokio::test]
async fn e2e_1546_arch_blue_green_migration_hot_snapshot_diff_and_instant_rollback() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();

    let tbl = uid("bg-users");
    let bkt = uid("bg-cfg");
    create_table(&ddb, &tbl).await;
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("u1".into()))
        .item("schema", AttributeValue::S("v1".into()))
        .send()
        .await
        .unwrap();
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("config.json")
        .body(ByteStream::from_static(br#"{"release":"blue"}"#))
        .send()
        .await
        .unwrap();
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": "/release/active", "Type": "String", "Value": "blue", "Overwrite": true }),
        )
        .await;

    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/blue/take", None)
        .await;

    // Run green migration across DDB + S3 + SSM.
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("u1".into()))
        .item("schema", AttributeValue::S("v2-broken".into()))
        .send()
        .await
        .unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("config.json")
        .body(ByteStream::from_static(br#"{"release":"green"}"#))
        .send()
        .await
        .unwrap();
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": "/release/active", "Type": "String", "Value": "green", "Overwrite": true }),
        )
        .await;
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/green/take", None)
        .await;

    // Diff confirms changes across both DDB and S3.
    let (_, diff) = srv
        .control_json(Method::GET, "/_rustack/snapshots/hot/blue/diff/green", None)
        .await;
    assert_eq!(
        diff["dynamodbTableDiffs"][0]["modifiedItems"],
        Value::from(1)
    );
    assert_eq!(
        diff["s3BucketDiffs"][0]["modifiedKeys"],
        json!(["config.json"])
    );

    // Instant rollback to blue restores DDB + S3 + SSM atomically.
    let _ = srv
        .control_json(Method::POST, "/_rustack/snapshots/hot/blue/restore", None)
        .await;
    let item = ddb
        .get_item()
        .table_name(&tbl)
        .key("pk", AttributeValue::S("u1".into()))
        .send()
        .await
        .unwrap()
        .item()
        .cloned()
        .unwrap();
    assert_eq!(item["schema"].as_s().unwrap(), "v1");
    let cfg = s3
        .get_object()
        .bucket(&bkt)
        .key("config.json")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(cfg.as_ref(), br#"{"release":"blue"}"#);
    let (_, ssm) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": "/release/active" }),
        )
        .await;
    assert_eq!(ssm["Parameter"]["Value"], Value::String("blue".into()));
}

#[tokio::test]
async fn e2e_1547_arch_multi_region_gray_failure_failover_with_az_isolation() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let tbl = uid("failover-log");
    create_table(&ddb, &tbl).await;

    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "region": "us-east-1",
                "az": "us-east-1a",
                "action": { "type": "error", "code": "ServiceUnavailable", "statusCode": 503 }
            })),
        )
        .await;

    let auth = "AWS4-HMAC-SHA256 Credential=test/20260101/us-east-1/dynamodb/aws4_request, \
                SignedHeaders=host, Signature=00";
    let (st_a, _) = srv
        .json_rpc_with_headers(
            "DynamoDB_20120810.PutItem",
            &json!({ "TableName": tbl, "Item": { "pk": { "S": "req1" } } }),
            &[("authorization", auth), ("x-rustack-az", "us-east-1a")],
        )
        .await;
    assert_eq!(st_a, StatusCode::SERVICE_UNAVAILABLE);

    // Client fails over to healthy AZ us-east-1b and emits failover metric.
    let (st_b, _) = srv
        .json_rpc_with_headers(
            "DynamoDB_20120810.PutItem",
            &json!({ "TableName": tbl, "Item": { "pk": { "S": "req1" }, "az": { "S": "us-east-1b" } } }),
            &[("authorization", auth), ("x-rustack-az", "us-east-1b")],
        )
        .await;
    assert_eq!(st_b, StatusCode::OK);
    let (st_cw, _) = srv
        .form_rpc(
            "monitoring",
            "Action=PutMetricData&Namespace=Failover&MetricData.member.1.MetricName=AzShift&\
             MetricData.member.1.Value=1",
        )
        .await;
    assert_eq!(st_cw, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1548_arch_ddb_streams_cdc_to_s3_lake_and_sqs_downstream() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let sqs = srv.sqs();

    let tbl = uid("cdc-tbl");
    let bkt = uid("cdc-lake");
    let qurl = sqs
        .create_queue()
        .queue_name(uid("cdc-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    s3.create_bucket().bucket(&bkt).send().await.unwrap();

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
                .stream_view_type(StreamViewType::NewAndOldImages)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    let sarn = created
        .table_description()
        .unwrap()
        .latest_stream_arn()
        .unwrap()
        .to_owned();

    // INSERT, MODIFY, REMOVE lifecycle
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("c1".into()))
        .item("v", AttributeValue::N("1".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("c1".into()))
        .item("v", AttributeValue::N("2".into()))
        .send()
        .await
        .unwrap();
    ddb.delete_item()
        .table_name(&tbl)
        .key("pk", AttributeValue::S("c1".into()))
        .send()
        .await
        .unwrap();

    let (_, desc) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.DescribeStream",
            &json!({ "StreamArn": sarn }),
        )
        .await;
    let sid = desc["StreamDescription"]["Shards"][0]["ShardId"]
        .as_str()
        .unwrap();
    let (_, it) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetShardIterator",
            &json!({ "StreamArn": sarn, "ShardId": sid, "ShardIteratorType": "TRIM_HORIZON" }),
        )
        .await;
    let (_, recs) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetRecords",
            &json!({ "ShardIterator": it["ShardIterator"] }),
        )
        .await;
    let events: Vec<&str> = recs["Records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["eventName"].as_str().unwrap())
        .collect();
    assert_eq!(events, vec!["INSERT", "MODIFY", "REMOVE"]);

    // Archive CDC batch to S3 & notify SQS
    s3.put_object()
        .bucket(&bkt)
        .key("cdc/batch-001.json")
        .body(ByteStream::from(recs.to_string().into_bytes()))
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&qurl)
        .message_body("cdc/batch-001.json")
        .send()
        .await
        .unwrap();
    assert_eq!(
        poll_sqs_one(&sqs, &qurl).await.as_deref(),
        Some("cdc/batch-001.json")
    );
}

#[tokio::test]
async fn e2e_1549_arch_fifo_payment_ledger_idempotency_ddb_tx_and_simclock_dedup() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let ddb = srv.ddb();

    let qn = format!("{}.fifo", uid("pay-fifo"));
    let qurl = sqs
        .create_queue()
        .queue_name(&qn)
        .attributes(QueueAttributeName::FifoQueue, "true")
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let ledger = uid("pay-ledger");
    create_table(&ddb, &ledger).await;
    ddb.put_item()
        .table_name(&ledger)
        .item("pk", AttributeValue::S("alice".into()))
        .item("bal", AttributeValue::N("500".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&ledger)
        .item("pk", AttributeValue::S("bob".into()))
        .item("bal", AttributeValue::N("100".into()))
        .send()
        .await
        .unwrap();

    // Send duplicate payment commands with same deduplicationId -> FIFO delivers exactly once.
    for _ in 0..3 {
        sqs.send_message()
            .queue_url(&qurl)
            .message_group_id("alice")
            .message_deduplication_id("tx-100")
            .message_body(json!({ "tx": "tx-100", "amount": 150 }).to_string())
            .send()
            .await
            .unwrap();
    }

    let rx = sqs
        .receive_message()
        .queue_url(&qurl)
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap();
    assert_eq!(rx.messages().len(), 1);
    let cmd: Value = serde_json::from_str(rx.messages()[0].body().unwrap()).unwrap();
    let amt = cmd["amount"].as_i64().unwrap().to_string();

    ddb.transact_write_items()
        .transact_items(
            TransactWriteItem::builder()
                .update(
                    Update::builder()
                        .table_name(&ledger)
                        .key("pk", AttributeValue::S("alice".into()))
                        .update_expression("SET bal = bal - :a")
                        .expression_attribute_values(":a", AttributeValue::N(amt.clone()))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .transact_items(
            TransactWriteItem::builder()
                .update(
                    Update::builder()
                        .table_name(&ledger)
                        .key("pk", AttributeValue::S("bob".into()))
                        .update_expression("SET bal = bal + :a")
                        .expression_attribute_values(":a", AttributeValue::N(amt))
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .transact_items(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&ledger)
                        .item("pk", AttributeValue::S("idem#tx-100".into()))
                        .condition_expression("attribute_not_exists(pk)")
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();

    let alice = ddb
        .get_item()
        .table_name(&ledger)
        .key("pk", AttributeValue::S("alice".into()))
        .send()
        .await
        .unwrap()
        .item()
        .cloned()
        .unwrap();
    let bob = ddb
        .get_item()
        .table_name(&ledger)
        .key("pk", AttributeValue::S("bob".into()))
        .send()
        .await
        .unwrap()
        .item()
        .cloned()
        .unwrap();
    assert_eq!(alice["bal"].as_n().unwrap(), "350");
    assert_eq!(bob["bal"].as_n().unwrap(), "250");
}

#[tokio::test]
async fn e2e_1550_arch_scheduled_ttl_cleanup_and_glacier_archival_lifecycle() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let sqs = srv.sqs();

    let (_, clk) = srv
        .control_json(Method::POST, "/_rustack/clock/freeze", None)
        .await;
    let now_s = clk["nowMs"].as_i64().unwrap() / 1000;

    let tbl = uid("sess-ttl");
    create_table(&ddb, &tbl).await;
    ddb.update_time_to_live()
        .table_name(&tbl)
        .time_to_live_specification(
            TimeToLiveSpecification::builder()
                .attribute_name("ttl")
                .enabled(true)
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("s1".into()))
        .item("ttl", AttributeValue::N((now_s + 1800).to_string()))
        .send()
        .await
        .unwrap();

    let bkt = uid("arch-bkt");
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("cold/2026.tar")
        .storage_class(StorageClass::Glacier)
        .body(ByteStream::from_static(b"archive"))
        .send()
        .await
        .unwrap();
    s3.restore_object()
        .bucket(&bkt)
        .key("cold/2026.tar")
        .restore_request(RestoreRequest::builder().days(1).build())
        .send()
        .await
        .unwrap();

    let qn = uid("clean-q");
    let qurl = sqs
        .create_queue()
        .queue_name(&qn)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let rule = uid("clean-r");
    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": rule, "ScheduleExpression": "rate(1 hour)", "State": "ENABLED" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{ "Id": "t1", "Arn": format!("arn:aws:sqs:us-east-1:000000000000:{qn}") }] }),
        )
        .await;

    // +1 hour: session TTL reaped, scheduled cleanup rule fires, Glacier restore still warm!
    let adv = srv.advance_clock(3650, true).await;
    assert!(adv["reapedTtlItems"].as_u64().unwrap() >= 1);
    assert!(adv["scheduledRulesFired"].as_u64().unwrap() >= 1);
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("cold/2026.tar")
            .send()
            .await
            .is_ok()
    );
    assert!(poll_sqs_one(&sqs, &qurl).await.is_some());

    // +2 more days: Glacier restore expires!
    srv.advance_clock(2 * 86_400, false).await;
    assert!(
        s3.get_object()
            .bucket(&bkt)
            .key("cold/2026.tar")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_1551_arch_distributed_trace_propagation_across_s3_sqs_ddb_and_otlp_export() {
    let srv = TestServer::spawn().await;
    let trace_id = "abcdef0123456789abcdef0123456789";
    let tp = format!("00-{trace_id}-1111222233334444-01");

    // 3 hops across S3, SQS, and DDB sharing exact W3C traceId.
    let (st1, _) = srv
        .raw_http(Method::GET, "/", &[("traceparent", &tp)], None)
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);
    let (st2, _) = srv
        .json_rpc_with_headers("AmazonSQS.ListQueues", &json!({}), &[("traceparent", &tp)])
        .await;
    assert_eq!(st2, StatusCode::OK);
    let (st3, _) = srv
        .json_rpc_with_headers(
            "DynamoDB_20120810.ListTables",
            &json!({}),
            &[("traceparent", &tp)],
        )
        .await;
    assert_eq!(st3, StatusCode::OK);

    let (_, tr) = srv
        .control_json(
            Method::GET,
            &format!("/_rustack/traces?traceId={trace_id}"),
            None,
        )
        .await;
    let spans = tr["spans"].as_array().unwrap();
    assert_eq!(spans.len(), 3);
    let svcs: std::collections::BTreeSet<&str> = spans
        .iter()
        .map(|s| s["service"].as_str().unwrap())
        .collect();
    assert_eq!(svcs, ["dynamodb", "s3", "sqs"].into_iter().collect());

    let (_, otlp) = srv
        .control_json(
            Method::GET,
            &format!("/_rustack/traces?format=otlp&traceId={trace_id}"),
            None,
        )
        .await;
    assert_eq!(
        otlp["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[cfg(unix)]
#[tokio::test]
async fn e2e_1552_arch_cold_snapshot_disaster_recovery_with_cli_deploy_and_restart() {
    let snap_dir = TempDir::new().unwrap();
    let tpl_dir = TempDir::new().unwrap();
    let tbl = uid("dr-stack-t");
    let bkt = uid("dr-stack-b");

    let spawn_one = |dir: &std::path::Path| {
        let dir = dir.to_path_buf();
        async move {
            let port = StdTcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let host = format!("127.0.0.1:{port}");
            let ep = format!("http://{host}");
            let data = TempDir::new().unwrap();
            let child = Command::new(env!("CARGO_BIN_EXE_rustack"))
                .args(["--snapshot", "dr-gold"])
                .env("GATEWAY_LISTEN", &host)
                .env("DATA_DIR", data.path())
                .env("RUSTACK_SNAPSHOT_DIR", &dir)
                .env("LOG_LEVEL", "warn")
                .kill_on_drop(true)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            for _ in 0..80 {
                if tokio::net::TcpStream::connect(&host).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    return (child, ep, data);
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            panic!("server failed to bind");
        }
    };

    let (mut c1, ep1, _d1) = spawn_one(snap_dir.path()).await;
    let tpl = tpl_dir.path().join("dr.yaml");
    tokio::fs::write(
        &tpl,
        format!(
            "Resources:\n  T:\n    Type: AWS::DynamoDB::Table\n    Properties:\n      TableName: \
             {tbl}\n      BillingMode: PAY_PER_REQUEST\n      AttributeDefinitions:\n        - \
             AttributeName: pk\n          AttributeType: S\n      KeySchema:\n        - \
             AttributeName: pk\n          KeyType: HASH\n  B:\n    Type: AWS::S3::Bucket\n    \
             Properties:\n      BucketName: {bkt}\n  P:\n    Type: AWS::SSM::Parameter\n    \
             Properties:\n      Name: /dr/version\n      Type: String\n      Value: gold-1\n"
        ),
    )
    .await
    .unwrap();
    let dep = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args(["deploy", tpl.to_str().unwrap(), "--endpoint", &ep1])
        .output()
        .await
        .unwrap();
    assert!(dep.status.success(), "deploy failed: {dep:?}");

    // Stop server 1 cleanly with SIGTERM so cold snapshot persists.
    let pid = i32::try_from(c1.id().unwrap()).unwrap();
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGTERM,
    )
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(8), c1.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );

    // Boot server 2 from cold snapshot and verify deployed stack exists.
    let (mut c2, ep2, _d2) = spawn_one(snap_dir.path()).await;
    let ddb2 = aws_sdk_dynamodb::Client::from_conf(
        aws_sdk_dynamodb::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new("us-east-1"))
            .endpoint_url(&ep2)
            .credentials_provider(aws_credential_types::Credentials::new(
                "t", "t", None, None, "dr",
            ))
            .build(),
    );
    let s3_2 = aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::Config::builder()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new("us-east-1"))
            .endpoint_url(&ep2)
            .force_path_style(true)
            .credentials_provider(aws_credential_types::Credentials::new(
                "t", "t", None, None, "dr",
            ))
            .build(),
    );
    assert!(
        ddb2.list_tables()
            .send()
            .await
            .unwrap()
            .table_names()
            .contains(&tbl)
    );
    assert!(
        s3_2.list_buckets()
            .send()
            .await
            .unwrap()
            .buckets()
            .iter()
            .any(|b| b.name() == Some(bkt.as_str()))
    );
    let _ = c2.start_kill();
}

#[tokio::test]
async fn e2e_1553_arch_apigw_sqs_dlq_circuit_breaker_under_chaos_load() {
    let (mock_url, _, mock_task) =
        spawn_mock_http_server(|_| (200, vec![], r#"{"accepted":true}"#.to_owned())).await;
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let sqs = srv.sqs();

    let tbl = uid("cb-orders");
    create_table(&ddb, &tbl).await;
    let dlq_url = sqs
        .create_queue()
        .queue_name(uid("cb-dlq"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // Setup APIGW route -> mock ingress
    let (_, api) = srv
        .rest_json(
            "apigateway",
            Method::POST,
            "/v2/apis",
            Some(&json!({ "name": uid("cb-api"), "protocolType": "HTTP" })),
        )
        .await;
    let api_id = api["apiId"].as_str().unwrap();
    let (_, intg) = srv
        .rest_json(
            "apigateway",
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            Some(&json!({
                "integrationType": "HTTP_PROXY",
                "integrationMethod": "POST",
                "integrationUri": format!("{mock_url}/ingest"),
                "payloadFormatVersion": "2.0"
            })),
        )
        .await;
    let _ = srv
        .rest_json(
            "apigateway",
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            Some(&json!({ "routeKey": "POST /ingest", "target": format!("integrations/{}", intg["integrationId"].as_str().unwrap()) })),
        )
        .await;
    let _ = srv
        .rest_json(
            "apigateway",
            Method::POST,
            &format!("/v2/apis/{api_id}/stages"),
            Some(&json!({ "stageName": "prod", "autoDeploy": true })),
        )
        .await;

    // Inject 100% DDB PutItem outage -> circuit breaker diverts failed writes to SQS DLQ
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/faults",
            Some(&json!({
                "service": "dynamodb",
                "operation": "PutItem",
                "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
            })),
        )
        .await;

    for i in 0..4 {
        let (st, _) = srv
            .raw_http(
                Method::POST,
                &format!("/_aws/execute-api/{api_id}/prod/ingest"),
                &[],
                Some(Bytes::from(format!("ord-{i}"))),
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
        if ddb
            .put_item()
            .table_name(&tbl)
            .item("pk", AttributeValue::S(format!("ord-{i}")))
            .send()
            .await
            .is_err()
        {
            sqs.send_message()
                .queue_url(&dlq_url)
                .message_body(format!("ord-{i}"))
                .send()
                .await
                .unwrap();
        }
    }

    // Clear chaos -> drain DLQ into DDB
    let _ = srv
        .control_json(Method::DELETE, "/_rustack/faults", None)
        .await;
    let mut drained = 0;
    for _ in 0..10 {
        let rx = sqs
            .receive_message()
            .queue_url(&dlq_url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        if rx.messages().is_empty() {
            break;
        }
        for m in rx.messages() {
            ddb.put_item()
                .table_name(&tbl)
                .item("pk", AttributeValue::S(m.body().unwrap().into()))
                .send()
                .await
                .unwrap();
            sqs.delete_message()
                .queue_url(&dlq_url)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await
                .unwrap();
            drained += 1;
        }
    }
    assert_eq!(drained, 4);
    assert_eq!(ddb.scan().table_name(&tbl).send().await.unwrap().count(), 4);
    mock_task.abort();
}

#[tokio::test]
async fn e2e_1554_arch_full_observability_mesh_health_lifecycle_metrics_traces_finops_ui() {
    let srv = TestServer::spawn().await;
    let _ = srv
        .control_json(
            Method::POST,
            "/_rustack/recorder",
            Some(&json!({ "enabled": true })),
        )
        .await;
    let ddb = srv.ddb();
    let s3 = srv.s3();
    let sqs = srv.sqs();

    // Exercise 8 AWS services in one realistic session.
    let tbl = uid("obs-t");
    let bkt = uid("obs-b");
    let qn = uid("obs-q");
    create_table(&ddb, &tbl).await;
    ddb.put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("o1".into()))
        .send()
        .await
        .unwrap();
    s3.create_bucket().bucket(&bkt).send().await.unwrap();
    s3.put_object()
        .bucket(&bkt)
        .key("k")
        .body(ByteStream::from_static(b"data"))
        .send()
        .await
        .unwrap();
    let qurl = sqs
        .create_queue()
        .queue_name(&qn)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    sqs.send_message()
        .queue_url(&qurl)
        .message_body("hi")
        .send()
        .await
        .unwrap();
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": "/obs/p", "Type": "String", "Value": "1" }),
        )
        .await;
    let _ = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": format!("/obs/{}", uid("g")) }),
        )
        .await;
    let _ = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={}", uid("obs-top")),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({ "Entries": [{ "Source": "obs", "DetailType": "d", "Detail": "{}" }] }),
        )
        .await;

    // Cross-check all 10 control-plane introspection endpoints agree cleanly.
    let (st_h, health) = srv
        .control_json(Method::GET, "/_localstack/health", None)
        .await;
    assert_eq!(st_h, StatusCode::OK);
    assert_eq!(health["ready"], Value::Bool(true));

    let (st_l, lc) = srv
        .control_json(Method::GET, "/_rustack/lifecycle", None)
        .await;
    assert_eq!(st_l, StatusCode::OK);
    assert_eq!(lc["closed"], Value::Bool(true));

    let (st_p, prom) = srv
        .raw_http(Method::GET, "/_rustack/metrics", &[], None)
        .await
        .unwrap();
    assert_eq!(st_p, StatusCode::OK);
    assert!(String::from_utf8_lossy(&prom).contains("rustack_dynamodb_items 1"));

    let (st_mj, mj) = srv
        .control_json(Method::GET, "/_rustack/metrics/json", None)
        .await;
    assert_eq!(st_mj, StatusCode::OK);
    assert!(mj["totalRequests"].as_u64().unwrap() >= 10);

    let (st_tr, tr) = srv
        .control_json(Method::GET, "/_rustack/traces?limit=50", None)
        .await;
    assert_eq!(st_tr, StatusCode::OK);
    assert!(tr["buffered"].as_u64().unwrap() >= 10);

    let (st_fin, fin) = srv
        .control_json(Method::GET, "/_rustack/finops/report", None)
        .await;
    assert_eq!(st_fin, StatusCode::OK);
    assert!(fin["totalObservedUsd"].as_f64().unwrap() > 0.0);

    let (st_wa, wa) = srv
        .control_json(Method::GET, "/_rustack/report/well-architected", None)
        .await;
    assert_eq!(st_wa, StatusCode::OK);
    assert!(wa["trafficSummary"]["totalRequests"].as_u64().unwrap() >= 10);

    let (st_hg, hg) = srv
        .control_json(Method::GET, "/_rustack/health/guard", None)
        .await;
    assert_eq!(st_hg, StatusCode::OK);
    assert_eq!(hg["internalOverloadTotal"], Value::from(0));

    let (_, br_ddb) = srv
        .control_json(Method::GET, "/_rustack/browse/dynamodb", None)
        .await;
    assert_eq!(br_ddb["tableCount"], Value::from(1));
    let (_, br_s3) = srv
        .control_json(Method::GET, "/_rustack/browse/s3", None)
        .await;
    assert_eq!(br_s3["bucketCount"], Value::from(1));
    let (_, br_sqs) = srv
        .control_json(Method::GET, "/_rustack/browse/sqs", None)
        .await;
    assert_eq!(br_sqs["queueCount"], Value::from(1));

    let (st_ui, ui_b) = srv
        .raw_http(Method::GET, "/_rustack/ui", &[], None)
        .await
        .unwrap();
    assert_eq!(st_ui, StatusCode::OK);
    assert!(!ui_b.is_empty());
}
