//! Suite 26: Step Functions Comprehensive ASL Operators, Intrinsic Functions,
//! Nested Map/Parallel, Catch Priority, ResultSelector, Context Object & Dynamic Tasks
//! (18 tests: e2e_325..e2e_342).

use std::time::Duration;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, Runtime},
};
use aws_sdk_sfn::types::ExecutionStatus;
use serde_json::{Value, json};

use super::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

async fn run_asl(sfn: &aws_sdk_sfn::Client, def: Value, input: Value) -> (ExecutionStatus, Value) {
    let sm = sfn
        .create_state_machine()
        .name(uid("asl"))
        .definition(def.to_string())
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();
    let exec = sfn
        .start_execution()
        .state_machine_arn(&sm)
        .input(input.to_string())
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let d = sfn
            .describe_execution()
            .execution_arn(&exec)
            .send()
            .await
            .unwrap();
        if *d.status() != ExecutionStatus::Running {
            let out = d
                .output()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or(Value::Null);
            return (d.status().clone(), out);
        }
        assert!(tokio::time::Instant::now() < deadline, "ASL timed out");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test]
async fn e2e_325_sfn_choice_string_comparison_and_equals_path() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Cmp",
        "States": {
            "Cmp": {
                "Type": "Choice",
                "Choices": [
                    { "Variable": "$.a", "StringEqualsPath": "$.b", "Next": "Eq" },
                    { "Variable": "$.a", "StringLessThan": "m", "Next": "Low" }
                ],
                "Default": "High"
            },
            "Eq": { "Type": "Pass", "Result": "eq", "End": true },
            "Low": { "Type": "Pass", "Result": "low", "End": true },
            "High": { "Type": "Pass", "Result": "high", "End": true }
        }
    });
    let (s1, o1) = run_asl(&srv.sfn(), def.clone(), json!({"a":"foo","b":"foo"})).await;
    assert_eq!((s1, o1), (ExecutionStatus::Succeeded, json!("eq")));
    let (s2, o2) = run_asl(&srv.sfn(), def.clone(), json!({"a":"beta","b":"z"})).await;
    assert_eq!((s2, o2), (ExecutionStatus::Succeeded, json!("low")));
    let (s3, o3) = run_asl(&srv.sfn(), def, json!({"a":"omega","b":"a"})).await;
    assert_eq!((s3, o3), (ExecutionStatus::Succeeded, json!("high")));
}

#[tokio::test]
async fn e2e_326_sfn_choice_type_predicates_numeric_string_bool_null() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Check",
        "States": {
            "Check": {
                "Type": "Choice",
                "Choices": [
                    { "Variable": "$.v", "IsNumeric": true, "Next": "Num" },
                    { "Variable": "$.v", "IsString": true, "Next": "Str" },
                    { "Variable": "$.v", "IsBoolean": true, "Next": "Bool" },
                    { "Variable": "$.v", "IsNull": true, "Next": "Null" }
                ],
                "Default": "Other"
            },
            "Num": { "Type": "Pass", "Result": "num", "End": true },
            "Str": { "Type": "Pass", "Result": "str", "End": true },
            "Bool": { "Type": "Pass", "Result": "bool", "End": true },
            "Null": { "Type": "Pass", "Result": "null", "End": true },
            "Other": { "Type": "Pass", "Result": "other", "End": true }
        }
    });
    let sfn = srv.sfn();
    assert_eq!(run_asl(&sfn, def.clone(), json!({"v": 42})).await.1, "num");
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({"v": "hi"})).await.1,
        "str"
    );
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({"v": true})).await.1,
        "bool"
    );
    assert_eq!(run_asl(&sfn, def, json!({"v": null})).await.1, "null");
}

