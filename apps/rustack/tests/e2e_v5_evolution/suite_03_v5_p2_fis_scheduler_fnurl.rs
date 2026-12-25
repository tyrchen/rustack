use std::collections::HashMap;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_lambda::{
    primitives::Blob,
    types::{Cors, Environment, FunctionCode, FunctionUrlAuthType, Runtime},
};
use aws_sdk_sqs::types::QueueAttributeName;
use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use crate::harness::{TestServer, minimal_lambda_zip, uid};

#[tokio::test]
async fn v5_015_fis_template_and_live_experiment_injects_and_cleans_up_ddb_fault() {
    let srv = TestServer::spawn_with(&["--enable-faults"], &[]).await;
    let ddb = srv.ddb();
    let table = uid("fis-tbl");

    ddb.create_table()
        .table_name(&table)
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

    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("k1".to_owned()))
        .item("val", AttributeValue::S("ok".to_owned()))
        .send()
        .await
        .unwrap();

    // 1. Create AWS FIS experiment template targeting DynamoDB GetItem with throttle fault.
    let template_body = json!({
        "description": "Throttle DynamoDB GetItem on orders table",
        "roleArn": "arn:aws:iam::000000000000:role/fis-exec",
        "stopConditions": [{ "source": "none" }],
        "targets": {
            "ddbTable": {
                "resourceType": "aws:dynamodb:table",
                "resourceArns": [format!("arn:aws:dynamodb:us-east-1:000000000000:table/{table}")],
                "selectionMode": "ALL"
            }
        },
        "actions": {
            "throttleReads": {
                "actionId": "aws:dynamodb:inject-api-throttle",
                "parameters": {
                    "operations": "GetItem",
                    "percentage": "100"
                },
                "targets": {
                    "Tables": "ddbTable"
                }
            }
        }
    });
    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/experimentTemplates",
            &[("content-type", "application/json")],
            Some(Bytes::from(template_body.to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let created: Value = serde_json::from_slice(&raw).unwrap();
    let tpl_id = created["experimentTemplate"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(tpl_id.starts_with("EXT"));

    // 2. Start FIS experiment -> live FaultRegistry rule activates immediately!
    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/experiments",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "experimentTemplateId": tpl_id }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let started: Value = serde_json::from_slice(&raw).unwrap();
    let exp_id = started["experiment"]["id"].as_str().unwrap().to_owned();
    assert_eq!(started["experiment"]["state"]["status"], "running");

    // 3. GetItem on target table now fails with ThrottlingException.
    let err = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".to_owned()))
        .send()
        .await
        .expect_err("FIS experiment must inject live DynamoDB throttle");
    let err_str = format!("{err:?}");
    assert!(
        err_str.contains("ThrottlingException") || err_str.contains("Rate exceeded"),
        "expected FIS ThrottlingException, got: {err_str}"
    );

    // 4. Stop FIS experiment -> installed fault rules are cleanly removed!
    let (st, raw) = srv
        .raw_http(Method::DELETE, &format!("/experiments/{exp_id}"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let stopped: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(stopped["experiment"]["state"]["status"], "stopped");

    // 5. GetItem succeeds again immediately!
    let out = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("k1".to_owned()))
        .send()
        .await
        .unwrap();
    assert_eq!(out.item().unwrap()["val"].as_s().unwrap(), "ok");

    // 6. Admin reset wipes all FIS templates & experiments.
    let (st, _) = srv
        .raw_http(Method::POST, "/_rustack/admin/reset", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let (st, raw) = srv
        .raw_http(Method::GET, "/experimentTemplates", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let list: Value = serde_json::from_slice(&raw).unwrap();
    assert!(list["experimentTemplates"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn v5_016_fis_post_execution_action_and_template_update_delete() {
    let srv = TestServer::spawn_with(&["--enable-faults"], &[]).await;
    let ddb = srv.ddb();
    let table = uid("fis-post-tbl");

    ddb.create_table()
        .table_name(&table)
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

    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/experimentTemplates",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "description": "v1",
                    "actions": {
                        "ambigWrite": {
                            "actionId": "aws:fis:inject-post-execution-error",
                            "parameters": {
                                "service": "dynamodb",
                                "operations": "PutItem",
                                "httpStatusCode": "500",
                                "errorCode": "InternalServerError"
                            }
                        }
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let tpl_id = serde_json::from_slice::<Value>(&raw).unwrap()["experimentTemplate"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Update template description.
    let (st, raw) = srv
        .raw_http(
            Method::PATCH,
            &format!("/experimentTemplates/{tpl_id}"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "description": "v2-updated" }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&raw).unwrap()["experimentTemplate"]["description"],
        "v2-updated"
    );

    // Start experiment: PutItem returns 500 YET commits the write!
    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/experiments",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({ "experimentTemplateId": tpl_id }).to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    let exp_id = serde_json::from_slice::<Value>(&raw).unwrap()["experiment"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let put_res = ddb
        .put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("ghost-fis".to_owned()))
        .send()
        .await;
    assert!(
        put_res.is_err(),
        "post-execution FIS fault must fail response"
    );

    // Stop experiment & verify the ghost write actually committed!
    let (st, _) = srv
        .raw_http(Method::DELETE, &format!("/experiments/{exp_id}"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    let fetched = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ghost-fis".to_owned()))
        .send()
        .await
        .unwrap();
    assert!(
        fetched.item().is_some(),
        "post-execution write must persist"
    );

    // Delete template.
    let (st, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/experimentTemplates/{tpl_id}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn v5_017_scheduler_at_rate_and_action_after_completion_deliver_to_sqs_via_simclock() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_name = uid("sched-q");
    let q_url = sqs
        .create_queue()
        .queue_name(&q_name)
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let q_attrs = sqs
        .get_queue_attributes()
        .queue_url(&q_url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap();
    let q_arn = q_attrs
        .attributes()
        .unwrap()
        .get(&QueueAttributeName::QueueArn)
        .unwrap()
        .clone();

    // Freeze SimClock at a known epoch so `at(...)` is 100% deterministic.
    let base_ms: i64 = 1_800_000_000_000;
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/clock/freeze",
            &[("content-type", "application/json")],
            Some(Bytes::from(json!({ "epochMs": base_ms }).to_string())),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Create a custom schedule group.
    let grp = uid("billing-grp");
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/schedule-groups/{grp}"),
            &[("content-type", "application/json")],
            Some(Bytes::from("{}")),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // 1. One-shot `at(...)` schedule 120s ahead (2027-01-15T08:02:00) with ActionAfterCompletion =
    //    DELETE.
    let at_ts = "2027-01-15T08:02:00";
    let one_shot = uid("oneshot");
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/schedules/{one_shot}"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "GroupName": grp,
                    "ScheduleExpression": format!("at({at_ts})"),
                    "ActionAfterCompletion": "DELETE",
                    "FlexibleTimeWindow": { "Mode": "OFF" },
                    "Target": {
                        "Arn": q_arn,
                        "RoleArn": "arn:aws:iam::000000000000:role/sched",
                        "Input": r#"{"kind":"oneshot"}"#
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // 2. Recurring `rate(1 minute)` schedule in default group.
    let recurring = uid("tick");
    let (st, _) = srv
        .raw_http(
            Method::POST,
            &format!("/schedules/{recurring}"),
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "ScheduleExpression": "rate(1 minute)",
                    "FlexibleTimeWindow": { "Mode": "OFF" },
                    "Target": {
                        "Arn": q_arn,
                        "RoleArn": "arn:aws:iam::000000000000:role/sched",
                        "Input": r#"{"kind":"rate"}"#
                    }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Advance SimClock by 180 seconds -> 1 one-shot + 3 rate ticks = 4 SQS messages!
    let adv = srv.advance_clock(180, false).await;
    assert_eq!(adv["scheduledRulesFired"].as_u64().unwrap(), 4);

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap();
    let bodies: Vec<String> = recv
        .messages()
        .iter()
        .filter_map(|m| m.body().map(str::to_owned))
        .collect();
    assert_eq!(bodies.len(), 4, "expected 4 scheduled messages: {bodies:?}");
    assert_eq!(bodies.iter().filter(|b| b.contains("oneshot")).count(), 1);
    assert_eq!(bodies.iter().filter(|b| b.contains("rate")).count(), 3);

    // Verify ActionAfterCompletion=DELETE removed the one-shot schedule.
    let (st, _) = srv
        .raw_http(
            Method::GET,
            &format!("/schedules/{one_shot}?groupName={grp}"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Verify recurring schedule is still present.
    let (st, _) = srv
        .raw_http(Method::GET, &format!("/schedules/{recurring}"), &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);

    // Admin reset wipes custom groups & schedules while keeping "default" group.
    let (st, _) = srv
        .raw_http(Method::POST, "/_rustack/admin/reset", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let (st, raw) = srv
        .raw_http(Method::GET, "/schedule-groups", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let groups = serde_json::from_slice::<Value>(&raw).unwrap();
    let names: Vec<&str> = groups["ScheduleGroups"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|g| g["Name"].as_str())
        .collect();
    assert_eq!(names, vec!["default"]);
}

async fn spawn_hot_reload_echo_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end;
                loop {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let hdr_str = String::from_utf8_lossy(&buf[..header_end]);
                let content_len: usize = hdr_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_len {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body_slice = &buf[header_end..buf.len().min(header_end + content_len)];
                let event: Value = serde_json::from_slice(body_slice).unwrap_or_default();
                let lambda_resp = json!({
                    "statusCode": 201,
                    "headers": {
                        "content-type": "application/json",
                        "x-fn-echo": "ok"
                    },
                    "cookies": ["session=v5-test"],
                    "body": json!({
                        "version": event["version"],
                        "rawPath": event["rawPath"],
                        "rawQueryString": event["rawQueryString"],
                        "method": event["requestContext"]["http"]["method"],
                        "body": event["body"],
                    }).to_string()
                })
                .to_string();
                let http_resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                     {}\r\nConnection: close\r\n\r\n{}",
                    lambda_resp.len(),
                    lambda_resp
                );
                let _ = stream.write_all(http_resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}/invoke"), handle)
}

#[tokio::test]
async fn v5_018_lambda_function_url_executes_hot_reload_cors_and_aws_iam_auth() {
    let (hot_url, _mock_task) = spawn_hot_reload_echo_server().await;
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let fn_name = uid("fnurl-live");

    let mut env_vars = HashMap::new();
    env_vars.insert("RUSTACK_DEV_ENDPOINT".to_owned(), hot_url);
    lambda
        .create_function()
        .function_name(&fn_name)
        .runtime(Runtime::Nodejs20x)
        .role("arn:aws:iam::000000000000:role/fnurl")
        .handler("index.handler")
        .environment(Environment::builder().set_variables(Some(env_vars)).build())
        .code(
            FunctionCode::builder()
                .zip_file(Blob::new(minimal_lambda_zip()))
                .build(),
        )
        .send()
        .await
        .unwrap();

    let url_cfg = lambda
        .create_function_url_config()
        .function_name(&fn_name)
        .auth_type(FunctionUrlAuthType::None)
        .cors(
            Cors::builder()
                .allow_origins("https://app.example.com")
                .allow_methods("GET")
                .allow_methods("POST")
                .allow_headers("x-trace-id")
                .allow_credentials(true)
                .max_age(600)
                .build(),
        )
        .send()
        .await
        .unwrap();
    assert!(
        url_cfg
            .function_url()
            .contains(&format!("/lambda-url/{fn_name}/"))
    );

    // 1. CORS preflight OPTIONS returns 204 + configured headers without invoking function.
    let (st, hdrs, _) = srv
        .raw_http_with_headers(
            Method::OPTIONS,
            &format!("/lambda-url/{fn_name}/orders/42"),
            &[("origin", "https://app.example.com")],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(
        hdrs.get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("https://app.example.com")
    );
    assert_eq!(
        hdrs.get("access-control-allow-credentials")
            .and_then(|v| v.to_str().ok()),
        Some("true")
    );

    // 2. Live POST executes through Function URL v2.0 event format & returns custom
    //    status/headers/cookies!
    let (st, hdrs, raw) = srv
        .raw_http_with_headers(
            Method::POST,
            &format!("/lambda-url/{fn_name}/orders/42?mode=fast"),
            &[
                ("origin", "https://app.example.com"),
                ("content-type", "application/json"),
            ],
            Some(Bytes::from(r#"{"item":"rust-book"}"#)),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(
        hdrs.get("x-fn-echo").and_then(|v| v.to_str().ok()),
        Some("ok")
    );
    assert_eq!(
        hdrs.get("set-cookie").and_then(|v| v.to_str().ok()),
        Some("session=v5-test")
    );
    let echoed: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(echoed["version"], "2.0");
    assert_eq!(echoed["rawPath"], "/orders/42");
    assert_eq!(echoed["rawQueryString"], "mode=fast");
    assert_eq!(echoed["method"], "POST");
    assert_eq!(echoed["body"], r#"{"item":"rust-book"}"#);

    // 3. Switch AuthType to AWS_IAM -> unsigned requests return 403, SigV4 requests succeed!
    lambda
        .update_function_url_config()
        .function_name(&fn_name)
        .auth_type(FunctionUrlAuthType::AwsIam)
        .send()
        .await
        .unwrap();

    let (st_unauth, _) = srv
        .raw_http(
            Method::GET,
            &format!("/lambda-url/{fn_name}/ping"),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_unauth, StatusCode::FORBIDDEN);

    let (st_sigv4, _) = srv
        .raw_http(
            Method::GET,
            &format!("/lambda-url/{fn_name}/ping"),
            &[(
                "authorization",
                "AWS4-HMAC-SHA256 \
                 Credential=AKIAIOSFODNN7EXAMPLE/20261225/us-east-1/lambda/aws4_request, \
                 SignedHeaders=host, Signature=deadbeef",
            )],
            None,
        )
        .await
        .unwrap();
    assert_eq!(st_sigv4, StatusCode::CREATED);
}

#[tokio::test]
async fn v5_019_v5_p2_full_9_dimension_lifecycle_closure_for_fis_and_scheduler() {
    let srv = TestServer::spawn().await;

    let (st, raw) = srv
        .raw_http(Method::GET, "/_localstack/health", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let health: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(health["services"]["fis"], "running");
    assert_eq!(health["services"]["scheduler"], "running");

    let (st, raw) = srv
        .raw_http(Method::GET, "/_rustack/lifecycle", &[], None)
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let report: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(report["closed"], Value::Bool(true), "gaps: {report}");
    assert!(report["closureGaps"].as_array().unwrap().is_empty());
}
