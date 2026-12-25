//! Suite 10: Step Functions Intrinsics, Callbacks (Task Tokens), Retry/Catch,
//! Nested Sync Executions & Lifecycle APIs (21 tests: e2e_904..e2e_924).

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use aws_sdk_lambda::{
    primitives::Blob,
    types::{Environment, FunctionCode, Runtime},
};
use aws_sdk_sfn::types::{
    ExecutionStatus, Tag, ValidateStateMachineDefinitionResultCode,
    ValidateStateMachineDefinitionSeverity,
};
use http::StatusCode;
use serde_json::{Value, json};

use crate::harness::{TestServer, minimal_lambda_zip, spawn_mock_http_server, uid};

async fn run_asl(sfn: &aws_sdk_sfn::Client, def: Value, input: Value) -> (ExecutionStatus, Value) {
    let sm = sfn
        .create_state_machine()
        .name(uid("sfn10"))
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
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
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn create_dev_lambda(srv: &TestServer, name_prefix: &str, dev_url: &str) -> String {
    srv.lambda()
        .create_function()
        .function_name(uid(name_prefix))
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
                .variables("RUSTACK_DEV_ENDPOINT", dev_url)
                .build(),
        )
        .send()
        .await
        .unwrap()
        .function_arn()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn e2e_904_sfn_intrinsic_format_and_escaped_braces() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Fmt",
        "States": {
            "Fmt": {
                "Type": "Pass",
                "Parameters": {
                    "msg.$": concat!(
                        "States.Format('Hello {}, id={}, ok={}, \\{braces\\}', ",
                        "$.name, $.id, $.ok)"
                    ),
                    "nested.$": "States.Format('sum={}', States.MathAdd($.id, 5))"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(
        &srv.sfn(),
        def,
        json!({ "name": "Ada", "id": 10, "ok": true }),
    )
    .await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["msg"], "Hello Ada, id=10, ok=true, {braces}");
    assert_eq!(out["nested"], "sum=15");
}

#[tokio::test]
async fn e2e_905_sfn_intrinsic_string_to_json_and_json_to_string_roundtrip() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "S1",
        "States": {
            "S1": {
                "Type": "Pass",
                "Parameters": {
                    "parsed.$": "States.StringToJson($.raw)",
                    "serialized.$": "States.JsonToString($.obj)"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(
        &srv.sfn(),
        def,
        json!({ "raw": r#"{"a":[1,2],"b":true}"#, "obj": { "x": 42 } }),
    )
    .await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["parsed"], json!({ "a": [1, 2], "b": true }));
    let reparsed: Value = serde_json::from_str(out["serialized"].as_str().unwrap()).unwrap();
    assert_eq!(reparsed, json!({ "x": 42 }));
}

#[tokio::test]
async fn e2e_906_sfn_intrinsic_array_build_length_get_item_contains() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Arr",
        "States": {
            "Arr": {
                "Type": "Pass",
                "Parameters": {
                    "built.$": "States.Array($.a, 'mid', 99)",
                    "len.$": "States.ArrayLength($.list)",
                    "item.$": "States.ArrayGetItem($.list, 2)",
                    "hasYes.$": "States.ArrayContains($.list, 'beta')",
                    "hasNo.$": "States.ArrayContains($.list, 'omega')"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(
        &srv.sfn(),
        def,
        json!({ "a": "start", "list": ["alpha", "beta", "gamma"] }),
    )
    .await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["built"], json!(["start", "mid", 99]));
    assert_eq!(out["len"], 3);
    assert_eq!(out["item"], "gamma");
    assert_eq!(out["hasYes"], true);
    assert_eq!(out["hasNo"], false);
}

#[tokio::test]
async fn e2e_907_sfn_intrinsic_array_partition_range_and_unique() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Arr2",
        "States": {
            "Arr2": {
                "Type": "Pass",
                "Parameters": {
                    "chunks.$": "States.ArrayPartition($.nums, 2)",
                    "up.$": "States.ArrayRange(1, 7, 2)",
                    "down.$": "States.ArrayRange(6, 2, -2)",
                    "uniq.$": "States.ArrayUnique($.dups)"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(
        &srv.sfn(),
        def,
        json!({ "nums": [1, 2, 3, 4, 5], "dups": ["a", "b", "a", "c", "b"] }),
    )
    .await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["chunks"], json!([[1, 2], [3, 4], [5]]));
    assert_eq!(out["up"], json!([1, 3, 5, 7]));
    assert_eq!(out["down"], json!([6, 4, 2]));
    assert_eq!(out["uniq"], json!(["a", "b", "c"]));
}

#[tokio::test]
async fn e2e_908_sfn_intrinsic_base64_encode_and_decode_roundtrip() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "B64",
        "States": {
            "B64": {
                "Type": "Pass",
                "Parameters": {
                    "enc.$": "States.Base64Encode($.txt)",
                    "dec.$": "States.Base64Decode(States.Base64Encode($.txt))"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({ "txt": "Rustack ASL!" })).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["enc"], "UnVzdGFjayBBU0wh");
    assert_eq!(out["dec"], "Rustack ASL!");
}

#[tokio::test]
async fn e2e_909_sfn_intrinsic_hash_all_five_algorithms() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "H",
        "States": {
            "H": {
                "Type": "Pass",
                "Parameters": {
                    "md5.$": "States.Hash($.s, 'MD5')",
                    "sha1.$": "States.Hash($.s, 'SHA-1')",
                    "sha256.$": "States.Hash($.s, 'SHA-256')",
                    "sha384.$": "States.Hash($.s, 'SHA-384')",
                    "sha512.$": "States.Hash($.s, 'SHA-512')"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({ "s": "hello" })).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["md5"], "5d41402abc4b2a76b9719d911017c592");
    assert_eq!(out["sha1"], "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d");
    assert_eq!(
        out["sha256"],
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    assert_eq!(out["sha384"].as_str().unwrap().len(), 96);
    assert_eq!(out["sha512"].as_str().unwrap().len(), 128);
}

#[tokio::test]
async fn e2e_910_sfn_intrinsic_json_merge_shallow_override() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Merge",
        "States": {
            "Merge": {
                "Type": "Pass",
                "Parameters": {
                    "merged.$": "States.JsonMerge($.base, $.patch, false)"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(
        &srv.sfn(),
        def,
        json!({
            "base": { "a": 1, "b": 2, "nested": { "k1": true } },
            "patch": { "b": 20, "c": 30, "nested": { "k2": false } }
        }),
    )
    .await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(
        out["merged"],
        json!({ "a": 1, "b": 20, "c": 30, "nested": { "k2": false } })
    );
}

#[tokio::test]
async fn e2e_911_sfn_intrinsic_math_add_random_seeded_and_string_split() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "M",
        "States": {
            "M": {
                "Type": "Pass",
                "Parameters": {
                    "sum.$": "States.MathAdd($.x, -7)",
                    "r1.$": "States.MathRandom(1, 100, 42)",
                    "r2.$": "States.MathRandom(1, 100, 42)",
                    "rAny.$": "States.MathRandom(10, 20)",
                    "parts.$": "States.StringSplit('a,b;c,d', ',;')"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({ "x": 20 })).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["sum"], 13);
    assert_eq!(
        out["r1"], out["r2"],
        "same seed must produce identical random"
    );
    let r_any = out["rAny"].as_i64().unwrap();
    assert!((10..20).contains(&r_any));
    assert_eq!(out["parts"], json!(["a", "b", "c", "d"]));
}

#[tokio::test]
async fn e2e_912_sfn_intrinsic_uuid_v4_format_and_uniqueness() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "U",
        "States": {
            "U": {
                "Type": "Pass",
                "Parameters": {
                    "u1.$": "States.UUID()",
                    "u2.$": "States.UUID()"
                },
                "End": true
            }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({})).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    let u1 = uuid::Uuid::parse_str(out["u1"].as_str().unwrap()).unwrap();
    let u2 = uuid::Uuid::parse_str(out["u2"].as_str().unwrap()).unwrap();
    assert_eq!(u1.get_version_num(), 4);
    assert_eq!(u2.get_version_num(), 4);
    assert_ne!(u1, u2);
}

#[tokio::test]
async fn e2e_913_sfn_callback_wait_for_task_token_send_task_success() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let (dev_url, captured, _task) =
        spawn_mock_http_server(|_req| (200, vec![], json!({ "queued": true }).to_string())).await;
    let fn_arn = create_dev_lambda(&srv, "cb-ok", &dev_url).await;

    let def = json!({
        "StartAt": "WaitCallback",
        "States": {
            "WaitCallback": {
                "Type": "Task",
                "Resource": "arn:aws:states:::lambda:invoke.waitForTaskToken",
                "TimeoutSeconds": 30,
                "Parameters": {
                    "FunctionName": fn_arn,
                    "Payload": {
                        "job.$": "$.job",
                        "token.$": "$$.Task.Token"
                    }
                },
                "End": true
            }
        }
    });
    let sm = sfn
        .create_state_machine()
        .name(uid("cb-sm"))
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
        .input(r#"{"job":"render"}"#)
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();

    // Wait for Lambda dev server to capture the callback task token
    let token = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let guard = captured.lock().await;
            if let Some(req) = guard.first() {
                let body: Value = serde_json::from_str(&req.body).unwrap();
                break body["token"].as_str().unwrap().to_owned();
            }
            drop(guard);
            assert!(
                tokio::time::Instant::now() < deadline,
                "callback token never arrived"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };

    sfn.send_task_success()
        .task_token(&token)
        .output(r#"{"status":"approved","reviewer":"bob"}"#)
        .send()
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let d = sfn
            .describe_execution()
            .execution_arn(&exec)
            .send()
            .await
            .unwrap();
        if *d.status() != ExecutionStatus::Running {
            assert_eq!(*d.status(), ExecutionStatus::Succeeded);
            let out: Value = serde_json::from_str(d.output().unwrap()).unwrap();
            assert_eq!(out, json!({ "status": "approved", "reviewer": "bob" }));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn e2e_914_sfn_callback_wait_for_task_token_heartbeat_and_send_task_failure_catch() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let (dev_url, captured, _task) =
        spawn_mock_http_server(|_req| (200, vec![], json!({}).to_string())).await;
    let fn_arn = create_dev_lambda(&srv, "cb-fail", &dev_url).await;

    let def = json!({
        "StartAt": "WaitApproval",
        "States": {
            "WaitApproval": {
                "Type": "Task",
                "Resource": "arn:aws:states:::lambda:invoke.waitForTaskToken",
                "TimeoutSeconds": 30,
                "HeartbeatSeconds": 15,
                "Parameters": {
                    "FunctionName": fn_arn,
                    "Payload": { "token.$": "$$.Task.Token" }
                },
                "Catch": [{
                    "ErrorEquals": ["ManualReject"],
                    "ResultPath": "$.rejection",
                    "Next": "Compensate"
                }],
                "End": true
            },
            "Compensate": { "Type": "Pass", "End": true }
        }
    });
    let sm = sfn
        .create_state_machine()
        .name(uid("cb-hb"))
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
        .input(r#"{"order":"o-9"}"#)
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();

    let token = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let guard = captured.lock().await;
            if let Some(req) = guard.first() {
                let body: Value = serde_json::from_str(&req.body).unwrap();
                break body["token"].as_str().unwrap().to_owned();
            }
            drop(guard);
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };

    // Send heartbeat first, then fail task
    sfn.send_task_heartbeat()
        .task_token(&token)
        .send()
        .await
        .unwrap();
    sfn.send_task_failure()
        .task_token(&token)
        .error("ManualReject")
        .cause("declined by ops")
        .send()
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let d = sfn
            .describe_execution()
            .execution_arn(&exec)
            .send()
            .await
            .unwrap();
        if *d.status() != ExecutionStatus::Running {
            assert_eq!(*d.status(), ExecutionStatus::Succeeded);
            let out: Value = serde_json::from_str(d.output().unwrap()).unwrap();
            assert_eq!(out["order"], "o-9");
            assert_eq!(out["rejection"]["Error"], "ManualReject");
            assert_eq!(out["rejection"]["Cause"], "declined by ops");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn e2e_915_sfn_callback_invalid_token_rejected() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    assert!(
        sfn.send_task_success()
            .task_token("invalid-token-xyz")
            .output("{}")
            .send()
            .await
            .is_err()
    );
    assert!(
        sfn.send_task_failure()
            .task_token("invalid-token-xyz")
            .error("Err")
            .send()
            .await
            .is_err()
    );
    assert!(
        sfn.send_task_heartbeat()
            .task_token("invalid-token-xyz")
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn e2e_916_sfn_retry_specific_error_vs_states_all_and_backoff() {
    let srv = TestServer::spawn().await;
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_bg = Arc::clone(&attempts);

    let (dev_url, _cap, _task) = spawn_mock_http_server(move |req| {
        let n = attempts_bg.fetch_add(1, Ordering::SeqCst);
        let ev: Value = serde_json::from_str(&req.body).unwrap_or_default();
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
                json!({ "retrySeen": ev["retryCount"], "attempt": n + 1 }).to_string(),
            )
        }
    })
    .await;
    let fn_arn = create_dev_lambda(&srv, "retry-fn", &dev_url).await;

    let def = json!({
        "StartAt": "Flaky",
        "States": {
            "Flaky": {
                "Type": "Task",
                "Resource": "arn:aws:states:::lambda:invoke",
                "Parameters": {
                    "FunctionName": fn_arn,
                    "Payload": { "retryCount.$": "$$.State.RetryCount" }
                },
                "Retry": [{
                    "ErrorEquals": ["States.TaskFailed"],
                    "IntervalSeconds": 1,
                    "MaxAttempts": 3,
                    "BackoffRate": 1.0
                }],
                "OutputPath": "$.Payload",
                "End": true
            }
        }
    });
    let (st, out) = run_asl(&srv.sfn(), def, json!({})).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["attempt"], 3);
    assert_eq!(out["retrySeen"], 2);
}

#[tokio::test]
async fn e2e_917_sfn_nested_child_execution_sync2_returns_parsed_output() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let child_arn = sfn
        .create_state_machine()
        .name(uid("child-sm"))
        .definition(
            json!({
                "StartAt": "Double",
                "States": {
                    "Double": {
                        "Type": "Pass",
                        "Parameters": { "doubled.$": "States.MathAdd($.x, $.x)" },
                        "End": true
                    }
                }
            })
            .to_string(),
        )
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let parent_def = json!({
        "StartAt": "CallChild",
        "States": {
            "CallChild": {
                "Type": "Task",
                "Resource": "arn:aws:states:::states:startExecution.sync:2",
                "Parameters": {
                    "StateMachineArn": child_arn,
                    "Input": { "x.$": "$.n" }
                },
                "OutputPath": "$.Output",
                "End": true
            }
        }
    });

    let (st, out) = run_asl(&sfn, parent_def, json!({ "n": 21 })).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out, json!({ "doubled": 42 }));
}

#[tokio::test]
async fn e2e_918_sfn_state_machine_crud_update_and_describe_for_execution() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def1 = json!({
        "StartAt": "P",
        "States": { "P": { "Type": "Pass", "Result": "v1", "End": true } }
    })
    .to_string();
    let def2 = json!({
        "StartAt": "P",
        "States": { "P": { "Type": "Pass", "Result": "v2", "End": true } }
    })
    .to_string();

    let sm1 = sfn
        .create_state_machine()
        .name(uid("crud-1"))
        .definition(&def1)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();
    let _sm2 = sfn
        .create_state_machine()
        .name(uid("crud-2"))
        .definition(&def1)
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap();

    let ex1 = sfn
        .start_execution()
        .state_machine_arn(&sm1)
        .input("{}")
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();

    // Update definition
    sfn.update_state_machine()
        .state_machine_arn(&sm1)
        .definition(&def2)
        .send()
        .await
        .unwrap();

    let desc = sfn
        .describe_state_machine()
        .state_machine_arn(&sm1)
        .send()
        .await
        .unwrap();
    assert!(desc.definition().contains("v2"));

    let desc_for_ex = sfn
        .describe_state_machine_for_execution()
        .execution_arn(&ex1)
        .send()
        .await
        .unwrap();
    assert_eq!(desc_for_ex.state_machine_arn(), sm1);

    // ListStateMachines pagination (max_results=1)
    let p1 = sfn
        .list_state_machines()
        .max_results(1)
        .send()
        .await
        .unwrap();
    assert_eq!(p1.state_machines().len(), 1);
    assert!(p1.next_token().is_some());
    let p2 = sfn
        .list_state_machines()
        .max_results(1)
        .next_token(p1.next_token().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(p2.state_machines().len(), 1);
}

#[tokio::test]
async fn e2e_919_sfn_list_executions_status_filter_and_pagination() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "C",
        "States": {
            "C": {
                "Type": "Choice",
                "Choices": [{ "Variable": "$.fail", "BooleanEquals": true, "Next": "F" }],
                "Default": "S"
            },
            "S": { "Type": "Succeed" },
            "F": { "Type": "Fail", "Error": "Boom" }
        }
    });
    let sm = sfn
        .create_state_machine()
        .name(uid("list-ex"))
        .definition(def.to_string())
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    let mut arns = Vec::new();
    for inp in [r#"{"fail":false}"#, r#"{"fail":false}"#, r#"{"fail":true}"#] {
        let ex = sfn
            .start_execution()
            .state_machine_arn(&sm)
            .input(inp)
            .send()
            .await
            .unwrap()
            .execution_arn()
            .to_owned();
        arns.push(ex);
    }

    // Wait for all 3 to complete
    for ex in &arns {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let d = sfn
                .describe_execution()
                .execution_arn(ex)
                .send()
                .await
                .unwrap();
            if *d.status() != ExecutionStatus::Running {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    let ok_list = sfn
        .list_executions()
        .state_machine_arn(&sm)
        .status_filter(ExecutionStatus::Succeeded)
        .send()
        .await
        .unwrap();
    assert_eq!(ok_list.executions().len(), 2);

    let fail_list = sfn
        .list_executions()
        .state_machine_arn(&sm)
        .status_filter(ExecutionStatus::Failed)
        .send()
        .await
        .unwrap();
    assert_eq!(fail_list.executions().len(), 1);

    // Paginate all 3 with max_results=2
    let p1 = sfn
        .list_executions()
        .state_machine_arn(&sm)
        .max_results(2)
        .send()
        .await
        .unwrap();
    assert_eq!(p1.executions().len(), 2);
    let p2 = sfn
        .list_executions()
        .state_machine_arn(&sm)
        .max_results(2)
        .next_token(p1.next_token().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(p2.executions().len(), 1);
    assert!(p2.next_token().is_none());
}

#[tokio::test]
async fn e2e_920_sfn_get_execution_history_reverse_order_and_exclude_data() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "Step1",
        "States": {
            "Step1": { "Type": "Pass", "Result": { "a": 1 }, "Next": "Step2" },
            "Step2": { "Type": "Pass", "Result": { "b": 2 }, "End": true }
        }
    });
    let sm = sfn
        .create_state_machine()
        .name(uid("hist-sm"))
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
        .input(r#"{"secret":"abc"}"#)
        .send()
        .await
        .unwrap()
        .execution_arn()
        .to_owned();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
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
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let fwd = sfn
        .get_execution_history()
        .execution_arn(&exec)
        .send()
        .await
        .unwrap();
    let rev = sfn
        .get_execution_history()
        .execution_arn(&exec)
        .reverse_order(true)
        .send()
        .await
        .unwrap();

    let fwd_ids: Vec<i64> = fwd
        .events()
        .iter()
        .map(aws_sdk_sfn::types::HistoryEvent::id)
        .collect();
    let mut rev_ids: Vec<i64> = rev
        .events()
        .iter()
        .map(aws_sdk_sfn::types::HistoryEvent::id)
        .collect();
    assert!(fwd_ids.len() >= 6);
    rev_ids.reverse();
    assert_eq!(fwd_ids, rev_ids);

    // include_execution_data=false omits execution input/output details
    let redacted = sfn
        .get_execution_history()
        .execution_arn(&exec)
        .include_execution_data(false)
        .send()
        .await
        .unwrap();
    let started = redacted
        .events()
        .first()
        .unwrap()
        .execution_started_event_details()
        .unwrap();
    assert!(started.input().is_none());
}

#[tokio::test]
async fn e2e_921_sfn_stop_execution_with_error_and_cause_aborts_wait() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def = json!({
        "StartAt": "LongWait",
        "States": {
            "LongWait": { "Type": "Wait", "Seconds": 120, "End": true }
        }
    });
    let sm = sfn
        .create_state_machine()
        .name(uid("stop-sm"))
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

    sfn.stop_execution()
        .execution_arn(&exec)
        .error("UserCancelled")
        .cause("aborted in test")
        .send()
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let d = sfn
            .describe_execution()
            .execution_arn(&exec)
            .send()
            .await
            .unwrap();
        if *d.status() != ExecutionStatus::Running {
            assert_eq!(*d.status(), ExecutionStatus::Aborted);
            assert_eq!(d.error(), Some("UserCancelled"));
            assert_eq!(d.cause(), Some("aborted in test"));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn e2e_922_sfn_validate_state_machine_definition_ok_fail_and_warnings() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let valid = json!({
        "StartAt": "Done",
        "States": { "Done": { "Type": "Succeed" } }
    })
    .to_string();
    let ok_res = sfn
        .validate_state_machine_definition()
        .definition(valid)
        .severity(ValidateStateMachineDefinitionSeverity::Warning)
        .send()
        .await
        .unwrap();
    assert_eq!(
        ok_res.result(),
        &ValidateStateMachineDefinitionResultCode::Ok
    );

    let broken = json!({
        "StartAt": "Ghost",
        "States": { "Done": { "Type": "Succeed" } }
    })
    .to_string();
    let fail_res = sfn
        .validate_state_machine_definition()
        .definition(broken)
        .max_results(5)
        .send()
        .await
        .unwrap();
    assert_eq!(
        fail_res.result(),
        &ValidateStateMachineDefinitionResultCode::Fail
    );
    assert!(!fail_res.diagnostics().is_empty());
}

#[tokio::test]
async fn e2e_923_sfn_tags_crud_overwrite_and_untag_on_state_machine() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let sm = sfn
        .create_state_machine()
        .name(uid("tag-sm"))
        .definition(json!({"StartAt":"S","States":{"S":{"Type":"Succeed"}}}).to_string())
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .tags(Tag::builder().key("env").value("dev").build())
        .tags(Tag::builder().key("drop").value("yes").build())
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();

    sfn.tag_resource()
        .resource_arn(&sm)
        .tags(Tag::builder().key("env").value("prod").build())
        .tags(Tag::builder().key("team").value("workflows").build())
        .send()
        .await
        .unwrap();

    sfn.untag_resource()
        .resource_arn(&sm)
        .tag_keys("drop")
        .send()
        .await
        .unwrap();

    let list = sfn
        .list_tags_for_resource()
        .resource_arn(&sm)
        .send()
        .await
        .unwrap();
    let mut pairs: Vec<(&str, &str)> = list
        .tags()
        .iter()
        .map(|t| (t.key().unwrap(), t.value().unwrap()))
        .collect();
    pairs.sort_unstable();
    assert_eq!(pairs, vec![("env", "prod"), ("team", "workflows")]);
}

#[tokio::test]
async fn e2e_924_sfn_unsupported_activities_aliases_and_publish_rejected_cleanly() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    // Activities return structured UnsupportedOperation (not 500)
    let (st_act, body_act) = srv
        .json_rpc_with_headers(
            "AWSStepFunctions.CreateActivity",
            &json!({ "name": uid("act") }),
            &[("content-type", "application/x-amz-json-1.0")],
        )
        .await;
    assert_eq!(st_act, StatusCode::BAD_REQUEST, "{body_act}");

    // PublishStateMachineVersion returns structured 400
    let sm = sfn
        .create_state_machine()
        .name(uid("ver-sm"))
        .definition(json!({"StartAt":"S","States":{"S":{"Type":"Succeed"}}}).to_string())
        .role_arn("arn:aws:iam::000000000000:role/sfn")
        .send()
        .await
        .unwrap()
        .state_machine_arn()
        .to_owned();
    let (st_ver, body_ver) = srv
        .json_rpc_with_headers(
            "AWSStepFunctions.PublishStateMachineVersion",
            &json!({ "stateMachineArn": sm }),
            &[("content-type", "application/x-amz-json-1.0")],
        )
        .await;
    assert_eq!(st_ver, StatusCode::BAD_REQUEST, "{body_ver}");

    // CreateStateMachine with publish=true returns structured ValidationException
    assert!(
        sfn.create_state_machine()
            .name(uid("pub-sm"))
            .definition(json!({"StartAt":"S","States":{"S":{"Type":"Succeed"}}}).to_string())
            .role_arn("arn:aws:iam::000000000000:role/sfn")
            .publish(true)
            .send()
            .await
            .is_err()
    );
}
