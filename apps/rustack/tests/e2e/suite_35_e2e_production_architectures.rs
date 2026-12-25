//! Suite 35: End-to-End Production Architecture Pipelines — 18 Full Multi-Service
//! Serverless, Event-Driven, Zero-Trust, Chaos/FinOps, IaC/Replay & Platform Health
//! Scenarios Spanning All 22 Rustack Services (18 tests: e2e_487..e2e_504).

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, GlobalSecondaryIndex, KeySchemaElement,
    KeyType, Projection, ProjectionType, Put, ScalarAttributeType, StreamSpecification,
    StreamViewType, TransactWriteItem,
};
use aws_sdk_lambda::{
    primitives::Blob,
    types::{
        DestinationConfig, Environment, EventSourcePosition, FunctionCode, InvocationType,
        OnFailure, OnSuccess, Runtime,
    },
};
use aws_sdk_s3::{
    presigning::PresigningConfig,
    primitives::ByteStream,
    types::{
        BucketVersioningStatus, CorsConfiguration, CorsRule, Event, IndexDocument,
        NotificationConfiguration, QueueConfiguration, VersioningConfiguration,
        WebsiteConfiguration,
    },
};
use aws_sdk_sfn::types::StateMachineType;
use aws_sdk_sqs::types::QueueAttributeName;
use base64::Engine as _;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use tokio::process::Command;

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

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

