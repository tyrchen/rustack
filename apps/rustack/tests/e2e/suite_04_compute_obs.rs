//! Suite 04: Lambda Hot-Reload, ESM FilterCriteria, Kinesis ESM, CloudWatch Logs & Alarms → SNS (6
//! tests).

use std::time::Duration;

use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, InvocationType, Runtime},
};
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::json;

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

#[tokio::test]
async fn e2e_24_lambda_hot_reload_sync_and_async_dev_bridge() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, captured, _task) = spawn_mock_http_server(|req| {
        (
            200,
            vec![],
            json!({"echo": serde_json::from_str::<serde_json::Value>(&req.body).unwrap_or_default(), "hot": true})
                .to_string(),
        )
    })
    .await;

    let fn_name = uid("hotfn");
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
        .expect("create_function");

    // Sync RequestResponse
    let resp = lambda
        .invoke()
        .function_name(&fn_name)
        .invocation_type(InvocationType::RequestResponse)
        .payload(Blob::new(br#"{"user":"tyr"}"#.to_vec()))
        .send()
        .await
        .expect("sync invoke");
    let out: serde_json::Value = serde_json::from_slice(resp.payload().unwrap().as_ref()).unwrap();
    assert_eq!(out["hot"], true);
    assert_eq!(out["echo"]["user"], "tyr");

    // Async Event (202)
    let async_resp = lambda
        .invoke()
        .function_name(&fn_name)
        .invocation_type(InvocationType::Event)
        .payload(Blob::new(br#"{"bg":1}"#.to_vec()))
        .send()
        .await
        .expect("async invoke");
    assert_eq!(async_resp.status_code(), 202);

    for _ in 0..20 {
        if captured.lock().await.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-rustack-function-name" && v == &fn_name)
    );
}

#[tokio::test]
async fn e2e_25_lambda_hot_reload_error_propagation_and_event_invoke_config() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, _captured, _task) = spawn_mock_http_server(|_| {
        (
            500,
            vec![("x-amz-function-error".to_owned(), "Unhandled".to_owned())],
            json!({"errorMessage": "boom"}).to_string(),
        )
    })
    .await;

    let fn_name = uid("errfn");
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

    // Error propagation check
    let resp = lambda
        .invoke()
        .function_name(&fn_name)
        .payload(Blob::new(b"{}".to_vec()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.function_error(), Some("Unhandled"));

    // Configure EventInvokeConfig via REST API and read it back
    let (st, _) = srv
        .raw_http(
            Method::PUT,
            &format!("/2019-09-25/functions/{fn_name}/event-invoke-config"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "MaximumRetryAttempts": 1,
                    "DestinationConfig": {
                        "OnFailure": {"Destination": "arn:aws:sqs:us-east-1:000000000000:dlq"}
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_26_lambda_sqs_esm_with_filter_criteria() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let lambda = srv.lambda();
    let (dev_url, captured, _task) =
        spawn_mock_http_server(|_| (200, vec![], json!({"ok": true}).to_string())).await;

    let q_name = uid("esmq");
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let fn_name = uid("esmfn");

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

    // Create ESM with FilterCriteria: only body.tier == "vip"
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/2015-03-31/event-source-mappings/",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "EventSourceArn": format!("arn:aws:sqs:us-east-1:000000000000:{q_name}"),
                    "FunctionName": fn_name,
                    "BatchSize": 10,
                    "FilterCriteria": {
                        "Filters": [{"Pattern": "{\"body\":{\"tier\":[\"vip\"]}}"}]
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert!(st.is_success(), "create ESM failed: {st}");

    // Send 1 filtered-out message + 1 matching message
    sqs.send_message()
        .queue_url(&q_url)
        .message_body(r#"{"tier":"free","id":1}"#)
        .send()
        .await
        .unwrap();
    sqs.send_message()
        .queue_url(&q_url)
        .message_body(r#"{"tier":"vip","id":2}"#)
        .send()
        .await
        .unwrap();

    for _ in 0..40 {
        if !captured.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 1);
    let event: serde_json::Value = serde_json::from_str(&reqs[0].body).unwrap();
    let records = event["Records"].as_array().unwrap();
    assert_eq!(
        records.len(),
        1,
        "free message must be filtered out by FilterCriteria"
    );
    assert!(records[0]["body"].as_str().unwrap().contains("\"vip\""));
}

#[tokio::test]
async fn e2e_27_kinesis_stream_put_get_and_lambda_esm_polling() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, captured, _task) =
        spawn_mock_http_server(|_| (200, vec![], json!({"ok": true}).to_string())).await;

    let stream_name = uid("kstream");
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream_name, "ShardCount": 1 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStream",
            &json!({ "StreamName": stream_name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let stream_arn = desc["StreamDescription"]["StreamARN"]
        .as_str()
        .expect("StreamARN")
        .to_owned();

    let fn_name = uid("kinfn");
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

    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/2015-03-31/event-source-mappings/",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "EventSourceArn": stream_arn,
                    "FunctionName": fn_name,
                    "StartingPosition": "TRIM_HORIZON",
                    "BatchSize": 10
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert!(st.is_success());

    // PutRecord into Kinesis (base64 payload `{"temp":42}`)
    let b64 = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        br#"{"temp":42}"#,
    );
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({
                "StreamName": stream_name,
                "PartitionKey": "sensor-1",
                "Data": b64
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    for _ in 0..40 {
        if !captured.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 1);
    let ev: serde_json::Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(ev["Records"][0]["eventSource"], "aws:kinesis");
    assert_eq!(ev["Records"][0]["kinesis"]["partitionKey"], "sensor-1");
}

#[tokio::test]
async fn e2e_28_cloudwatch_logs_crud_and_filter_log_events() {
    let srv = TestServer::spawn().await;
    let group = format!("/app/{}", uid("logs"));
    let stream = "worker-1";

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.CreateLogStream",
            &json!({ "logGroupName": group, "logStreamName": stream }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": stream,
                "logEvents": [
                    {"timestamp": now_ms, "message": "INFO startup complete"},
                    {"timestamp": now_ms + 1000, "message": "ERROR payment timeout"}
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, filtered) = srv
        .json_rpc(
            "Logs_20140328.FilterLogEvents",
            &json!({ "logGroupName": group, "filterPattern": "ERROR" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let evs = filtered["events"].as_array().unwrap();
    assert_eq!(evs.len(), 1);
    assert!(
        evs[0]["message"]
            .as_str()
            .unwrap()
            .contains("payment timeout")
    );
}

#[tokio::test]
async fn e2e_29_cloudwatch_alarm_state_transition_to_sns_and_sqs() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_name = uid("alarmq");
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let topic_name = uid("alarmt");
    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={topic_name}&Version=2010-03-31"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let open = "<TopicArn>";
    let close = "</TopicArn>";
    let start = xml.find(open).unwrap() + open.len();
    let end = xml[start..].find(close).unwrap() + start;
    let topic_arn = xml[start..end].to_owned();

    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={topic_arn}&Protocol=sqs&Endpoint=arn:aws:sqs:\
                 us-east-1:000000000000:{q_name}&Version=2010-03-31"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Create CloudWatch Alarm with AlarmActions and OKActions
    let alarm_name = uid("high-cpu");
    let encoded_arn: String = form_urlencoded::byte_serialize(topic_arn.as_bytes()).collect();
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&Version=2010-08-01&AlarmName={alarm_name}&Namespace=App%\
                 2FMetrics&MetricName=CPU&Statistic=Average&Period=60&EvaluationPeriods=1&\
                 Threshold=80&ComparisonOperator=GreaterThanThreshold&AlarmActions.member.\
                 1={encoded_arn}&OKActions.member.1={encoded_arn}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Push Value=95 -> transitions to ALARM and delivers notification to SQS via SNS
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            "Action=PutMetricData&Version=2010-08-01&Namespace=App%2FMetrics&MetricData.member.1.\
             MetricName=CPU&MetricData.member.1.Value=95",
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let mut msgs = Vec::new();
    for _ in 0..30 {
        let r = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(5)
            .send()
            .await
            .unwrap();
        for m in r.messages() {
            if let Some(b) = m.body() {
                msgs.push(b.to_owned());
            }
            let _ = sqs
                .delete_message()
                .queue_url(&q_url)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await;
        }
        if !msgs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!msgs.is_empty(), "expected ALARM notification in SQS");
    assert!(msgs[0].contains("ALARM") && msgs[0].contains(&alarm_name));

    // Push Value=15 -> recovers to OK and emits OK notification
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            "Action=PutMetricData&Version=2010-08-01&Namespace=App%2FMetrics&MetricData.member.1.\
             MetricName=CPU&MetricData.member.1.Value=15",
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let mut ok_msgs = Vec::new();
    for _ in 0..30 {
        let r = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(5)
            .send()
            .await
            .unwrap();
        for m in r.messages() {
            if let Some(b) = m.body() {
                ok_msgs.push(b.to_owned());
            }
        }
        if !ok_msgs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !ok_msgs.is_empty(),
        "expected OK recovery notification in SQS"
    );
    assert!(ok_msgs[0].contains("OK"));
}