#[tokio::test]
async fn e2e_327_sfn_choice_timestamp_comparisons() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Ts",
        "States": {
            "Ts": {
                "Type": "Choice",
                "Choices": [{
                    "Variable": "$.ts",
                    "TimestampGreaterThan": "2025-01-01T00:00:00Z",
                    "Next": "After"
                }],
                "Default": "Before"
            },
            "After": { "Type": "Pass", "Result": "after", "End": true },
            "Before": { "Type": "Pass", "Result": "before", "End": true }
        }
    });
    let sfn = srv.sfn();
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({"ts": "2026-06-01T00:00:00Z"}))
            .await
            .1,
        "after"
    );
    assert_eq!(
        run_asl(&sfn, def, json!({"ts": "2024-06-01T00:00:00Z"}))
            .await
            .1,
        "before"
    );
}

#[tokio::test]
async fn e2e_328_sfn_intrinsics_array_operations() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Arr",
        "States": {
            "Arr": {
                "Type": "Pass",
                "Parameters": {
                    "parts.$": "States.ArrayPartition($.nums, 2)",
                    "has3.$": "States.ArrayContains($.nums, 3)",
                    "range.$": "States.ArrayRange(1, 5, 2)",
                    "len.$": "States.ArrayLength($.nums)",
                    "uniq.$": "States.ArrayUnique($.dups)",
                    "item.$": "States.ArrayGetItem($.nums, 2)"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(
        &srv.sfn(),
        def,
        json!({"nums": [1, 2, 3, 4], "dups": [1, 1, 2, 3, 2]}),
    )
    .await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["parts"], json!([[1, 2], [3, 4]]));
    assert_eq!(out["has3"], true);
    assert_eq!(out["range"], json!([1, 3, 5]));
    assert_eq!(out["len"], 4);
    assert_eq!(out["uniq"], json!([1, 2, 3]));
    assert_eq!(out["item"], 3);
}

#[tokio::test]
async fn e2e_329_sfn_intrinsics_math_add_and_random() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Math",
        "States": {
            "Math": {
                "Type": "Pass",
                "Parameters": {
                    "sum.$": "States.MathAdd($.a, $.b)",
                    "rnd.$": "States.MathRandom(10, 20)"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({"a": 17, "b": -5})).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["sum"], 12);
    let r = out["rnd"].as_i64().unwrap();
    assert!((10..20).contains(&r));
}

#[tokio::test]
async fn e2e_330_sfn_intrinsics_base64_and_hash() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Enc",
        "States": {
            "Enc": {
                "Type": "Pass",
                "Parameters": {
                    "b64.$": "States.Base64Encode($.txt)",
                    "sha.$": "States.Hash($.txt, 'SHA-256')"
                },
                "Next": "Dec"
            },
            "Dec": {
                "Type": "Pass",
                "Parameters": {
                    "roundtrip.$": "States.Base64Decode($.b64)",
                    "sha.$": "$.sha"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({"txt": "rustack-asl"})).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["roundtrip"], "rustack-asl");
    assert_eq!(out["sha"].as_str().unwrap().len(), 64);
}

#[tokio::test]
async fn e2e_331_sfn_intrinsics_string_split_and_json_merge() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Str",
        "States": {
            "Str": {
                "Type": "Pass",
                "Parameters": {
                    "tokens.$": "States.StringSplit($.csv, ',')",
                    "merged.$": "States.JsonMerge($.left, $.right, false)"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(
        &srv.sfn(),
        def,
        json!({"csv": "a,b,c", "left": {"x": 1, "y": 2}, "right": {"y": 9, "z": 3}}),
    )
    .await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["tokens"], json!(["a", "b", "c"]));
    assert_eq!(out["merged"], json!({"x": 1, "y": 9, "z": 3}));
}

#[tokio::test]
async fn e2e_332_sfn_map_empty_array_returns_empty_list() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "EmptyMap",
        "States": {
            "EmptyMap": {
                "Type": "Map",
                "ItemsPath": "$.items",
                "ItemProcessor": {
                    "StartAt": "P",
                    "States": { "P": { "Type": "Pass", "End": true } }
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({"items": []})).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out, json!([]));
}

#[tokio::test]
async fn e2e_333_sfn_map_nested_inside_parallel_and_choice() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Par",
        "States": {
            "Par": {
                "Type": "Parallel",
                "Branches": [
                    {
                        "StartAt": "M",
                        "States": {
                            "M": {
                                "Type": "Map",
                                "ItemsPath": "$.nums",
                                "ItemProcessor": {
                                    "StartAt": "Inc",
                                    "States": {
                                        "Inc": {
                                            "Type": "Pass",
                                            "Parameters": { "v.$": "States.MathAdd($, 1)" },
                                            "End": true
                                        }
                                    }
                                },
                                "End": true
                            }
                        }
                    },
                    {
                        "StartAt": "Ch",
                        "States": {
                            "Ch": {
                                "Type": "Choice",
                                "Choices": [{ "Variable": "$.flag", "BooleanEquals": true, "Next": "Y" }],
                                "Default": "N"
                            },
                            "Y": { "Type": "Pass", "Result": "yes", "End": true },
                            "N": { "Type": "Pass", "Result": "no", "End": true }
                        }
                    }
                ],
                "End": true
            }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({"nums": [10, 20], "flag": true})).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out[0], json!([{"v": 11}, {"v": 21}]));
    assert_eq!(out[1], json!("yes"));
}