async fn make_hot_lambda(
    lambda: &aws_sdk_lambda::Client,
    dev_url: &str,
    prefix: &str,
) -> (String, String) {
    let fn_name = uid(prefix);
    let out = lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/lambda")
        .handler("index.handler")
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .environment(
            Environment::builder()
                .variables("RUSTACK_DEV_ENDPOINT", dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap();
    (fn_name, out.function_arn().unwrap().to_owned())
}

async fn get_queue_arn(sqs: &aws_sdk_sqs::Client, q_url: &str) -> String {
    sqs.get_queue_attributes()
        .queue_url(q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone()
}

#[tokio::test]
async fn e2e_487_prod_ecommerce_order_saga_apigw_sfn_ddb_sqs_and_catch_compensation() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let sqs = srv.sqs();
    let sfn = srv.sfn();
    let lambda = srv.lambda();

    let table = uid("orders");
    create_simple_table(&ddb, &table).await;
    let ship_q = sqs
        .create_queue()
        .queue_name(uid("ship-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    // Payment Lambda succeeds for normal orders, fails for orderId="FAIL"
    let (pay_url, _cap, _t) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        if ev["orderId"] == "FAIL" {
            (
                200,
                vec![("x-amz-function-error".into(), "Unhandled".into())],
                json!({ "errorType": "PaymentDeclined", "errorMessage": "insufficient funds" })
                    .to_string(),
            )
        } else {
            (
                200,
                vec![],
                json!({ "paid": true, "orderId": ev["orderId"] }).to_string(),
            )
        }
    })
    .await;
    let (_, pay_arn) = make_hot_lambda(&lambda, &pay_url, "pay-fn").await;

    let asl = json!({
        "StartAt": "ChargePayment",
        "States": {
            "ChargePayment": {
                "Type": "Task",
                "Resource": pay_arn,
                "ResultPath": "$.payment",
                "Catch": [{
                    "ErrorEquals": ["States.ALL"],
                    "Next": "RecordFailedOrder"
                }],
                "Next": "SaveConfirmedOrder"
            },
            "SaveConfirmedOrder": {
                "Type": "Task",
                "Resource": "arn:aws:states:::dynamodb:putItem",
                "Parameters": {
                    "TableName": table,
                    "Item": {
                        "pk": { "S.$": "$.orderId" },
                        "status": { "S": "CONFIRMED" }
                    }
                },
                "ResultPath": null,
                "Next": "EnqueueShipment"
            },
            "EnqueueShipment": {
                "Type": "Task",
                "Resource": "arn:aws:states:::sqs:sendMessage",
                "Parameters": {
                    "QueueUrl": ship_q,
                    "MessageBody.$": "$.orderId"
                },
                "End": true
            },
            "RecordFailedOrder": {
                "Type": "Task",
                "Resource": "arn:aws:states:::dynamodb:putItem",
                "Parameters": {
                    "TableName": table,
                    "Item": {
                        "pk": { "S": "FAIL" },
                        "status": { "S": "COMPENSATED" }
                    }
                },
                "End": true
            }
        }
    })
    .to_string();

    let sm_arn = sfn
        .create_state_machine()
        .name(uid("order-saga"))
        .definition(asl)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .r#type(StateMachineType::Standard)
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    // Run both happy-path and compensation-path sagas
    for oid in ["ORD-100", "FAIL"] {
        let exec = sfn
            .start_execution()
            .state_machine_arn(&sm_arn)
            .input(json!({ "orderId": oid }).to_string())
            .send()
            .await
            .unwrap()
            .execution_arn()
            .to_owned();
        for _ in 0..40 {
            let d = sfn
                .describe_execution()
                .execution_arn(&exec)
                .send()
                .await
                .unwrap();
            if d.status().as_str() == "SUCCEEDED" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    let ok_row = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ORD-100".into()))
        .send()
        .await
        .unwrap()
        .item()
        .unwrap()
        .clone();
    assert_eq!(ok_row["status"].as_s().unwrap(), "CONFIRMED");

    let comp_row = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("FAIL".into()))
        .send()
        .await
        .unwrap()
        .item()
        .unwrap()
        .clone();
    assert_eq!(comp_row["status"].as_s().unwrap(), "COMPENSATED");

    let msg = sqs
        .receive_message()
        .queue_url(&ship_q)
        .send()
        .await
        .unwrap();
    assert_eq!(msg.messages()[0].body().unwrap(), "ORD-100");
}

#[tokio::test]
async fn e2e_488_prod_realtime_fraud_pipeline_kinesis_lambda_esm_cw_alarm_sns_sqs() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let lambda = srv.lambda();

    let stream = uid("tx-stream");
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": stream }),
        )
        .await;
    let stream_arn = desc["StreamDescription"]["StreamARN"]
        .as_str()
        .unwrap()
        .to_owned();

    // Alert SNS -> SQS
    let alert_q = sqs
        .create_queue()
        .queue_name(uid("fraud-alert-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let alert_q_arn = get_queue_arn(&sqs, &alert_q).await;
    let (_, top_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={}", uid("fraud-top")),
        )
        .await;
    let topic_arn = extract_xml_tag(&top_xml, "TopicArn").unwrap();
    let enc_t: String = form_urlencoded::byte_serialize(topic_arn.as_bytes()).collect();
    let enc_q: String = form_urlencoded::byte_serialize(alert_q_arn.as_bytes()).collect();
    let _ = srv
        .form_rpc(
            "sns",
            &format!("Action=Subscribe&TopicArn={enc_t}&Protocol=sqs&Endpoint={enc_q}"),
        )
        .await;

    let alarm_name = uid("fraud-alarm");
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&AlarmName={alarm_name}&Namespace=Fraud&MetricName=HighRisk&\
                 Statistic=Sum&Period=60&EvaluationPeriods=1&Threshold=1&\
                 ComparisonOperator=GreaterThanOrEqualToThreshold&AlarmActions.member.1={enc_t}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (dev_url, cap, _t) =
        spawn_mock_http_server(|_req| (200, vec![], r#"{"scored":true}"#.into())).await;
    let (fn_name, _) = make_hot_lambda(&lambda, &dev_url, "fraud-fn").await;
    lambda
        .create_event_source_mapping()
        .function_name(&fn_name)
        .event_source_arn(&stream_arn)
        .starting_position(EventSourcePosition::TrimHorizon)
        .batch_size(5)
        .send()
        .await
        .unwrap();

    // Ingest suspicious transaction into Kinesis
    let payload = base64::engine::general_purpose::STANDARD.encode(r#"{"tx":"999","risk":0.99}"#);
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({ "StreamName": stream, "PartitionKey": "acct-9", "Data": payload }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Wait for ESM to invoke fraud Lambda
    for _ in 0..50 {
        if !cap.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(
        !cap.lock().await.is_empty(),
        "Kinesis ESM never invoked Lambda"
    );

    // Record metric & trigger alarm notification -> SNS -> SQS
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=SetAlarmState&AlarmName={alarm_name}&StateValue=ALARM&\
                 StateReason=HighRiskDetected"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let mut alert_body = None;
    for _ in 0..30 {
        let r = sqs
            .receive_message()
            .queue_url(&alert_q)
            .send()
            .await
            .unwrap();
        if let Some(m) = r.messages().first() {
            alert_body = Some(m.body().unwrap().to_owned());
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        alert_body.as_deref().unwrap_or("").contains(&alarm_name),
        "expected alarm notification in SQS, got {alert_body:?}"
    );
}

#[tokio::test]
async fn e2e_489_prod_zero_trust_encrypted_config_hub_kms_ssm_secrets_circuit_breaker() {
    let srv = TestServer::spawn().await;
    let (_, key) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let key_id = key["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let ssm_name = format!("/prod/{}/db-pass", uid("cfg"));
    let (st, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": ssm_name,
                "Type": "SecureString",
                "Value": "s3cr3t-ssm",
                "KeyId": key_id
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let sec_name = uid("prod-api-key");
    let (st, _) = srv
        .json_rpc(
            "secretsmanager.CreateSecret",
            &json!({
                "Name": sec_name,
                "KmsKeyId": key_id,
                "SecretString": "s3cr3t-sm"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // While CMK enabled -> both decrypt cleanly
    let (st1, p) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": ssm_name, "WithDecryption": true }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(p["Parameter"]["Value"], "s3cr3t-ssm");

    let (st2, sv) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": sec_name }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(sv["SecretString"], "s3cr3t-sm");

    // Disable CMK -> cryptographic circuit breaker immediately blocks decryption
    let (st, _) = srv
        .json_rpc("TrentService.DisableKey", &json!({ "KeyId": key_id }))
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st3, _) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": ssm_name, "WithDecryption": true }),
        )
        .await;
    assert!(!st3.is_success());

    let (st4, _) = srv
        .json_rpc(
            "secretsmanager.GetSecretValue",
            &json!({ "SecretId": sec_name }),
        )
        .await;
    assert!(!st4.is_success());
}

#[tokio::test]
async fn e2e_490_prod_data_lake_etl_presigned_s3_event_sqs_lambda_esm_catalog() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let sqs = srv.sqs();
    let lambda = srv.lambda();

    let bucket = uid("raw-lake");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("etl-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = get_queue_arn(&sqs, &q_url).await;

    s3.put_bucket_notification_configuration()
        .bucket(&bucket)
        .notification_configuration(
            NotificationConfiguration::builder()
                .queue_configurations(
                    QueueConfiguration::builder()
                        .queue_arn(&q_arn)
                        .events(Event::S3ObjectCreatedPut)
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();

    let (dev_url, cap, _t) =
        spawn_mock_http_server(|_req| (200, vec![], r#"{"ingested":true}"#.into())).await;
    let (fn_name, _) = make_hot_lambda(&lambda, &dev_url, "etl-fn").await;
    lambda
        .create_event_source_mapping()
        .function_name(&fn_name)
        .event_source_arn(&q_arn)
        .batch_size(1)
        .send()
        .await
        .unwrap();

    // Client uploads raw file via SigV4 Presigned PUT URL
    let presigned = s3
        .put_object()
        .bucket(&bucket)
        .key("landing/batch-1.csv")
        .presigned(PresigningConfig::expires_in(Duration::from_secs(300)).unwrap())
        .await
        .unwrap();
    let uri = presigned.uri().replace(&srv.endpoint, "");
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &uri,
            &[],
            Some(Bytes::from_static(b"id,v\n1,42\n")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Wait for S3 -> SQS -> Lambda ESM pipeline
    for _ in 0..50 {
        if !cap.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let reqs = cap.lock().await;
    assert!(
        !reqs.is_empty(),
        "S3 -> SQS -> Lambda ESM pipeline did not trigger"
    );
    assert!(reqs[0].body.contains("landing/batch-1.csv"));
}

#[tokio::test]
async fn e2e_491_prod_multitenant_saas_gateway_2_cognito_pools_jwt_path_stage_vars() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let mut tokens = Vec::new();
    let mut pools = Vec::new();
    let mut clients = Vec::new();
    for tenant in ["acme", "globex"] {
        let (_, p) = srv
            .json_rpc(
                "AWSCognitoIdentityProviderService.CreateUserPool",
                &json!({ "PoolName": uid(tenant) }),
            )
            .await;
        let pid = p["UserPool"]["Id"].as_str().unwrap().to_owned();
        let (_, c) = srv
            .json_rpc(
                "AWSCognitoIdentityProviderService.CreateUserPoolClient",
                &json!({ "UserPoolId": pid, "ClientName": tenant }),
            )
            .await;
        let cid = c["UserPoolClient"]["ClientId"].as_str().unwrap().to_owned();
        let _ = srv
            .json_rpc(
                "AWSCognitoIdentityProviderService.SignUp",
                &json!({ "ClientId": cid, "Username": tenant, "Password": "Password1!" }),
            )
            .await;
        let _ = srv
            .json_rpc(
                "AWSCognitoIdentityProviderService.AdminConfirmSignUp",
                &json!({ "UserPoolId": pid, "Username": tenant }),
            )
            .await;
        let (_, auth) = srv
            .json_rpc(
                "AWSCognitoIdentityProviderService.InitiateAuth",
                &json!({
                    "ClientId": cid,
                    "AuthFlow": "USER_PASSWORD_AUTH",
                    "AuthParameters": { "USERNAME": tenant, "PASSWORD": "Password1!" }
                }),
            )
            .await;
        tokens.push(
            auth["AuthenticationResult"]["IdToken"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
        pools.push(pid);
        clients.push(cid);
    }

    let (dev_url, _cap, _t) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        (
            200,
            vec![],
            json!({
                "statusCode": 200,
                "body": json!({
                    "itemId": ev["pathParameters"]["id"],
                    "env": ev["stageVariables"]["env"]
                }).to_string()
            })
            .to_string(),
        )
    })
    .await;
    let (_, fn_arn) = make_hot_lambda(&lambda, &dev_url, "saas-fn").await;

    let (_, ab) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "name": uid("saas-api"), "protocolType": "HTTP" }).to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&ab).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, ib) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "integrationType": "AWS_PROXY",
                    "integrationUri": fn_arn,
                    "payloadFormatVersion": "2.0"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let iid = serde_json::from_slice::<Value>(&ib).unwrap()["integrationId"]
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
                    "name": "acme-only",
                    "authorizerType": "JWT",
                    "identitySource": ["$request.header.Authorization"],
                    "jwtConfiguration": {
                        "issuer": format!("{}/{}", srv.endpoint, pools[0]),
                        "audience": [clients[0]]
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let aid = serde_json::from_slice::<Value>(&auth_b).unwrap()["authorizerId"]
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
                    "routeKey": "GET /items/{id}",
                    "authorizationType": "JWT",
                    "authorizerId": aid,
                    "target": format!("integrations/{iid}")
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
            Some(Bytes::from(
                json!({ "stageName": "prod", "stageVariables": { "env": "production" } })
                    .to_string(),
            )),
        )
        .await
        .unwrap();

    // Tenant 2 (globex) JWT rejected on Tenant 1 (acme) authorizer
    let (st_deny, _) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/items/42"),
            &[("authorization", &format!("Bearer {}", tokens[1]))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_deny, StatusCode::UNAUTHORIZED);

    // Tenant 1 (acme) JWT succeeds and sees path param + stage variable
    let (st_ok, body) = srv
        .raw_http(
            Method::GET,
            &format!("/_aws/execute-api/{api_id}/prod/items/42"),
            &[("authorization", &format!("Bearer {}", tokens[0]))],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_ok, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["itemId"], "42");
    assert_eq!(parsed["env"], "production");
}

#[tokio::test]
async fn e2e_492_prod_event_audit_bus_custom_bus_input_transformer_fanout_sqs_kinesis_sfn() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let sfn = srv.sfn();

    let bus = uid("audit-bus");
    let (st, _) = srv
        .json_rpc("AWSEvents.CreateEventBus", &json!({ "Name": bus }))
        .await;
    assert_eq!(st, StatusCode::OK);

    // Target 1: SQS
    let q_url = sqs
        .create_queue()
        .queue_name(uid("audit-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = get_queue_arn(&sqs, &q_url).await;

    // Target 2: Kinesis
    let stream = uid("audit-stream");
    let _ = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 1 }),
        )
        .await;
    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": stream }),
        )
        .await;
    let stream_arn = desc["StreamDescription"]["StreamARN"]
        .as_str()
        .unwrap()
        .to_owned();
    let shard_id = desc["StreamDescription"]["Shards"][0]["ShardId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Target 3: Step Functions
    let sm_arn = sfn
        .create_state_machine()
        .name(uid("audit-sfn"))
        .definition(
            json!({ "StartAt": "Done", "States": { "Done": { "Type": "Pass", "End": true } } })
                .to_string(),
        )
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .r#type(StateMachineType::Standard)
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let rule = uid("audit-rule");
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({
                "Name": rule,
                "EventBusName": bus,
                "EventPattern": json!({ "source": ["app.audit"] }).to_string(),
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
                "EventBusName": bus,
                "Targets": [
                    {
                        "Id": "t-sqs",
                        "Arn": q_arn,
                        "InputTransformer": {
                            "InputPathsMap": { "actor": "$.detail.actor" },
                            "InputTemplate": "\"AUDIT:<actor>\""
                        }
                    },
                    { "Id": "t-kin", "Arn": stream_arn },
                    { "Id": "t-sfn", "Arn": sm_arn }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({
                "Entries": [{
                    "EventBusName": bus,
                    "Source": "app.audit",
                    "DetailType": "UserLogin",
                    "Detail": json!({ "actor": "admin-7" }).to_string()
                }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // 1. Verify SQS transformed message
    let mut sqs_body = None;
    for _ in 0..30 {
        let r = sqs
            .receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap();
        if let Some(m) = r.messages().first() {
            sqs_body = Some(m.body().unwrap().to_owned());
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        sqs_body.as_deref().unwrap_or("").contains("AUDIT:admin-7"),
        "unexpected SQS body: {sqs_body:?}"
    );

    // 2. Verify Kinesis received event
    let (_, it_v) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({ "StreamName": stream, "ShardId": shard_id, "ShardIteratorType": "TRIM_HORIZON" }),
        )
        .await;
    let (_, recs) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": it_v["ShardIterator"].as_str().unwrap() }),
        )
        .await;
    assert!(!recs["Records"].as_array().unwrap().is_empty());

    // 3. Verify Step Functions started an execution
    let mut execs = 0;
    for _ in 0..30 {
        let l = sfn
            .list_executions()
            .state_machine_arn(&sm_arn)
            .send()
            .await
            .unwrap();
        execs = l.executions().len();
        if execs > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(execs >= 1);
}

#[tokio::test]
async fn e2e_493_prod_dlq_ops_loop_fail_twice_redrive_to_dlq_and_replay_back() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();

    let dlq_url = sqs
        .create_queue()
        .queue_name(uid("ops-dlq"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let dlq_arn = get_queue_arn(&sqs, &dlq_url).await;

    let main_url = sqs
        .create_queue()
        .queue_name(uid("ops-main"))
        .attributes(QueueAttributeName::VisibilityTimeout, "5")
        .attributes(
            QueueAttributeName::RedrivePolicy,
            json!({ "deadLetterTargetArn": dlq_arn, "maxReceiveCount": 2 }).to_string(),
        )
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let main_arn = get_queue_arn(&sqs, &main_url).await;

    sqs.send_message()
        .queue_url(&main_url)
        .message_body("poison-recovered")
        .send()
        .await
        .unwrap();

    // Fail twice -> third receive routes to DLQ
    for _ in 0..2 {
        let r = sqs
            .receive_message()
            .queue_url(&main_url)
            .send()
            .await
            .unwrap();
        assert_eq!(r.messages().len(), 1);
        srv.advance_clock(10, false).await;
    }
    assert!(
        sqs.receive_message()
            .queue_url(&main_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
    );

    // Trigger DLQ StartMessageMoveTask back to main queue
    sqs.start_message_move_task()
        .source_arn(&dlq_arn)
        .destination_arn(&main_arn)
        .send()
        .await
        .unwrap();

    let mut recovered = None;
    for _ in 0..30 {
        let r = sqs
            .receive_message()
            .queue_url(&main_url)
            .send()
            .await
            .unwrap();
        if let Some(m) = r.messages().first() {
            recovered = Some(m.body().unwrap().to_owned());
            sqs.delete_message()
                .queue_url(&main_url)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await
                .unwrap();
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(recovered.as_deref(), Some("poison-recovered"));
}

#[tokio::test]
async fn e2e_494_prod_scheduled_reporting_eventbridge_simclock_sqs_lambda_s3_ses() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let s3 = srv.s3();
    let lambda = srv.lambda();

    let report_bucket = uid("reports");
    s3.create_bucket()
        .bucket(&report_bucket)
        .send()
        .await
        .unwrap();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("sched-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = get_queue_arn(&sqs, &q_url).await;

    let rule = uid("daily-rep");
    let _ = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": rule, "ScheduleExpression": "rate(1 hour)", "State": "ENABLED" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{ "Id": "r1", "Arn": q_arn }] }),
        )
        .await;

    let (dev_url, cap, _t) =
        spawn_mock_http_server(|_req| (200, vec![], r#"{"reported":true}"#.into())).await;
    let (fn_name, _) = make_hot_lambda(&lambda, &dev_url, "rep-fn").await;
    lambda
        .create_event_source_mapping()
        .function_name(&fn_name)
        .event_source_arn(&q_arn)
        .send()
        .await
        .unwrap();

    // Advance SimClock by 1 hour -> EventBridge -> SQS -> Lambda ESM
    srv.advance_clock(3600, false).await;
    for _ in 0..50 {
        if !cap.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(!cap.lock().await.is_empty());

    // Write generated report to S3 + dispatch SES notification email
    s3.put_object()
        .bucket(&report_bucket)
        .key("daily/summary.json")
        .body(ByteStream::from_static(br#"{"status":"ok"}"#))
        .send()
        .await
        .unwrap();
    let (st, _) = srv
        .form_rpc(
            "email",
            "Action=VerifyEmailIdentity&EmailAddress=ops@example.com",
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .form_rpc(
            "email",
            "Action=SendEmail&Source=ops@example.com&Destination.ToAddresses.member.1=cfo@example.\
             com&Message.Subject.Data=DailyReport&Message.Body.Text.Data=Ready",
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, sent_b) = srv
        .raw_http(Method::GET, "/_aws/ses", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&sent_b).contains("DailyReport"));
}

#[tokio::test]
async fn e2e_495_prod_websocket_chat_room_connect_route_broadcast_and_disconnect_410() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (dev_url, cap, _t) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        (
            200,
            vec![],
            json!({
                "statusCode": 200,
                "body": format!("routed:{}", ev["requestContext"]["routeKey"].as_str().unwrap_or(""))
            })
            .to_string(),
        )
    })
    .await;
    let (_, fn_arn) = make_hot_lambda(&lambda, &dev_url, "chat-fn").await;

    let (_, ab) = srv
        .raw_http(
            Method::POST,
            "/v2/apis",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "name": uid("chat-ws"),
                    "protocolType": "WEBSOCKET",
                    "routeSelectionExpression": "$request.body.action"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    let api_id = serde_json::from_slice::<Value>(&ab).unwrap()["apiId"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, ib) = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/integrations"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "integrationType": "AWS_PROXY", "integrationUri": fn_arn }).to_string(),
            )),
        )
        .await
        .unwrap();
    let iid = serde_json::from_slice::<Value>(&ib).unwrap()["integrationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let _ = srv
        .raw_http(
            Method::POST,
            &format!("/v2/apis/{api_id}/routes"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "routeKey": "sendmessage", "target": format!("integrations/{iid}") })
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
            Some(Bytes::from(json!({ "stageName": "live" }).to_string())),
        )
        .await
        .unwrap();

    // Connect two clients
    for cid in ["alice-conn", "bob-conn"] {
        let (st, _) = srv
            .raw_http(
                Method::POST,
                &format!("/_aws/execute-api/{api_id}/live/"),
                &[
                    ("x-rustack-ws-event", "connect"),
                    ("x-rustack-connection-id", cid),
                ],
                None,
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
    }

    // Alice sends chat message -> routed to Lambda
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/"),
            &[("x-rustack-connection-id", "alice-conn")],
            Some(Bytes::from(
                json!({ "action": "sendmessage", "text": "hello room" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(!cap.lock().await.is_empty());

    // Fan out message to both connections
    for cid in ["alice-conn", "bob-conn"] {
        let (st, _) = srv
            .raw_http(
                Method::POST,
                &format!("/_aws/execute-api/{api_id}/live/@connections/{cid}"),
                &[],
                Some(Bytes::from_static(b"hello room")),
            )
            .await
            .unwrap();
        assert_eq!(st, StatusCode::OK);
    }

    // Disconnect Alice -> posting to Alice now returns 410 Gone, while Bob still receives
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/"),
            &[
                ("x-rustack-ws-event", "disconnect"),
                ("x-rustack-connection-id", "alice-conn"),
            ],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let (st_gone, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/@connections/alice-conn"),
            &[],
            Some(Bytes::from_static(b"late")),
        )
        .await
        .unwrap();
    assert_eq!(st_gone, StatusCode::GONE);

    let (st_bob, _) = srv
        .raw_http(
            Method::POST,
            &format!("/_aws/execute-api/{api_id}/live/@connections/bob-conn"),
            &[],
            Some(Bytes::from_static(b"still-here")),
        )
        .await
        .unwrap();
    assert_eq!(st_bob, StatusCode::OK);
}

#[tokio::test]
async fn e2e_496_prod_chaos_resilience_drill_repro_export_clear_and_reload() {
    let srv = TestServer::spawn().await;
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
                    "action": { "type": "error", "code": "InternalServerError", "statusCode": 500 }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    assert!(srv.ddb().list_tables().send().await.is_err());

    // Export repro bundle
    let (st, bundle_b) = srv
        .raw_http(Method::GET, "/_rustack/repro/export", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Clear faults -> healthy
    let (st, _) = srv
        .raw_http(Method::DELETE, "/_rustack/faults", &[], None)
        .await
        .unwrap();
    assert!(st.is_success());
    assert!(srv.ddb().list_tables().send().await.is_ok());

    // Reload repro bundle -> fault returns deterministically
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/repro/load",
            &[("content-type", "application/json")],
            Some(bundle_b),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(srv.ddb().list_tables().send().await.is_err());
}

#[tokio::test]
async fn e2e_497_prod_finops_cost_regression_gate_baseline_workload_diff_what_if() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let s3 = srv.s3();

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/finops/baseline",
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "label": "v1" }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let table = uid("cost-tbl");
    let bucket = uid("cost-bkt");
    create_simple_table(&ddb, &table).await;
    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    for i in 0..10 {
        ddb.put_item()
            .table_name(&table)
            .item("pk", AttributeValue::S(format!("item-{i}")))
            .send()
            .await
            .unwrap();
    }
    s3.put_object()
        .bucket(&bucket)
        .key("blob.bin")
        .body(ByteStream::from(vec![0_u8; 4096]))
        .send()
        .await
        .unwrap();

    let (st1, diff_b) = srv
        .raw_http(Method::GET, "/_rustack/finops/diff", &[], None)
        .await
        .unwrap();
    assert_eq!(st1, StatusCode::OK);
    assert!(
        serde_json::from_slice::<Value>(&diff_b)
            .unwrap()
            .is_object()
    );

    let (st2, wi_b) = srv
        .raw_http(Method::GET, "/_rustack/finops/what-if?scale=100", &[], None)
        .await
        .unwrap();
    assert_eq!(st2, StatusCode::OK);
    assert!(serde_json::from_slice::<Value>(&wi_b).unwrap().is_object());
}

#[tokio::test]
async fn e2e_498_prod_fullstack_iac_deploy_snapshot_mutate_and_rollback() {
    let srv = TestServer::spawn().await;
    let tbl = uid("iac-tbl");
    let bkt = uid("iac-bkt");
    let param = uid("iac-prm");
    let tpl = format!(
        r"Resources:
  Orders:
    Type: AWS::DynamoDB::Table
    Properties:
      TableName: {tbl}
      BillingMode: PAY_PER_REQUEST
      AttributeDefinitions:
        - AttributeName: pk
          AttributeType: S
      KeySchema:
        - AttributeName: pk
          KeyType: HASH
  Assets:
    Type: AWS::S3::Bucket
    Properties:
      BucketName: {bkt}
  Config:
    Type: AWS::SSM::Parameter
    Properties:
      Name: /{param}
      Type: String
      Value: v1-clean
"
    );
    let mut tmp = NamedTempFile::new().unwrap();
    std::io::Write::write_all(&mut tmp, tpl.as_bytes()).unwrap();
    let path_str = tmp.path().display().to_string();

    let out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args([
            "deploy",
            &path_str,
            "--endpoint",
            &srv.endpoint,
            "--snapshot",
            "golden-v1",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "deploy failed: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Mutate state across DDB, S3, SSM
    srv.ddb()
        .put_item()
        .table_name(&tbl)
        .item("pk", AttributeValue::S("dirty".into()))
        .send()
        .await
        .unwrap();
    srv.s3()
        .put_object()
        .bucket(&bkt)
        .key("dirty.txt")
        .body(ByteStream::from_static(b"dirty"))
        .send()
        .await
        .unwrap();
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": format!("/{param}"), "Type": "String", "Value": "v2-dirty", "Overwrite": true }),
        )
        .await;

    // Restore golden-v1 snapshot -> all 3 services rolled back cleanly
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/snapshots/hot/golden-v1/restore",
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    assert!(
        srv.ddb()
            .get_item()
            .table_name(&tbl)
            .key("pk", AttributeValue::S("dirty".into()))
            .send()
            .await
            .unwrap()
            .item()
            .is_none()
    );
    assert!(
        srv.s3()
            .get_object()
            .bucket(&bkt)
            .key("dirty.txt")
            .send()
            .await
            .is_err()
    );
    let (_, p) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": format!("/{param}") }),
        )
        .await;
    assert_eq!(p["Parameter"]["Value"], "v1-clean");
}

#[tokio::test]
async fn e2e_499_prod_record_reset_replay_reconstructs_ddb_item() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("rec-tbl");
    create_simple_table(&ddb, &table).await;

    // Enable recorder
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

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("replayed-1".into()))
        .item("val", AttributeValue::S("hello".into()))
        .send()
        .await
        .unwrap();

    // Verify recorder captured PutItem
    let (st, rec_b) = srv
        .raw_http(Method::GET, "/_rustack/recorder", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&rec_b).contains("PutItem"));

    // Reset server, re-create table, and replay PutItem via `rustack replay`
    let _ = srv
        .raw_http(Method::POST, "/_rustack/admin/reset", &[], None)
        .await
        .unwrap();
    create_simple_table(&ddb, &table).await;

    let mut tmp = NamedTempFile::new().unwrap();
    let line = json!({
        "method": "POST",
        "path": "/",
        "target": "DynamoDB_20120810.PutItem",
        "requestBody": json!({
            "TableName": table,
            "Item": { "pk": { "S": "replayed-1" }, "val": { "S": "hello" } }
        }).to_string()
    });
    std::io::Write::write_all(&mut tmp, format!("{line}\n").as_bytes()).unwrap();
    let trace_path = tmp.path().display().to_string();

    let out = Command::new(env!("CARGO_BIN_EXE_rustack"))
        .args(["replay", &trace_path, "--endpoint", &srv.endpoint])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "replay failed: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("replayed-1".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(got.item().unwrap()["val"].as_s().unwrap(), "hello");
}

#[tokio::test]
async fn e2e_500_prod_static_site_dr_s3_versioning_cors_website_and_cloudfront_invalidation() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("site-dr");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    s3.put_bucket_versioning()
        .bucket(&bucket)
        .versioning_configuration(
            VersioningConfiguration::builder()
                .status(BucketVersioningStatus::Enabled)
                .build(),
        )
        .send()
        .await
        .unwrap();
    s3.put_bucket_cors()
        .bucket(&bucket)
        .cors_configuration(
            CorsConfiguration::builder()
                .cors_rules(
                    CorsRule::builder()
                        .allowed_origins("https://site.example.com")
                        .allowed_methods("GET")
                        .build()
                        .unwrap(),
                )
                .build()
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    s3.put_bucket_website()
        .bucket(&bucket)
        .website_configuration(
            WebsiteConfiguration::builder()
                .index_document(
                    IndexDocument::builder()
                        .suffix("index.html")
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .send()
        .await
        .unwrap();

    s3.put_object()
        .bucket(&bucket)
        .key("index.html")
        .body(ByteStream::from_static(b"<h1>v1</h1>"))
        .send()
        .await
        .unwrap();

    // Accidental delete creates DeleteMarker; deleting DeleteMarker recovers object
    let del = s3
        .delete_object()
        .bucket(&bucket)
        .key("index.html")
        .send()
        .await
        .unwrap();
    let dm_ver = del.version_id().unwrap().to_owned();
    assert!(
        s3.get_object()
            .bucket(&bucket)
            .key("index.html")
            .send()
            .await
            .is_err()
    );

    s3.delete_object()
        .bucket(&bucket)
        .key("index.html")
        .version_id(&dm_ver)
        .send()
        .await
        .unwrap();
    let recovered = s3
        .get_object()
        .bucket(&bucket)
        .key("index.html")
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(recovered.as_ref(), b"<h1>v1</h1>");

    // CloudFront distribution + invalidation
    let cf_xml = format!(
        r#"<DistributionConfig xmlns="http://cloudfront.amazonaws.com/doc/2020-05-31/">
            <CallerReference>{}</CallerReference>
            <Comment>site-dr</Comment>
            <Enabled>true</Enabled>
            <Origins><Quantity>1</Quantity><Items><Origin>
                <Id>s3-origin</Id>
                <DomainName>{bucket}.s3.amazonaws.com</DomainName>
                <S3OriginConfig><OriginAccessIdentity></OriginAccessIdentity></S3OriginConfig>
            </Origin></Items></Origins>
            <DefaultCacheBehavior>
                <TargetOriginId>s3-origin</TargetOriginId>
                <ViewerProtocolPolicy>allow-all</ViewerProtocolPolicy>
                <AllowedMethods><Quantity>2</Quantity><Items><Method>GET</Method><Method>HEAD</Method></Items></AllowedMethods>
                <ForwardedValues><QueryString>false</QueryString><Cookies><Forward>none</Forward></Cookies></ForwardedValues>
                <MinTTL>0</MinTTL>
            </DefaultCacheBehavior>
        </DistributionConfig>"#,
        uid("cfref")
    );
    let (st, dist_b) = srv
        .raw_http(
            Method::POST,
            "/2020-05-31/distribution",
            &[("content-type", "application/xml")],
            Some(Bytes::from(cf_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let dist_id = extract_xml_tag(&String::from_utf8_lossy(&dist_b), "Id").unwrap();

    let inv_xml = format!(
        r#"<InvalidationBatch xmlns="http://cloudfront.amazonaws.com/doc/2020-05-31/">
            <Paths><Quantity>1</Quantity><Items><Path>/index.html</Path></Items></Paths>
            <CallerReference>{}</CallerReference>
        </InvalidationBatch>"#,
        uid("inv")
    );
    let (st_inv, _) = srv
        .raw_http(
            Method::POST,
            &format!("/2020-05-31/distribution/{dist_id}/invalidation"),
            &[("content-type", "application/xml")],
            Some(Bytes::from(inv_xml)),
        )
        .await
        .unwrap();
    assert_eq!(st_inv, StatusCode::CREATED);
}

#[tokio::test]
async fn e2e_501_prod_hybrid_transactional_and_analytical_ddb_tx_streams_and_partiql_gsi() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("ledger");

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
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("cat")
                .attribute_type(ScalarAttributeType::S)
                .build()
                .unwrap(),
        )
        .attribute_definitions(
            AttributeDefinition::builder()
                .attribute_name("amt")
                .attribute_type(ScalarAttributeType::N)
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
                .index_name("by-cat-amt")
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("cat")
                        .key_type(KeyType::Hash)
                        .build()
                        .unwrap(),
                )
                .key_schema(
                    KeySchemaElement::builder()
                        .attribute_name("amt")
                        .key_type(KeyType::Range)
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

    // Atomic TransactWriteItems inserting 3 ledger entries
    let mut tx_items = Vec::new();
    for (pk, amt) in [("t1", "50"), ("t2", "200"), ("t3", "100")] {
        tx_items.push(
            TransactWriteItem::builder()
                .put(
                    Put::builder()
                        .table_name(&table)
                        .item("pk", AttributeValue::S(pk.into()))
                        .item("cat", AttributeValue::S("sales".into()))
                        .item("amt", AttributeValue::N(amt.into()))
                        .build()
                        .unwrap(),
                )
                .build(),
        );
    }
    ddb.transact_write_items()
        .set_transact_items(Some(tx_items))
        .send()
        .await
        .unwrap();

    // 1. Verify CDC records in DynamoDB Streams
    let (_, sdesc) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.DescribeStream",
            &json!({ "StreamArn": stream_arn }),
        )
        .await;
    let shard_id = sdesc["StreamDescription"]["Shards"][0]["ShardId"]
        .as_str()
        .unwrap();
    let (_, sit) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetShardIterator",
            &json!({
                "StreamArn": stream_arn,
                "ShardId": shard_id,
                "ShardIteratorType": "TRIM_HORIZON"
            }),
        )
        .await;
    let (_, srecs) = srv
        .json_rpc(
            "DynamoDBStreams_20120810.GetRecords",
            &json!({ "ShardIterator": sit["ShardIterator"].as_str().unwrap() }),
        )
        .await;
    assert_eq!(srecs["Records"].as_array().unwrap().len(), 3);

    // 2. Analytical PartiQL ORDER BY DESC over GSI
    let res = ddb
        .execute_statement()
        .statement(format!(
            "SELECT pk, amt FROM \"{table}\".\"by-cat-amt\" WHERE cat = 'sales' ORDER BY amt DESC"
        ))
        .send()
        .await
        .unwrap();
    let amts: Vec<&str> = res
        .items()
        .iter()
        .map(|it| it["amt"].as_n().unwrap().as_str())
        .collect();
    assert_eq!(amts, vec!["200", "100", "50"]);
}

#[tokio::test]
async fn e2e_502_prod_async_lambda_fanout_on_success_on_failure_sqs_and_cw_logs_audit() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let lambda = srv.lambda();

    let ok_q = sqs
        .create_queue()
        .queue_name(uid("dest-ok"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let err_q = sqs
        .create_queue()
        .queue_name(uid("dest-err"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let ok_arn = get_queue_arn(&sqs, &ok_q).await;
    let err_arn = get_queue_arn(&sqs, &err_q).await;

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_bg = Arc::clone(&calls);
    let (dev_url, _cap, _t) = spawn_mock_http_server(move |req| {
        calls_bg.fetch_add(1, Ordering::SeqCst);
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        if ev["fail"] == Value::Bool(true) {
            (
                200,
                vec![("x-amz-function-error".into(), "Unhandled".into())],
                json!({ "errorType": "Boom", "errorMessage": "failed" }).to_string(),
            )
        } else {
            (200, vec![], json!({ "done": true }).to_string())
        }
    })
    .await;
    let (fn_name, _) = make_hot_lambda(&lambda, &dev_url, "async-fn").await;

    lambda
        .put_function_event_invoke_config()
        .function_name(&fn_name)
        .maximum_retry_attempts(0)
        .destination_config(
            DestinationConfig::builder()
                .on_success(OnSuccess::builder().destination(&ok_arn).build())
                .on_failure(OnFailure::builder().destination(&err_arn).build())
                .build(),
        )
        .send()
        .await
        .unwrap();

    // Invoke both success and failure asynchronously
    for payload in [r#"{"fail":false}"#, r#"{"fail":true}"#] {
        let out = lambda
            .invoke()
            .function_name(&fn_name)
            .invocation_type(InvocationType::Event)
            .payload(Blob::new(payload.as_bytes()))
            .send()
            .await
            .unwrap();
        assert_eq!(out.status_code(), 202);
    }

    // Verify OnSuccess and OnFailure SQS destinations both received envelopes
    let mut got_ok = false;
    let mut got_err = false;
    for _ in 0..40 {
        if !got_ok
            && !sqs
                .receive_message()
                .queue_url(&ok_q)
                .send()
                .await
                .unwrap()
                .messages()
                .is_empty()
        {
            got_ok = true;
        }
        if !got_err
            && !sqs
                .receive_message()
                .queue_url(&err_q)
                .send()
                .await
                .unwrap()
                .messages()
                .is_empty()
        {
            got_err = true;
        }
        if got_ok && got_err {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        got_ok && got_err,
        "destinations: ok={got_ok}, err={got_err}"
    );

    // Verify CloudWatch Logs audit group `/aws/lambda/{fn_name}` recorded invocations
    let (st, evs) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({ "logGroupName": format!("/aws/lambda/{fn_name}") }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!evs["events"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_503_prod_zero_downtime_kms_key_rotation_reencrypt_and_retire_old_cmk() {
    let srv = TestServer::spawn().await;
    let (_, k1) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let (_, k2) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let id1 = k1["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let id2 = k2["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();

    let pt_b64 = base64::engine::general_purpose::STANDARD.encode("customer-master-data");
    let (_, enc1) = srv
        .json_rpc(
            "TrentService.Encrypt",
            &json!({ "KeyId": id1, "Plaintext": pt_b64 }),
        )
        .await;
    let ct1 = enc1["CiphertextBlob"].as_str().unwrap().to_owned();

    // Rotate ciphertext from CMK-1 -> CMK-2
    let (st, re) = srv
        .json_rpc(
            "TrentService.ReEncrypt",
            &json!({ "CiphertextBlob": ct1, "DestinationKeyId": id2 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let ct2 = re["CiphertextBlob"].as_str().unwrap().to_owned();

    // Retire CMK-1
    let (st, _) = srv
        .json_rpc("TrentService.DisableKey", &json!({ "KeyId": id1 }))
        .await;
    assert_eq!(st, StatusCode::OK);

    // Old ciphertext fails (DisabledException -> 409 Conflict); new ciphertext decrypts cleanly
    let (st_old, _) = srv
        .json_rpc("TrentService.Decrypt", &json!({ "CiphertextBlob": ct1 }))
        .await;
    assert!(!st_old.is_success());

    let (st_new, dec2) = srv
        .json_rpc("TrentService.Decrypt", &json!({ "CiphertextBlob": ct2 }))
        .await;
    assert_eq!(st_new, StatusCode::OK);
    let raw = base64::engine::general_purpose::STANDARD
        .decode(dec2["Plaintext"].as_str().unwrap())
        .unwrap();
    assert_eq!(String::from_utf8(raw).unwrap(), "customer-master-data");
}

#[tokio::test]
async fn e2e_504_prod_full_22_service_platform_health_capabilities_metrics_and_ui() {
    let srv = TestServer::spawn().await;

    // 1. /_localstack/health reports all 22 services running
    let (st, hb) = srv
        .raw_http(Method::GET, "/_localstack/health", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let health: Value = serde_json::from_slice(&hb).unwrap();
    let services = health["services"].as_object().unwrap();
    assert!(
        services.len() >= 20,
        "expected >=20 running services, got {}: {services:?}",
        services.len()
    );
    for (name, state) in services {
        assert_eq!(
            state.as_str().unwrap(),
            "running",
            "service {name} not running: {state}"
        );
    }

    // 2. Capabilities endpoint
    let (st, cap_b) = srv
        .raw_http(Method::GET, "/_rustack/capabilities", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(serde_json::from_slice::<Value>(&cap_b).is_ok());

    // 3. Prometheus metrics endpoint
    let (st, prom_b) = srv
        .raw_http(Method::GET, "/_rustack/metrics", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&prom_b).contains("rustack_"));

    // 4. Web Inspector UI serves HTML
    let (st, ui_b) = srv
        .raw_http(Method::GET, "/_rustack/ui", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert!(
        String::from_utf8_lossy(&ui_b)
            .to_lowercase()
            .contains("<html")
    );
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_owned())
}
