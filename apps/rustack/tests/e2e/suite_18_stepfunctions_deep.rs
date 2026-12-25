//! Suite 18: Step Functions ASL Semantics, Intrinsics, Map/Parallel, Express Sync,
//! History, Tags, Lambda Tasks, Retry/Catch, Optimized Integrations & Validation
//! (18 tests: e2e_181..e2e_198).

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, Runtime},
};
use aws_sdk_sfn::types::{ExecutionStatus, StateMachineType, Tag};
use serde_json::{Value, json};

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

async fn run_sfn_to_completion(
    sfn: &aws_sdk_sfn::Client,
    sm_arn: &str,
    input: &str,
) -> (ExecutionStatus, Option<String>) {
    let exec_arn = sfn
        .start_execution()
        .state_machine_arn(sm_arn)
        .input(input)
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let d = sfn
            .describe_execution()
            .execution_arn(&exec_arn)
            .send()
            .await
            .unwrap();
        if *d.status() != ExecutionStatus::Running {
            return (d.status().clone(), d.output().map(str::to_owned));
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "sfn execution timed out"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

#[tokio::test]
async fn e2e_181_sfn_choice_operators_and_or_not_matches_present_default() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "Route",
        "States": {
            "Route": {
                "Type": "Choice",
                "Choices": [
                    {
                        "And": [
                            { "Variable": "$.score", "NumericGreaterThanEquals": 90 },
                            { "Variable": "$.name", "StringMatches": "vip-*" },
                            { "Not": { "Variable": "$.banned", "BooleanEquals": true } }
                        ],
                        "Next": "Gold"
                    },
                    {
                        "Variable": "$.coupon",
                        "IsPresent": true,
                        "Next": "Promo"
                    }
                ],
                "Default": "Standard"
            },
            "Gold": { "Type": "Pass", "Result": { "tier": "gold" }, "End": true },
            "Promo": { "Type": "Pass", "Result": { "tier": "promo" }, "End": true },
            "Standard": { "Type": "Pass", "Result": { "tier": "standard" }, "End": true }
        }
    })
    .to_string();

    let sm = sfn
        .create_state_machine()
        .name(uid("choice-ops"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .r#type(StateMachineType::Standard)
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let (st1, out1) = run_sfn_to_completion(
        &sfn,
        &sm,
        r#"{"score":95,"name":"vip-alice","banned":false}"#,
    )
    .await;
    assert_eq!(st1, ExecutionStatus::Succeeded);
    assert!(out1.unwrap().contains("\"tier\":\"gold\""));

    let (st2, out2) = run_sfn_to_completion(&sfn, &sm, r#"{"score":50,"coupon":"SAVE10"}"#).await;
    assert_eq!(st2, ExecutionStatus::Succeeded);
    assert!(out2.unwrap().contains("\"tier\":\"promo\""));

    let (st3, out3) = run_sfn_to_completion(&sfn, &sm, r#"{"score":10,"name":"guest"}"#).await;
    assert_eq!(st3, ExecutionStatus::Succeeded);
    assert!(out3.unwrap().contains("\"tier\":\"standard\""));
}

#[tokio::test]
async fn e2e_182_sfn_paths_and_intrinsic_functions() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "Transform",
        "States": {
            "Transform": {
                "Type": "Pass",
                "InputPath": "$.payload",
                "Parameters": {
                    "greeting.$": "States.Format('Hello {}, order #{}', $.user, $.id)",
                    "pair.$": "States.Array($.user, $.id)",
                    "serialized.$": "States.JsonToString($.meta)",
                    "parsed.$": "States.StringToJson($.rawJson)",
                    "reqId.$": "States.UUID()"
                },
                "ResultPath": "$.computed",
                "OutputPath": "$.computed",
                "End": true
            }
        }
    })
    .to_string();

    let sm = sfn
        .create_state_machine()
        .name(uid("intrinsics"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let input = json!({
        "payload": {
            "user": "Lin",
            "id": 77,
            "meta": { "k": "v" },
            "rawJson": "{\"ok\":true}"
        }
    })
    .to_string();
    let (st, out) = run_sfn_to_completion(&sfn, &sm, &input).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    let v: Value = serde_json::from_str(&out.unwrap()).unwrap();
    assert_eq!(v["greeting"], "Hello Lin, order #77");
    assert_eq!(v["pair"], json!(["Lin", 77]));
    assert_eq!(v["parsed"]["ok"], true);
    assert!(v["reqId"].as_str().unwrap().len() >= 32);
}

#[tokio::test]
async fn e2e_183_sfn_map_max_concurrency_and_item_selector_context() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "FanMap",
        "States": {
            "FanMap": {
                "Type": "Map",
                "ItemsPath": "$.items",
                "MaxConcurrency": 2,
                "ItemSelector": {
                    "idx.$": "$$.Map.Item.Index",
                    "val.$": "$$.Map.Item.Value",
                    "prefix.$": "$.prefix"
                },
                "ItemProcessor": {
                    "StartAt": "FormatItem",
                    "States": {
                        "FormatItem": {
                            "Type": "Pass",
                            "Parameters": {
                                "tag.$": "States.Format('{}-{}:{}', $.prefix, $.idx, $.val)"
                            },
                            "End": true
                        }
                    }
                },
                "End": true
            }
        }
    })
    .to_string();

    let sm = sfn
        .create_state_machine()
        .name(uid("map-sel"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let (st, out) =
        run_sfn_to_completion(&sfn, &sm, r#"{"prefix":"job","items":["a","b","c"]}"#).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    let arr: Value = serde_json::from_str(&out.unwrap()).unwrap();
    assert_eq!(arr[0]["tag"], "job-0:a");
    assert_eq!(arr[1]["tag"], "job-1:b");
    assert_eq!(arr[2]["tag"], "job-2:c");
}

#[tokio::test]
async fn e2e_184_sfn_parallel_branch_order_and_catch_recovery() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "RunThree",
        "States": {
            "RunThree": {
                "Type": "Parallel",
                "Branches": [
                    { "StartAt": "B1", "States": { "B1": { "Type": "Pass", "Result": "first", "End": true } } },
                    { "StartAt": "B2", "States": { "B2": { "Type": "Fail", "Error": "BranchBoom", "Cause": "oops" } } },
                    { "StartAt": "B3", "States": { "B3": { "Type": "Pass", "Result": "third", "End": true } } }
                ],
                "Catch": [{
                    "ErrorEquals": ["BranchBoom"],
                    "ResultPath": "$.caught",
                    "Next": "Recovered"
                }],
                "End": true
            },
            "Recovered": {
                "Type": "Pass",
                "Parameters": {
                    "status": "degraded",
                    "err.$": "$.caught.Error"
                },
                "End": true
            }
        }
    })
    .to_string();

    let sm = sfn
        .create_state_machine()
        .name(uid("par-catch"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let (st, out) = run_sfn_to_completion(&sfn, &sm, "{}").await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    let v: Value = serde_json::from_str(&out.unwrap()).unwrap();
    assert_eq!(v["status"], "degraded");
    assert_eq!(v["err"], "BranchBoom");
}

#[tokio::test]
async fn e2e_185_sfn_express_state_machine_rejection_and_standard_support() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "Quick",
        "States": {
            "Quick": { "Type": "Pass", "Result": { "standard": true }, "End": true }
        }
    })
    .to_string();

    // EXPRESS type is explicitly rejected with StateMachineTypeNotSupported
    let express_err = sfn
        .create_state_machine()
        .name(uid("expr-sm"))
        .definition(&def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .r#type(StateMachineType::Express)
        .send()
        .await;
    assert!(
        express_err.is_err(),
        "EXPRESS state machine must return StateMachineTypeNotSupported"
    );

    // STANDARD state machine runs to completion cleanly
    let sm = sfn
        .create_state_machine()
        .name(uid("std-sm"))
        .definition(&def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .r#type(StateMachineType::Standard)
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();
    let (st, out) = run_sfn_to_completion(&sfn, &sm, r#"{"in":1}"#).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert!(out.unwrap().contains("\"standard\":true"));
}

#[tokio::test]
async fn e2e_186_sfn_duplicate_execution_name_conflict() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "P",
        "States": { "P": { "Type": "Pass", "End": true } }
    })
    .to_string();
    let sm = sfn
        .create_state_machine()
        .name(uid("dupexec-sm"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let exec_name = uid("same-exec");
    sfn.start_execution()
        .state_machine_arn(&sm)
        .name(&exec_name)
        .input(r#"{"a":1}"#)
        .send()
        .await
        .unwrap();

    // Same name with different input must fail with ExecutionAlreadyExists
    let dup = sfn
        .start_execution()
        .state_machine_arn(&sm)
        .name(&exec_name)
        .input(r#"{"a":2}"#)
        .send()
        .await;
    assert!(dup.is_err());
}

#[tokio::test]
async fn e2e_187_sfn_list_describe_and_list_executions_status_filter() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "Check",
        "States": {
            "Check": {
                "Type": "Choice",
                "Choices": [{ "Variable": "$.ok", "BooleanEquals": true, "Next": "Ok" }],
                "Default": "Bad"
            },
            "Ok": { "Type": "Succeed" },
            "Bad": { "Type": "Fail", "Error": "NotOk" }
        }
    })
    .to_string();
    let sm = sfn
        .create_state_machine()
        .name(uid("list-sm"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let _ = run_sfn_to_completion(&sfn, &sm, r#"{"ok":true}"#).await;
    let _ = run_sfn_to_completion(&sfn, &sm, r#"{"ok":false}"#).await;

    let listed_sm = sfn.list_state_machines().send().await.unwrap();
    assert!(
        listed_sm
            .state_machines()
            .iter()
            .any(|m| m.state_machine_arn() == sm)
    );
    let desc = sfn
        .describe_state_machine()
        .state_machine_arn(&sm)
        .send()
        .await
        .unwrap();
    assert_eq!(desc.state_machine_arn(), sm);

    let ok_execs = sfn
        .list_executions()
        .state_machine_arn(&sm)
        .status_filter(ExecutionStatus::Succeeded)
        .send()
        .await
        .unwrap();
    assert_eq!(ok_execs.executions().len(), 1);

    let bad_execs = sfn
        .list_executions()
        .state_machine_arn(&sm)
        .status_filter(ExecutionStatus::Failed)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_execs.executions().len(), 1);
}

#[tokio::test]
async fn e2e_188_sfn_get_execution_history_reverse_order() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "StepA",
        "States": {
            "StepA": { "Type": "Pass", "Next": "StepB" },
            "StepB": { "Type": "Pass", "End": true }
        }
    })
    .to_string();
    let sm = sfn
        .create_state_machine()
        .name(uid("hist-rev"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();
    let exec_arn = sfn
        .start_execution()
        .state_machine_arn(&sm)
        .input("{}")
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let d = sfn
            .describe_execution()
            .execution_arn(&exec_arn)
            .send()
            .await
            .unwrap();
        if *d.status() == ExecutionStatus::Succeeded {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    let fwd = sfn
        .get_execution_history()
        .execution_arn(&exec_arn)
        .reverse_order(false)
        .send()
        .await
        .unwrap();
    let rev = sfn
        .get_execution_history()
        .execution_arn(&exec_arn)
        .reverse_order(true)
        .send()
        .await
        .unwrap();
    assert!(fwd.events().len() >= 4);
    assert_eq!(
        fwd.events().first().unwrap().id(),
        rev.events().last().unwrap().id()
    );
    assert_eq!(
        fwd.events().last().unwrap().id(),
        rev.events().first().unwrap().id()
    );
}

#[tokio::test]
async fn e2e_189_sfn_tags_crud_on_state_machine() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let sm = sfn
        .create_state_machine()
        .name(uid("tag-sm"))
        .definition(r#"{"StartAt":"P","States":{"P":{"Type":"Pass","End":true}}}"#)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    sfn.tag_resource()
        .resource_arn(&sm)
        .tags(Tag::builder().key("team").value("workflows").build())
        .send()
        .await
        .unwrap();
    let listed = sfn
        .list_tags_for_resource()
        .resource_arn(&sm)
        .send()
        .await
        .unwrap();
    assert!(
        listed
            .tags()
            .iter()
            .any(|t| t.key() == Some("team") && t.value() == Some("workflows"))
    );

    sfn.untag_resource()
        .resource_arn(&sm)
        .tag_keys("team")
        .send()
        .await
        .unwrap();
    let listed2 = sfn
        .list_tags_for_resource()
        .resource_arn(&sm)
        .send()
        .await
        .unwrap();
    assert!(listed2.tags().is_empty());
}

#[tokio::test]
async fn e2e_190_sfn_delete_state_machine_blocks_further_starts() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let sm = sfn
        .create_state_machine()
        .name(uid("del-sm"))
        .definition(r#"{"StartAt":"P","States":{"P":{"Type":"Pass","End":true}}}"#)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    sfn.delete_state_machine()
        .state_machine_arn(&sm)
        .send()
        .await
        .unwrap();
    assert!(
        sfn.start_execution()
            .state_machine_arn(&sm)
            .input("{}")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_191_sfn_optimized_dynamodb_update_item_and_delete_item() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let sfn = srv.sfn();
    let table = uid("sfn-ddb-upd");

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
        .item("pk", AttributeValue::S("keep".into()))
        .item("cnt", AttributeValue::N("10".into()))
        .send()
        .await
        .unwrap();
    ddb.put_item()
        .table_name(&table)
        .item("pk", AttributeValue::S("drop".into()))
        .send()
        .await
        .unwrap();

    let def = json!({
        "StartAt": "IncCounter",
        "States": {
            "IncCounter": {
                "Type": "Task",
                "Resource": "arn:aws:states:::dynamodb:updateItem",
                "Parameters": {
                    "TableName": table,
                    "Key": { "pk": { "S": "keep" } },
                    "UpdateExpression": "SET cnt = cnt + :inc",
                    "ExpressionAttributeValues": { ":inc": { "N": "5" } }
                },
                "Next": "RemoveOld"
            },
            "RemoveOld": {
                "Type": "Task",
                "Resource": "arn:aws:states:::dynamodb:deleteItem",
                "Parameters": {
                    "TableName": table,
                    "Key": { "pk": { "S": "drop" } }
                },
                "End": true
            }
        }
    })
    .to_string();

    let sm = sfn
        .create_state_machine()
        .name(uid("sfn-ddb-ud"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let (st, _) = run_sfn_to_completion(&sfn, &sm, "{}").await;
    assert_eq!(st, ExecutionStatus::Succeeded);

    let keep = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("keep".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(keep.item().unwrap()["cnt"].as_n().unwrap(), "15");
    let drop = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("drop".into()))
        .send()
        .await
        .unwrap();
    assert!(drop.item().is_none());
}

#[tokio::test]
async fn e2e_192_sfn_optimized_s3_put_and_get_object_relay() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let sfn = srv.sfn();
    let bucket = uid("sfn-s3-relay");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let def = json!({
        "StartAt": "WriteObj",
        "States": {
            "WriteObj": {
                "Type": "Task",
                "Resource": "arn:aws:states:::s3:putObject",
                "Parameters": {
                    "Bucket": bucket,
                    "Key": "step.txt",
                    "Body": "relayed-from-sfn"
                },
                "Next": "ReadObj"
            },
            "ReadObj": {
                "Type": "Task",
                "Resource": "arn:aws:states:::s3:getObject",
                "Parameters": {
                    "Bucket": bucket,
                    "Key": "step.txt"
                },
                "End": true
            }
        }
    })
    .to_string();

    let sm = sfn
        .create_state_machine()
        .name(uid("sfn-s3-sm"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let (st, out) = run_sfn_to_completion(&sfn, &sm, "{}").await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert!(out.unwrap().contains("relayed-from-sfn"));
}

#[tokio::test]
async fn e2e_193_sfn_task_invokes_hot_reload_lambda_into_choice() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let sfn = srv.sfn();

    let (dev_url, _cap, _task) = spawn_mock_http_server(|req| {
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
        let amount = ev["amount"].as_i64().unwrap_or(0);
        (
            200,
            vec![],
            json!({ "approved": amount <= 1000 }).to_string(),
        )
    })
    .await;

    let fn_arn = lambda
        .create_function()
        .function_name(uid("sfn-risk-fn"))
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
        .unwrap()
        .function_arn()
        .unwrap()
        .to_owned();

    let def = json!({
        "StartAt": "CheckRisk",
        "States": {
            "CheckRisk": {
                "Type": "Task",
                "Resource": fn_arn,
                "Next": "Decide"
            },
            "Decide": {
                "Type": "Choice",
                "Choices": [{ "Variable": "$.approved", "BooleanEquals": true, "Next": "Accept" }],
                "Default": "Reject"
            },
            "Accept": { "Type": "Pass", "Result": { "decision": "ACCEPT" }, "End": true },
            "Reject": { "Type": "Pass", "Result": { "decision": "REJECT" }, "End": true }
        }
    })
    .to_string();

    let sm = sfn
        .create_state_machine()
        .name(uid("sfn-lam-sm"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let (st, out) = run_sfn_to_completion(&sfn, &sm, r#"{"amount":500}"#).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert!(out.unwrap().contains("ACCEPT"));
}

#[tokio::test]
async fn e2e_194_sfn_task_retry_recovers_after_transient_failures() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let sfn = srv.sfn();

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_bg = Arc::clone(&attempts);
    let (dev_url, _cap, _task) = spawn_mock_http_server(move |_req| {
        let n = attempts_bg.fetch_add(1, Ordering::SeqCst);
        if n < 2 {
            (
                500,
                vec![("x-amz-function-error".to_owned(), "Unhandled".to_owned())],
                json!({ "errorType": "TransientErr", "errorMessage": "try again" }).to_string(),
            )
        } else {
            (
                200,
                vec![],
                json!({ "recoveredOnAttempt": n + 1 }).to_string(),
            )
        }
    })
    .await;

    let fn_arn = lambda
        .create_function()
        .function_name(uid("sfn-flaky-fn"))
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
        .unwrap()
        .function_arn()
        .unwrap()
        .to_owned();

    let def = json!({
        "StartAt": "FlakyCall",
        "States": {
            "FlakyCall": {
                "Type": "Task",
                "Resource": fn_arn,
                "Retry": [{
                    "ErrorEquals": ["States.ALL"],
                    "IntervalSeconds": 1,
                    "MaxAttempts": 3,
                    "BackoffRate": 1.0
                }],
                "End": true
            }
        }
    })
    .to_string();

    let sm = sfn
        .create_state_machine()
        .name(uid("sfn-retry-sm"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let (st, out) = run_sfn_to_completion(&sfn, &sm, "{}").await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert!(out.unwrap().contains("\"recoveredOnAttempt\":3"));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn e2e_195_sfn_task_retry_exhausted_triggers_catch_compensation() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let sfn = srv.sfn();

    let (dev_url, _cap, _task) = spawn_mock_http_server(|_req| {
        (
            500,
            vec![("x-amz-function-error".to_owned(), "Unhandled".to_owned())],
            json!({ "errorType": "PermanentErr", "errorMessage": "dead" }).to_string(),
        )
    })
    .await;

    let fn_arn = lambda
        .create_function()
        .function_name(uid("sfn-dead-fn"))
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
        .unwrap()
        .function_arn()
        .unwrap()
        .to_owned();

    let def = json!({
        "StartAt": "AlwaysFails",
        "States": {
            "AlwaysFails": {
                "Type": "Task",
                "Resource": fn_arn,
                "Retry": [{
                    "ErrorEquals": ["States.ALL"],
                    "IntervalSeconds": 1,
                    "MaxAttempts": 1
                }],
                "Catch": [{
                    "ErrorEquals": ["States.ALL"],
                    "ResultPath": "$.failure",
                    "Next": "Compensate"
                }],
                "End": true
            },
            "Compensate": {
                "Type": "Pass",
                "Parameters": {
                    "compensated": true,
                    "originalOrder.$": "$.orderId",
                    "err.$": "$.failure.Error"
                },
                "End": true
            }
        }
    })
    .to_string();

    let sm = sfn
        .create_state_machine()
        .name(uid("sfn-comp-sm"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let (st, out) = run_sfn_to_completion(&sfn, &sm, r#"{"orderId":"ord-99"}"#).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    let v: Value = serde_json::from_str(&out.unwrap()).unwrap();
    assert_eq!(v["compensated"], true);
    assert_eq!(v["originalOrder"], "ord-99");
}

#[tokio::test]
async fn e2e_196_sfn_pass_result_path_null_preserves_input_and_succeed() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "DiscardResult",
        "States": {
            "DiscardResult": {
                "Type": "Pass",
                "Result": { "shouldBeDropped": true },
                "ResultPath": null,
                "Next": "Finish"
            },
            "Finish": { "Type": "Succeed" }
        }
    })
    .to_string();

    let sm = sfn
        .create_state_machine()
        .name(uid("sfn-nullrp"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let (st, out) = run_sfn_to_completion(&sfn, &sm, r#"{"keepMe":"yes"}"#).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    let v: Value = serde_json::from_str(&out.unwrap()).unwrap();
    assert_eq!(v["keepMe"], "yes");
    assert!(v.get("shouldBeDropped").is_none());
}

#[tokio::test]
async fn e2e_197_sfn_wait_seconds_path_dynamic_zero_delay() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "DynWait",
        "States": {
            "DynWait": { "Type": "Wait", "SecondsPath": "$.delaySecs", "Next": "Done" },
            "Done": { "Type": "Pass", "Result": { "waitedDynamic": true }, "End": true }
        }
    })
    .to_string();

    let sm = sfn
        .create_state_machine()
        .name(uid("sfn-dynwait"))
        .definition(def)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let (st, out) = run_sfn_to_completion(&sfn, &sm, r#"{"delaySecs":0}"#).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert!(out.unwrap().contains("\"waitedDynamic\":true"));
}

#[tokio::test]
async fn e2e_198_sfn_validate_state_machine_definition_ok_and_fail() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let ok_out = sfn
        .validate_state_machine_definition()
        .definition(
            json!({
                "StartAt": "Hello",
                "States": { "Hello": { "Type": "Pass", "End": true } }
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        ok_out.result(),
        &aws_sdk_sfn::types::ValidateStateMachineDefinitionResultCode::Ok
    );

    let bad_out = sfn
        .validate_state_machine_definition()
        .definition(r#"{"StartAt":"MissingState","States":{}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(
        bad_out.result(),
        &aws_sdk_sfn::types::ValidateStateMachineDefinitionResultCode::Fail
    );
    assert!(!bad_out.diagnostics().is_empty());
}