#[tokio::test]
async fn e2e_334_sfn_catch_priority_specific_error_before_states_all() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Par",
        "States": {
            "Par": {
                "Type": "Parallel",
                "Branches": [{
                    "StartAt": "F",
                    "States": { "F": { "Type": "Fail", "Error": "SpecificErr", "Cause": "exact" } }
                }],
                "Catch": [
                    { "ErrorEquals": ["SpecificErr"], "Next": "SpecificHandler" },
                    { "ErrorEquals": ["States.ALL"], "Next": "FallbackHandler" }
                ],
                "End": true
            },
            "SpecificHandler": { "Type": "Pass", "Result": "matched-specific", "End": true },
            "FallbackHandler": { "Type": "Pass", "Result": "matched-all", "End": true }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({})).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out, json!("matched-specific"));
}

#[tokio::test]
async fn e2e_335_sfn_result_selector_reshapes_task_output() {
    let srv = TestServer::spawn().await;
    let lambda = srv.lambda();
    let (dev_url, _c, _t) = spawn_mock_http_server(|_req| {
        (
            200,
            vec![],
            json!({ "id": "x1", "secret": "drop-me", "score": 99 }).to_string(),
        )
    })
    .await;
    let fn_arn = lambda
        .create_function()
        .function_name(uid("rsel"))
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
        "StartAt": "Call",
        "States": {
            "Call": {
                "Type": "Task",
                "Resource": fn_arn,
                "ResultSelector": {
                    "onlyScore.$": "$.score",
                    "tag": "selected"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({})).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out, json!({"onlyScore": 99, "tag": "selected"}));
}

#[tokio::test]
async fn e2e_336_sfn_context_object_execution_and_state_metadata() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "InspectCtx",
        "States": {
            "InspectCtx": {
                "Type": "Pass",
                "Parameters": {
                    "stateName.$": "$$.State.Name",
                    "execId.$": "$$.Execution.Id",
                    "execName.$": "$$.Execution.Name",
                    "smName.$": "$$.StateMachine.Name"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({})).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["stateName"], "InspectCtx");
    assert!(out["execId"].as_str().unwrap().contains(":execution:"));
    assert!(!out["execName"].as_str().unwrap().is_empty());
    assert!(!out["smName"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn e2e_337_sfn_optimized_sqs_send_with_dynamic_jsonpath_params() {
    let srv = TestServer::spawn().await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("sfn-dyn-q"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let def = json!({
        "StartAt": "Enqueue",
        "States": {
            "Enqueue": {
                "Type": "Task",
                "Resource": "arn:aws:states:::sqs:sendMessage",
                "Parameters": {
                    "QueueUrl.$": "$.q",
                    "MessageBody.$": "$.msg"
                },
                "End": true
            }
        }
    });
    let (st, _) = run_asl(&srv.sfn(), def, json!({"q": q_url, "msg": "dynamic-337"})).await;
    assert_eq!(st, ExecutionStatus::Succeeded);

    let recv = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(recv.messages()[0].body(), Some("dynamic-337"));
}

#[tokio::test]
async fn e2e_338_sfn_optimized_ddb_get_item_present_and_missing_branch() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let table = uid("sfn-get");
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
        .item("pk", AttributeValue::S("hit".into()))
        .item("val", AttributeValue::S("found-it".into()))
        .send()
        .await
        .unwrap();

    let def = json!({
        "StartAt": "Fetch",
        "States": {
            "Fetch": {
                "Type": "Task",
                "Resource": "arn:aws:states:::dynamodb:getItem",
                "Parameters": {
                    "TableName": table,
                    "Key": { "pk": { "S.$": "$.id" } }
                },
                "Next": "Branch"
            },
            "Branch": {
                "Type": "Choice",
                "Choices": [{ "Variable": "$.Item", "IsPresent": true, "Next": "Hit" }],
                "Default": "Miss"
            },
            "Hit": { "Type": "Pass", "Parameters": { "hit": true, "v.$": "$.Item.val.S" }, "End": true },
            "Miss": { "Type": "Pass", "Result": { "hit": false }, "End": true }
        }
    });
    let sfn = srv.sfn();
    let (s1, o1) = run_asl(&sfn, def.clone(), json!({"id": "hit"})).await;
    assert_eq!(s1, ExecutionStatus::Succeeded);
    assert_eq!(o1, json!({"hit": true, "v": "found-it"}));

    let (s2, o2) = run_asl(&sfn, def, json!({"id": "nope"})).await;
    assert_eq!(s2, ExecutionStatus::Succeeded);
    assert_eq!(o2, json!({"hit": false}));
}

#[tokio::test]
async fn e2e_339_sfn_12_step_chain_execution_history_integrity() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    let mut states = serde_json::Map::new();
    for i in 1..=12 {
        let state = if i < 12 {
            json!({ "Type": "Pass", "Next": format!("S{}", i + 1) })
        } else {
            json!({ "Type": "Pass", "Result": { "steps": 12 }, "End": true })
        };
        states.insert(format!("S{i}"), state);
    }
    let def = json!({ "StartAt": "S1", "States": states });
    let sm = sfn
        .create_state_machine()
        .name(uid("chain12"))
        .definition(def.to_string())
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();
    let exec = sfn
        .start_execution()
        .state_machine_arn(&sm)
        .input("{}")
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    loop {
        let d = sfn
            .describe_execution()
            .execution_arn(&exec)
            .send()
            .await
            .unwrap();
        if *d.status() == ExecutionStatus::Succeeded {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    let hist = sfn
        .get_execution_history()
        .execution_arn(&exec)
        .send()
        .await
        .unwrap();
    // 12 states * 2 events (Entered/Exited) + Started + Succeeded = 26
    assert!(hist.events().len() >= 26);
}

#[tokio::test]
async fn e2e_340_sfn_large_64kib_json_payload_roundtrip() {
    let srv = TestServer::spawn().await;
    let big_str = "A".repeat(60_000);
    let def = json!({
        "StartAt": "Echo",
        "States": { "Echo": { "Type": "Pass", "End": true } }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({"blob": big_str})).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["blob"].as_str().unwrap().len(), 60_000);
}

#[tokio::test]
async fn e2e_341_sfn_choice_no_match_without_default_fails_with_no_choice_matched() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Strict",
        "States": {
            "Strict": {
                "Type": "Choice",
                "Choices": [{ "Variable": "$.x", "NumericEquals": 1, "Next": "Ok" }]
            },
            "Ok": { "Type": "Succeed" }
        }
    });
    let (st, _) = run_asl(&srv.sfn(), def, json!({"x": 999})).await;
    assert_eq!(st, ExecutionStatus::Failed);
}

#[tokio::test]
async fn e2e_342_sfn_describe_nonexistent_execution_and_machine_errors() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    assert!(
        sfn.describe_state_machine()
            .state_machine_arn("arn:aws:states:us-east-1:000000000000:stateMachine:nope")
            .send()
            .await
            .is_err()
    );
    assert!(
        sfn.describe_execution()
            .execution_arn("arn:aws:states:us-east-1:000000000000:execution:nope:exec1")
            .send()
            .await
            .is_err()
    );
}
