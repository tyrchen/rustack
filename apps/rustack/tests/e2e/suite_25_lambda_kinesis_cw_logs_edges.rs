//! Suite 25: Lambda ESM Listing/URL Update/Concurrency Isolation, Kinesis Scaling/Policy/EFO,
//! CloudWatch Dashboards/Composite Alarms/Action Toggle/History/GetMetricData & Logs
//! Filters/Policies (18 tests: e2e_307..e2e_324).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_sdk_lambda::{
    primitives::Blob,
    types::{Cors, Environment, FunctionCode, FunctionUrlAuthType, Runtime},
};
use aws_sdk_sqs::types::QueueAttributeName;
use http::StatusCode;
use serde_json::{Value, json};

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

#[tokio::test]
async fn e2e_307_lambda_list_esms_untag_and_delete_alias() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let sqs = srv.sqs();

    let q_url = sqs
        .create_queue()
        .queue_name(uid("lesm-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let fn_name = uid("lesm-fn");
    let created = lambda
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
        .send()
        .await
        .unwrap();
    let fn_arn = created.function_arn().unwrap().to_owned();

    lambda
        .create_event_source_mapping()
        .event_source_arn(&q_arn)
        .function_name(&fn_name)
        .enabled(false)
        .send()
        .await
        .unwrap();
    let esms = lambda
        .list_event_source_mappings()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(esms.event_source_mappings().len(), 1);

    // Tag & Untag
    lambda
        .tag_resource()
        .resource(&fn_arn)
        .tags("k1", "v1")
        .send()
        .await
        .unwrap();
    lambda
        .untag_resource()
        .resource(&fn_arn)
        .tag_keys("k1")
        .send()
        .await
        .unwrap();
    assert!(
        lambda
            .list_tags()
            .resource(&fn_arn)
            .send()
            .await
            .unwrap()
            .tags()
            .is_none_or(|t| !t.contains_key("k1"))
    );

    // Publish version -> CreateAlias -> DeleteAlias
    let v1 = lambda
        .publish_version()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    lambda
        .create_alias()
        .function_name(&fn_name)
        .name("tmp")
        .function_version(v1.version().unwrap())
        .send()
        .await
        .unwrap();
    lambda
        .delete_alias()
        .function_name(&fn_name)
        .name("tmp")
        .send()
        .await
        .unwrap();
    assert!(
        lambda
            .get_alias()
            .function_name(&fn_name)
            .name("tmp")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_308_lambda_update_function_url_cors_and_get_configuration() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("furl-upd");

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
        .send()
        .await
        .unwrap();

    lambda
        .create_function_url_config()
        .function_name(&fn_name)
        .auth_type(FunctionUrlAuthType::None)
        .send()
        .await
        .unwrap();

    let updated = lambda
        .update_function_url_config()
        .function_name(&fn_name)
        .auth_type(FunctionUrlAuthType::AwsIam)
        .cors(
            Cors::builder()
                .allow_origins("https://ui.example.com")
                .allow_methods("POST")
                .build(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(updated.auth_type(), &FunctionUrlAuthType::AwsIam);

    let cfg = lambda
        .get_function_configuration()
        .function_name(&fn_name)
        .send()
        .await
        .unwrap();
    assert_eq!(cfg.function_name(), Some(fn_name.as_str()));
}

#[tokio::test]
async fn e2e_309_lambda_16_concurrent_hot_reload_invocations_zero_crosstalk() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();

    let (dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        let v: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let id = v["id"].as_i64().unwrap_or(-1);
        (200, vec![], json!({ "echoed": id * 10 }).to_string())
    })
    .await;

    let fn_name = uid("conc-hr");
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

    let mut handles = Vec::new();
    for i in 0i64..16 {
        let c = lambda.clone();
        let name = fn_name.clone();
        handles.push(tokio::spawn(async move {
            let out = c
                .invoke()
                .function_name(&name)
                .payload(Blob::new(json!({ "id": i }).to_string().into_bytes()))
                .send()
                .await
                .unwrap();
            let v: Value = serde_json::from_slice(out.payload().unwrap().as_ref()).unwrap();
            assert_eq!(v["echoed"], i * 10);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
}

#[tokio::test]
async fn e2e_310_lambda_esm_batch_size_two_splits_five_messages() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let lambda = srv.lambda();

    let q_url = sqs
        .create_queue()
        .queue_name(uid("bs2-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();

    let (dev_url, captured, _task) =
        spawn_mock_http_server(|_req| (200, vec![], json!({"ok": true}).to_string())).await;

    let fn_name = uid("bs2-fn");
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

    for i in 0..5 {
        sqs.send_message()
            .queue_url(&q_url)
            .message_body(format!("item-{i}"))
            .send()
            .await
            .unwrap();
    }

    lambda
        .create_event_source_mapping()
        .event_source_arn(&q_arn)
        .function_name(&fn_name)
        .batch_size(2)
        .send()
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let cap = captured.lock().await;
        let total_records: usize = cap
            .iter()
            .map(|r| {
                serde_json::from_str::<Value>(&r.body)
                    .ok()
                    .and_then(|v| v["Records"].as_array().map(Vec::len))
                    .unwrap_or(0)
            })
            .sum();
        if total_records >= 5 {
            assert!(
                cap.iter().all(|r| {
                    serde_json::from_str::<Value>(&r.body)
                        .ok()
                        .and_then(|v| v["Records"].as_array().map(Vec::len))
                        .unwrap_or(0)
                        <= 2
                }),
                "every ESM batch must respect batch_size=2"
            );
            break;
        }
        drop(cap);
        assert!(
            tokio::time::Instant::now() < deadline,
            "ESM did not drain 5 items"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

#[tokio::test]
async fn e2e_311_kinesis_update_shard_count_scale_up_and_down() {
    let srv = TestServer::spawn().await;
    let stream = uid("kscale");
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 2 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, up) = srv
        .json_rpc(
            "Kinesis_20131202.UpdateShardCount",
            &json!({ "StreamName": stream, "TargetShardCount": 4, "ScalingType": "UNIFORM_SCALING" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(up["TargetShardCount"], 4);

    let (st, down) = srv
        .json_rpc(
            "Kinesis_20131202.UpdateShardCount",
            &json!({ "StreamName": stream, "TargetShardCount": 2, "ScalingType": "UNIFORM_SCALING" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(down["TargetShardCount"], 2);
}

#[tokio::test]
async fn e2e_312_kinesis_resource_policy_crud() {
    let srv = TestServer::spawn().await;
    let stream = uid("kpol");
    let _ = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 1 }),
        )
        .await;
    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": stream }),
        )
        .await;
    let arn = desc["StreamDescriptionSummary"]["StreamARN"]
        .as_str()
        .unwrap()
        .to_owned();

    let pol = json!({
        "Version": "2012-10-17",
        "Statement": [{ "Effect": "Allow", "Principal": "*", "Action": "kinesis:GetRecords", "Resource": arn }]
    })
    .to_string();
    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.PutResourcePolicy",
            &json!({ "ResourceARN": arn, "Policy": pol }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, got) = srv
        .json_rpc(
            "Kinesis_20131202.GetResourcePolicy",
            &json!({ "ResourceARN": arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got["Policy"].as_str().unwrap().contains("GetRecords"));

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.DeleteResourcePolicy",
            &json!({ "ResourceARN": arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_313_kinesis_enhanced_fanout_consumer_register_list_deregister() {
    let srv = TestServer::spawn().await;
    let stream = uid("kefo");
    let _ = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 1 }),
        )
        .await;
    let (_, desc) = srv
        .json_rpc(
            "Kinesis_20131202.DescribeStreamSummary",
            &json!({ "StreamName": stream }),
        )
        .await;
    let stream_arn = desc["StreamDescriptionSummary"]["StreamARN"]
        .as_str()
        .unwrap()
        .to_owned();

    let (st, reg) = srv
        .json_rpc(
            "Kinesis_20131202.RegisterStreamConsumer",
            &json!({ "StreamARN": stream_arn, "ConsumerName": "analytics-c1" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let consumer_arn = reg["Consumer"]["ConsumerARN"].as_str().unwrap().to_owned();

    let (st, listed) = srv
        .json_rpc(
            "Kinesis_20131202.ListStreamConsumers",
            &json!({ "StreamARN": stream_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(listed["Consumers"].as_array().unwrap().len(), 1);

    let (st, _) = srv
        .json_rpc(
            "Kinesis_20131202.DeregisterStreamConsumer",
            &json!({ "ConsumerARN": consumer_arn }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_314_kinesis_at_sequence_number_and_at_timestamp_iterators() {
    let srv = TestServer::spawn().await;
    let stream = uid("kit");
    let _ = srv
        .json_rpc(
            "Kinesis_20131202.CreateStream",
            &json!({ "StreamName": stream, "ShardCount": 1 }),
        )
        .await;

    let (_, p1) = srv
        .json_rpc(
            "Kinesis_20131202.PutRecord",
            &json!({ "StreamName": stream, "Data": "MQ==", "PartitionKey": "p" }),
        )
        .await;
    let seq1 = p1["SequenceNumber"].as_str().unwrap().to_owned();
    let shard = p1["ShardId"].as_str().unwrap().to_owned();

    // AT_SEQUENCE_NUMBER is inclusive of seq1
    let (st, it1) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": stream,
                "ShardId": shard,
                "ShardIteratorType": "AT_SEQUENCE_NUMBER",
                "StartingSequenceNumber": seq1
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, r1) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": it1["ShardIterator"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r1["Records"].as_array().unwrap().len(), 1);

    // AT_TIMESTAMP in past sees record
    let (st, it2) = srv
        .json_rpc(
            "Kinesis_20131202.GetShardIterator",
            &json!({
                "StreamName": stream,
                "ShardId": shard,
                "ShardIteratorType": "AT_TIMESTAMP",
                "Timestamp": 1_600_000_000
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, r2) = srv
        .json_rpc(
            "Kinesis_20131202.GetRecords",
            &json!({ "ShardIterator": it2["ShardIterator"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r2["Records"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn e2e_315_cloudwatch_dashboards_put_get_list_delete() {
    let srv = TestServer::spawn().await;
    let dash = uid("ops-dash");
    let body = "%7B%22widgets%22%3A%5B%5D%7D";

    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutDashboard&Version=2010-08-01&DashboardName={dash}&DashboardBody={body}"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, got) = srv
        .form_rpc(
            "monitoring",
            &format!("Action=GetDashboard&Version=2010-08-01&DashboardName={dash}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got.contains("widgets"));

    let (st, list) = srv
        .form_rpc("monitoring", "Action=ListDashboards&Version=2010-08-01")
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(list.contains(&dash));

    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!("Action=DeleteDashboards&Version=2010-08-01&DashboardNames.member.1={dash}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_316_cloudwatch_disable_alarm_actions_silences_notifications() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("sil-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_arn = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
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
                uid("sil-top")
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
                 Endpoint={q_arn}"
            ),
        )
        .await;

    let alarm = uid("sil-alarm");
    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&Version=2010-08-01&AlarmName={alarm}&Namespace=S&\
                 MetricName=M&Statistic=Sum&Period=60&EvaluationPeriods=1&Threshold=1&\
                 ComparisonOperator=GreaterThanThreshold&AlarmActions.member.1={topic_arn}"
            ),
        )
        .await;

    // Disable actions -> SetAlarmState must NOT notify
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!("Action=DisableAlarmActions&Version=2010-08-01&AlarmNames.member.1={alarm}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=SetAlarmState&Version=2010-08-01&AlarmName={alarm}&StateValue=ALARM&\
                 StateReason=muted"
            ),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        sqs.receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
    );

    // Re-enable actions -> SetAlarmState notifies
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!("Action=EnableAlarmActions&Version=2010-08-01&AlarmNames.member.1={alarm}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=SetAlarmState&Version=2010-08-01&AlarmName={alarm}&StateValue=ALARM&\
                 StateReason=unmuted"
            ),
        )
        .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut got = false;
    while tokio::time::Instant::now() < deadline {
        if !sqs
            .receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
        {
            got = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(got, "re-enabled alarm must notify SNS/SQS");
}

#[tokio::test]
async fn e2e_317_cloudwatch_alarm_history_and_alarms_for_metric() {
    let srv = TestServer::spawn().await;
    let alarm = uid("hist-al");
    let ns = uid("HNS");

    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&Version=2010-08-01&AlarmName={alarm}&Namespace={ns}&\
                 MetricName=DiskIO&Statistic=Average&Period=60&EvaluationPeriods=1&Threshold=50&\
                 ComparisonOperator=GreaterThanThreshold"
            ),
        )
        .await;
    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=SetAlarmState&Version=2010-08-01&AlarmName={alarm}&StateValue=ALARM&\
                 StateReason=test"
            ),
        )
        .await;

    let (st, hist) = srv
        .form_rpc(
            "monitoring",
            &format!("Action=DescribeAlarmHistory&Version=2010-08-01&AlarmName={alarm}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(hist.contains(&alarm));

    let (st, for_m) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=DescribeAlarmsForMetric&Version=2010-08-01&Namespace={ns}&\
                 MetricName=DiskIO"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(for_m.contains(&alarm));
}

#[tokio::test]
async fn e2e_318_cloudwatch_composite_alarm_creation() {
    let srv = TestServer::spawn().await;
    let a1 = uid("leaf1");
    let comp = uid("comp1");

    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&Version=2010-08-01&AlarmName={a1}&Namespace=C&MetricName=X&\
                 Statistic=Sum&Period=60&EvaluationPeriods=1&Threshold=1&\
                 ComparisonOperator=GreaterThanThreshold"
            ),
        )
        .await;
    let (st, xml) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutCompositeAlarm&Version=2010-08-01&AlarmName={comp}&AlarmRule=ALARM(%\
                 22{a1}%22)"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "PutCompositeAlarm failed: {xml}");

    let (st, desc) = srv
        .form_rpc(
            "monitoring",
            "Action=DescribeAlarms&Version=2010-08-01&AlarmTypes.member.1=CompositeAlarm",
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(desc.contains(&comp));
}

#[tokio::test]
async fn e2e_319_cloudwatch_get_metric_data_batch_query() {
    let srv = TestServer::spawn().await;
    let ns = uid("GMD");
    for v in [5, 15, 25] {
        let _ = srv
            .form_rpc(
                "monitoring",
                &format!(
                    "Action=PutMetricData&Version=2010-08-01&Namespace={ns}&MetricData.member.1.\
                     MetricName=QPS&MetricData.member.1.Value={v}"
                ),
            )
            .await;
    }

    let (st, xml) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=GetMetricData&Version=2010-08-01&StartTime=2020-01-01T00:00:00Z&\
                 EndTime=2035-01-01T00:00:00Z&MetricDataQueries.member.1.Id=q1&MetricDataQueries.\
                 member.1.MetricStat.Metric.Namespace={ns}&MetricDataQueries.member.1.MetricStat.\
                 Metric.MetricName=QPS&MetricDataQueries.member.1.MetricStat.Period=3600&\
                 MetricDataQueries.member.1.MetricStat.Stat=Sum"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "GetMetricData failed: {xml}");
    assert!(xml.contains("45"));
}

#[tokio::test]
async fn e2e_320_cloudwatch_alarm_tags_crud() {
    let srv = TestServer::spawn().await;
    let alarm = uid("tag-al");
    let _ = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=PutMetricAlarm&Version=2010-08-01&AlarmName={alarm}&Namespace=T&\
                 MetricName=M&Statistic=Sum&Period=60&EvaluationPeriods=1&Threshold=1&\
                 ComparisonOperator=GreaterThanThreshold"
            ),
        )
        .await;
    let arn = format!("arn:aws:cloudwatch:us-east-1:000000000000:alarm:{alarm}");

    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=TagResource&Version=2010-08-01&ResourceARN={arn}&Tags.member.1.Key=sev&\
                 Tags.member.1.Value=p1"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, listed) = srv
        .form_rpc(
            "monitoring",
            &format!("Action=ListTagsForResource&Version=2010-08-01&ResourceARN={arn}"),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(listed.contains("p1"));
    let (st, _) = srv
        .form_rpc(
            "monitoring",
            &format!(
                "Action=UntagResource&Version=2010-08-01&ResourceARN={arn}&TagKeys.member.1=sev"
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_321_logs_metric_filter_crud() {
    let srv = TestServer::spawn().await;
    let group = format!("/mf/{}", uid("g"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.PutMetricFilter",
            &json!({
                "logGroupName": group,
                "filterName": "err-count",
                "filterPattern": "ERROR",
                "metricTransformations": [{
                    "metricName": "AppErrors",
                    "metricNamespace": "App",
                    "metricValue": "1"
                }]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeMetricFilters",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(desc["metricFilters"].as_array().unwrap().len(), 1);

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteMetricFilter",
            &json!({ "logGroupName": group, "filterName": "err-count" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_322_logs_subscription_filter_crud() {
    let srv = TestServer::spawn().await;
    let group = format!("/sf/{}", uid("g"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.PutSubscriptionFilter",
            &json!({
                "logGroupName": group,
                "filterName": "to-lambda",
                "filterPattern": "WARN",
                "destinationArn": "arn:aws:lambda:us-east-1:000000000000:function:sink"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, desc) = srv
        .json_rpc(
            "Logs_20140328.DescribeSubscriptionFilters",
            &json!({ "logGroupName": group }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(desc["subscriptionFilters"].as_array().unwrap().len(), 1);

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteSubscriptionFilter",
            &json!({ "logGroupName": group, "filterName": "to-lambda" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_323_logs_resource_policy_crud() {
    let srv = TestServer::spawn().await;
    let pol_name = uid("lpol");
    let doc = json!({
        "Version": "2012-10-17",
        "Statement": [{ "Effect": "Allow", "Principal": { "Service": "es.amazonaws.com" }, "Action": "logs:PutLogEvents", "Resource": "*" }]
    })
    .to_string();

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.PutResourcePolicy",
            &json!({ "policyName": pol_name, "policyDocument": doc }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, desc) = srv
        .json_rpc("Logs_20140328.DescribeResourcePolicies", &json!({}))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        desc["resourcePolicies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["policyName"] == pol_name)
    );

    let (st, _) = srv
        .json_rpc(
            "Logs_20140328.DeleteResourcePolicy",
            &json!({ "policyName": pol_name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn e2e_324_logs_get_log_events_start_from_head_and_limit() {
    let srv = TestServer::spawn().await;
    let group = format!("/ord/{}", uid("g"));
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogGroup",
            &json!({ "logGroupName": group }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "Logs_20140328.CreateLogStream",
            &json!({ "logGroupName": group, "logStreamName": "s" }),
        )
        .await;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let _ = srv
        .json_rpc(
            "Logs_20140328.PutLogEvents",
            &json!({
                "logGroupName": group,
                "logStreamName": "s",
                "logEvents": [
                    { "timestamp": now - 300, "message": "m1" },
                    { "timestamp": now - 200, "message": "m2" },
                    { "timestamp": now - 100, "message": "m3" },
                    { "timestamp": now, "message": "m4" }
                ]
            }),
        )
        .await;

    let (st, head) = srv
        .json_rpc(
            "Logs_20140328.GetLogEvents",
            &json!({ "logGroupName": group, "logStreamName": "s", "startFromHead": true, "limit": 2 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let evs = head["events"].as_array().unwrap();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0]["message"], "m1");
    assert_eq!(evs[1]["message"], "m2");
}
