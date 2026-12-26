use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn v7_005_firehose_buffers_gzips_and_flushes_to_s3_on_simclock_advance() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let bucket = uid("v7-fh-bkt");
    let stream = uid("v7-fh-stream");

    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let (st, created) = srv
        .json_rpc(
            "Firehose_20150804.CreateDeliveryStream",
            &json!({
                "DeliveryStreamName": stream,
                "ExtendedS3DestinationConfiguration": {
                    "BucketARN": format!("arn:aws:s3:::{bucket}"),
                    "Prefix": "events/raw/",
                    "CompressionFormat": "GZIP",
                    "BufferingHints": {
                        "IntervalInSeconds": 60,
                        "SizeInMBs": 5
                    }
                }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        created["DeliveryStreamARN"]
            .as_str()
            .is_some_and(|a| a.contains(&stream))
    );

    let (st, _) = srv
        .json_rpc(
            "Firehose_20150804.PutRecord",
            &json!({
                "DeliveryStreamName": stream,
                "Record": { "Data": BASE64.encode(b"{\"evt\":1}\n") }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, batch) = srv
        .json_rpc(
            "Firehose_20150804.PutRecordBatch",
            &json!({
                "DeliveryStreamName": stream,
                "Records": [
                    { "Data": BASE64.encode(b"{\"evt\":2}\n") },
                    { "Data": BASE64.encode(b"{\"evt\":3}\n") }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(batch["FailedPutCount"], 0);

    // Before 60s elapses, nothing has flushed to S3 yet.
    let before = s3.list_objects_v2().bucket(&bucket).send().await.unwrap();
    assert_eq!(before.contents().len(), 0);

    // Advance SimClock by 65s -> Firehose automatically flushes GZIP object to S3!
    srv.advance_clock(65, false).await;

    let after = s3
        .list_objects_v2()
        .bucket(&bucket)
        .prefix("events/raw/")
        .send()
        .await
        .unwrap();
    assert_eq!(after.contents().len(), 1);
    let key = after.contents()[0].key().unwrap();
    assert!(
        std::path::Path::new(key)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("gz")),
        "expected .gz key, got {key}"
    );

    let obj = s3
        .get_object()
        .bucket(&bucket)
        .key(key)
        .send()
        .await
        .unwrap();
    let gz_bytes = obj.body.collect().await.unwrap().into_bytes();
    // Verify valid RFC 1952 GZIP magic header & standard decompression via python3 gzip.
    assert_eq!(&gz_bytes[0..2], &[0x1f, 0x8b]);
    let mut child = tokio::process::Command::new("python3")
        .args([
            "-c",
            "import gzip, sys; sys.stdout.buffer.write(gzip.decompress(sys.stdin.buffer.read()))",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use tokio::io::AsyncWriteExt;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(&gz_bytes)
            .await
            .unwrap();
    }
    let out = child.wait_with_output().await.unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "{\"evt\":1}\n{\"evt\":2}\n{\"evt\":3}\n"
    );
}

#[tokio::test]
async fn v7_006_eventbridge_pipes_filters_and_delivers_sqs_to_firehose_and_s3() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let s3 = srv.s3();

    let src_name = uid("v7-pipe-src");
    let bucket = uid("v7-pipe-bkt");
    let fh_name = uid("v7-pipe-fh");
    let pipe_name = uid("v7-pipe");

    s3.create_bucket().bucket(&bucket).send().await.unwrap();
    let src_url = sqs
        .create_queue()
        .queue_name(&src_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let src_arn = format!("arn:aws:sqs:us-east-1:000000000000:{src_name}");

    // Create immediate-flush Firehose stream (IntervalInSeconds = 0).
    let (st, fh_res) = srv
        .json_rpc(
            "Firehose_20150804.CreateDeliveryStream",
            &json!({
                "DeliveryStreamName": fh_name,
                "ExtendedS3DestinationConfiguration": {
                    "BucketARN": format!("arn:aws:s3:::{bucket}"),
                    "Prefix": "pipes-out/",
                    "CompressionFormat": "UNCOMPRESSED",
                    "BufferingHints": { "IntervalInSeconds": 0, "SizeInMBs": 1 }
                }
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let fh_arn = fh_res["DeliveryStreamARN"].as_str().unwrap().to_owned();

    // Create EventBridge Pipe: SQS -> Filter(kind == "order") -> Firehose -> S3!
    let (st, created_raw) = srv
        .raw_http(
            Method::POST,
            &format!("/v1/pipes/{pipe_name}"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "Source": src_arn,
                    "Target": fh_arn,
                    "RoleArn": "arn:aws:iam::000000000000:role/pipe-role",
                    "DesiredState": "RUNNING",
                    "SourceParameters": {
                        "FilterCriteria": {
                            "Filters": [{
                                "Pattern": r#"{"body":{"kind":["order"]}}"#
                            }]
                        }
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let created: Value = serde_json::from_slice(&created_raw).unwrap();
    assert_eq!(created["CurrentState"], "RUNNING");

    // Send 1 matching message and 1 non-matching message into source SQS queue.
    sqs.send_message()
        .queue_url(&src_url)
        .message_body(r#"{"kind":"order","id":"ord-77"}"#)
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&src_url)
        .message_body(r#"{"kind":"heartbeat","id":"hb-1"}"#)
        .send()
        .await
        .unwrap();

    // Advance clock (or poll pipe) -> pipe drains SQS, filters out heartbeat, delivers order ->
    // Firehose -> S3!
    srv.advance_clock(1, false).await;

    let listed = s3
        .list_objects_v2()
        .bucket(&bucket)
        .prefix("pipes-out/")
        .send()
        .await
        .unwrap();
    assert_eq!(
        listed.contents().len(),
        1,
        "only the filtered 'order' record should reach S3 via Pipe -> Firehose"
    );
    let key = listed.contents()[0].key().unwrap();
    let payload = s3
        .get_object()
        .bucket(&bucket)
        .key(key)
        .send()
        .await
        .unwrap()
        .body
        .collect()
        .await
        .unwrap()
        .into_bytes();
    assert_eq!(
        String::from_utf8(payload.to_vec()).unwrap(),
        r#"{"kind":"order","id":"ord-77"}"#
    );
}

#[tokio::test]
async fn v7_007_appconfig_progressive_deployment_data_session_and_cloudwatch_alarm_auto_rollback() {
    let srv = TestServer::spawn().await;
    let alarm_name = uid("v7-cfg-alarm");
    let alarm_arn = format!("arn:aws:cloudwatch:us-east-1:000000000000:alarm:{alarm_name}");

    // 1. Create CloudWatch Alarm via AWS Query API in OK state.
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&Version=2010-08-01&AlarmName={alarm_name}&\
                 MetricName=Errors&Namespace=V7App&Statistic=Sum&Period=60&EvaluationPeriods=1&\
                 Threshold=5&ComparisonOperator=GreaterThanThreshold"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // 2. Create AppConfig Application, Environment (monitored by alarm), Profile & Linear Strategy.
    let (st, app_raw) = srv
        .raw_http(
            Method::POST,
            "/applications",
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({"Name": "checkout-app"}).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let app_id = serde_json::from_slice::<Value>(&app_raw).unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, env_raw) = srv
        .raw_http(
            Method::POST,
            &format!("/applications/{app_id}/environments"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "Name": "prod",
                    "Monitors": [{ "AlarmArn": alarm_arn }]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let env_id = serde_json::from_slice::<Value>(&env_raw).unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, prof_raw) = srv
        .raw_http(
            Method::POST,
            &format!("/applications/{app_id}/configurationprofiles"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({"Name": "feature-flags", "LocationUri": "hosted"}).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let prof_id = serde_json::from_slice::<Value>(&prof_raw).unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, strat_raw) = srv
        .raw_http(
            Method::POST,
            "/deploymentstrategies",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "Name": "linear-10m",
                    "DeploymentDurationInMinutes": 10,
                    "FinalBakeTimeInMinutes": 5,
                    "GrowthFactor": 20.0
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let strat_id = serde_json::from_slice::<Value>(&strat_raw).unwrap()["Id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 3. Publish v1 (good config) and deploy immediately (AllAtOnce).
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!(
                "/applications/{app_id}/configurationprofiles/{prof_id}/\
                 hostedconfigurationversions"
            ),
            &[("content-type", "application/json")],
            Some(Bytes::from(r#"{"newCheckout":false,"version":1}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/applications/{app_id}/environments/{env_id}/deployments"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "ConfigurationProfileId": prof_id,
                    "ConfigurationVersion": "1",
                    "DeploymentStrategyId": "AppConfig.AllAtOnce"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    // 4. Open AppConfigData session and read v1.
    let (st, sess_raw) = srv
        .raw_http(
            Method::POST,
            "/sessions",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "ApplicationIdentifier": "checkout-app",
                    "EnvironmentIdentifier": "prod",
                    "ConfigurationProfileIdentifier": "feature-flags"
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let tok1 = serde_json::from_slice::<Value>(&sess_raw).unwrap()["InitialConfigurationToken"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, cfg1_raw) = srv
        .raw_http(
            Method::GET,
            &format!("/configuration?configuration_token={tok1}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        String::from_utf8(cfg1_raw.to_vec()).unwrap(),
        r#"{"newCheckout":false,"version":1}"#
    );

    // 5. Publish buggy v2 and start progressive 10m deployment.
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!(
                "/applications/{app_id}/configurationprofiles/{prof_id}/\
                 hostedconfigurationversions"
            ),
            &[("content-type", "application/json")],
            Some(Bytes::from(r#"{"newCheckout":true,"version":2}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, dep2_raw) = srv
        .raw_http(
            Method::POST,
            &format!("/applications/{app_id}/environments/{env_id}/deployments"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "ConfigurationProfileId": prof_id,
                    "ConfigurationVersion": "2",
                    "DeploymentStrategyId": strat_id
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let dep2: Value = serde_json::from_slice(&dep2_raw).unwrap();
    assert_eq!(dep2["State"], "DEPLOYING");

    // 6. Trigger CloudWatch Alarm -> ALARM and advance SimClock -> automatic rollback to v1!
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=SetAlarmState&Version=2010-08-01&AlarmName={alarm_name}&StateValue=ALARM&\
                 StateReason=ErrorSpike"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    srv.advance_clock(60, false).await;

    let (st, dep2_after_raw) = srv
        .raw_http(
            Method::GET,
            &format!("/applications/{app_id}/environments/{env_id}/deployments/2"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let dep2_after: Value = serde_json::from_slice(&dep2_after_raw).unwrap();
    assert_eq!(dep2_after["State"], "ROLLED_BACK");

    // Verify new AppConfigData session serves rolled-back stable v1!
    let (st, sess2_raw) = srv
        .raw_http(
            Method::POST,
            "/sessions",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "ApplicationIdentifier": app_id,
                    "EnvironmentIdentifier": env_id,
                    "ConfigurationProfileIdentifier": prof_id
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let tok2 = serde_json::from_slice::<Value>(&sess2_raw).unwrap()["InitialConfigurationToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let (st, cfg_rolled_back) = srv
        .raw_http(
            Method::GET,
            &format!("/configuration?configuration_token={tok2}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        String::from_utf8(cfg_rolled_back.to_vec()).unwrap(),
        r#"{"newCheckout":false,"version":1}"#
    );
}

#[tokio::test]
async fn v7_008_all_29_services_healthy_and_lifecycle_closed_with_zero_gaps() {
    let srv = TestServer::spawn().await;

    let (st, raw) = srv
        .raw_http(Method::GET, "/_rustack/lifecycle", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let report: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(report["closed"], true, "lifecycle gaps: {report}");
    assert_eq!(report["closureGaps"].as_array().unwrap().len(), 0);
    assert_eq!(report["services"].as_array().unwrap().len(), 29);

    let (st, health_raw) = srv
        .raw_http(Method::GET, "/_localstack/health", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let health: Value = serde_json::from_slice(&health_raw).unwrap();
    for svc in [
        "firehose",
        "pipes",
        "appconfig",
        "apigateway",
        "bedrock-runtime",
        "fis",
        "scheduler",
    ] {
        assert_eq!(
            health["services"][svc], "running",
            "expected service '{svc}' to report running in /_localstack/health"
        );
    }
}
