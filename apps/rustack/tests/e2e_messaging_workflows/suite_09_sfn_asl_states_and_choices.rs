//! Suite 09: Step Functions ASL States, Dataflow, Full Choice Matrix, Parallel & Map
//! (21 tests: e2e_883..e2e_903).

use std::time::Duration;

use aws_sdk_sfn::types::ExecutionStatus;
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

async fn run_asl(
    sfn: &aws_sdk_sfn::Client,
    def: Value,
    input: Value,
) -> (ExecutionStatus, Value, Option<String>, Option<String>) {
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
            return (
                d.status().clone(),
                out,
                d.error().map(str::to_owned),
                d.cause().map(str::to_owned),
            );
        }
        assert!(tokio::time::Instant::now() < deadline, "ASL timed out");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn e2e_883_sfn_pass_input_path_parameters_result_path_output_path() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Shape",
        "States": {
            "Shape": {
                "Type": "Pass",
                "InputPath": "$.req",
                "Parameters": {
                    "user.$": "$.name",
                    "tag": "v1"
                },
                "ResultPath": "$.shaped",
                "OutputPath": "$.shaped",
                "End": true
            }
        }
    });
    let (st, out, _, _) = run_asl(
        &srv.sfn(),
        def,
        json!({ "req": { "name": "ada" }, "extra": 99 }),
    )
    .await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out, json!({ "user": "ada", "tag": "v1" }));
}

#[tokio::test]
async fn e2e_884_sfn_pass_null_input_path_and_null_output_path() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let def_null_in = json!({
        "StartAt": "P",
        "States": {
            "P": { "Type": "Pass", "InputPath": null, "End": true }
        }
    });
    let (s1, o1, _, _) = run_asl(&sfn, def_null_in, json!({ "a": 1 })).await;
    assert_eq!((s1, o1), (ExecutionStatus::Succeeded, json!({})));

    let def_null_out = json!({
        "StartAt": "P",
        "States": {
            "P": { "Type": "Pass", "Result": { "k": "v" }, "OutputPath": null, "End": true }
        }
    });
    let (s2, o2, _, _) = run_asl(&sfn, def_null_out, json!({ "a": 1 })).await;
    assert_eq!((s2, o2), (ExecutionStatus::Succeeded, json!({})));
}

#[tokio::test]
async fn e2e_885_sfn_succeed_with_input_and_output_path_filtering() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Done",
        "States": {
            "Done": {
                "Type": "Succeed",
                "InputPath": "$.outer",
                "OutputPath": "$.inner"
            }
        }
    });
    let (st, out, _, _) = run_asl(
        &srv.sfn(),
        def,
        json!({ "outer": { "inner": { "ok": 42 }, "drop": true } }),
    )
    .await;
    assert_eq!((st, out), (ExecutionStatus::Succeeded, json!({ "ok": 42 })));
}

#[tokio::test]
async fn e2e_886_sfn_fail_static_error_and_cause() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Boom",
        "States": {
            "Boom": {
                "Type": "Fail",
                "Error": "InvalidOrder",
                "Cause": "Order total must be positive"
            }
        }
    });
    let (st, _, err, cause) = run_asl(&srv.sfn(), def, json!({})).await;
    assert_eq!(st, ExecutionStatus::Failed);
    assert_eq!(err.as_deref(), Some("InvalidOrder"));
    assert_eq!(cause.as_deref(), Some("Order total must be positive"));
}

#[tokio::test]
async fn e2e_887_sfn_fail_dynamic_error_path_and_cause_path_with_intrinsic() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "DynFail",
        "States": {
            "DynFail": {
                "Type": "Fail",
                "ErrorPath": "$.errCode",
                "CausePath": "States.Format('failed id={}', $.id)"
            }
        }
    });
    let (st, _, err, cause) =
        run_asl(&srv.sfn(), def, json!({ "errCode": "QuotaHit", "id": 77 })).await;
    assert_eq!(st, ExecutionStatus::Failed);
    assert_eq!(err.as_deref(), Some("QuotaHit"));
    assert_eq!(cause.as_deref(), Some("failed id=77"));
}

#[tokio::test]
async fn e2e_888_sfn_wait_seconds_and_timestamp_past_completes() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "W1",
        "States": {
            "W1": { "Type": "Wait", "Seconds": 0, "Next": "W2" },
            "W2": { "Type": "Wait", "Timestamp": "2020-01-01T00:00:00Z", "Next": "W3" },
            "W3": { "Type": "Wait", "TimestampPath": "$.ts", "Next": "Done" },
            "Done": { "Type": "Pass", "Result": "waited", "End": true }
        }
    });
    let (st, out, _, _) = run_asl(&srv.sfn(), def, json!({ "ts": "2021-06-01T12:00:00Z" })).await;
    assert_eq!((st, out), (ExecutionStatus::Succeeded, json!("waited")));
}

#[tokio::test]
async fn e2e_889_sfn_choice_string_all_five_ordering_comparators() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    let def = json!({
        "StartAt": "C",
        "States": {
            "C": {
                "Type": "Choice",
                "Choices": [
                    { "Variable": "$.s", "StringEquals": "mid", "Next": "Eq" },
                    { "Variable": "$.s", "StringLessThan": "b", "Next": "Lt" },
                    { "Variable": "$.s", "StringLessThanEquals": "d", "Next": "Le" },
                    { "Variable": "$.s", "StringGreaterThan": "x", "Next": "Gt" },
                    { "Variable": "$.s", "StringGreaterThanEquals": "t", "Next": "Ge" }
                ],
                "Default": "Def"
            },
            "Eq": { "Type": "Pass", "Result": "eq", "End": true },
            "Lt": { "Type": "Pass", "Result": "lt", "End": true },
            "Le": { "Type": "Pass", "Result": "le", "End": true },
            "Gt": { "Type": "Pass", "Result": "gt", "End": true },
            "Ge": { "Type": "Pass", "Result": "ge", "End": true },
            "Def": { "Type": "Pass", "Result": "def", "End": true }
        }
    });
    for (input, exp) in [
        ("mid", "eq"),
        ("apple", "lt"),
        ("d", "le"),
        ("zebra", "gt"),
        ("t", "ge"),
        ("hello", "def"),
    ] {
        let (st, out, _, _) = run_asl(&sfn, def.clone(), json!({ "s": input })).await;
        assert_eq!((st, out), (ExecutionStatus::Succeeded, json!(exp)));
    }
}

#[tokio::test]
async fn e2e_890_sfn_choice_string_matches_glob_and_escaped_asterisk() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    let def = json!({
        "StartAt": "M",
        "States": {
            "M": {
                "Type": "Choice",
                "Choices": [
                    { "Variable": "$.s", "StringMatches": "literal\\*star", "Next": "Lit" },
                    { "Variable": "$.s", "StringMatches": "log-*.2026-*.gz", "Next": "Glob" }
                ],
                "Default": "No"
            },
            "Lit": { "Type": "Pass", "Result": "lit", "End": true },
            "Glob": { "Type": "Pass", "Result": "glob", "End": true },
            "No": { "Type": "Pass", "Result": "no", "End": true }
        }
    });
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({ "s": "literal*star" }))
            .await
            .1,
        "lit"
    );
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({ "s": "literalXstar" }))
            .await
            .1,
        "no"
    );
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({ "s": "log-api.2026-12.gz" }))
            .await
            .1,
        "glob"
    );
    assert_eq!(
        run_asl(&sfn, def, json!({ "s": "log-api.2026-12.txt" }))
            .await
            .1,
        "no"
    );
}

#[tokio::test]
async fn e2e_891_sfn_choice_numeric_all_five_ordering_comparators() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    let def = json!({
        "StartAt": "N",
        "States": {
            "N": {
                "Type": "Choice",
                "Choices": [
                    { "Variable": "$.n", "NumericEquals": 0, "Next": "Zero" },
                    { "Variable": "$.n", "NumericLessThan": -10, "Next": "Lt" },
                    { "Variable": "$.n", "NumericLessThanEquals": -5, "Next": "Le" },
                    { "Variable": "$.n", "NumericGreaterThan": 100.5, "Next": "Gt" },
                    { "Variable": "$.n", "NumericGreaterThanEquals": 50, "Next": "Ge" }
                ],
                "Default": "Mid"
            },
            "Zero": { "Type": "Pass", "Result": "zero", "End": true },
            "Lt": { "Type": "Pass", "Result": "lt", "End": true },
            "Le": { "Type": "Pass", "Result": "le", "End": true },
            "Gt": { "Type": "Pass", "Result": "gt", "End": true },
            "Ge": { "Type": "Pass", "Result": "ge", "End": true },
            "Mid": { "Type": "Pass", "Result": "mid", "End": true }
        }
    });
    for (n, exp) in [
        (json!(0), "zero"),
        (json!(-10.1), "lt"),
        (json!(-5), "le"),
        (json!(101), "gt"),
        (json!(50), "ge"),
        (json!(12.5), "mid"),
    ] {
        assert_eq!(run_asl(&sfn, def.clone(), json!({ "n": n })).await.1, exp);
    }
}

#[tokio::test]
async fn e2e_892_sfn_choice_boolean_equals_true_false_and_non_bool() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    let def = json!({
        "StartAt": "B",
        "States": {
            "B": {
                "Type": "Choice",
                "Choices": [
                    { "Variable": "$.b", "BooleanEquals": true, "Next": "T" },
                    { "Variable": "$.b", "BooleanEquals": false, "Next": "F" }
                ],
                "Default": "Other"
            },
            "T": { "Type": "Pass", "Result": "t", "End": true },
            "F": { "Type": "Pass", "Result": "f", "End": true },
            "Other": { "Type": "Pass", "Result": "other", "End": true }
        }
    });
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({ "b": true })).await.1,
        "t"
    );
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({ "b": false })).await.1,
        "f"
    );
    // No string coercion
    assert_eq!(run_asl(&sfn, def, json!({ "b": "true" })).await.1, "other");
}

#[tokio::test]
async fn e2e_893_sfn_choice_timestamp_all_five_comparators_and_subseconds() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    let def = json!({
        "StartAt": "T",
        "States": {
            "T": {
                "Type": "Choice",
                "Choices": [
                    { "Variable": "$.ts", "TimestampEquals": "2026-06-01T10:00:00Z", "Next": "Eq" },
                    {
                        "Variable": "$.ts",
                        "TimestampLessThan": "2026-06-01T09:00:00Z",
                        "Next": "Lt"
                    },
                    {
                        "Variable": "$.ts",
                        "TimestampLessThanEquals": "2026-06-01T09:30:00Z",
                        "Next": "Le"
                    },
                    {
                        "Variable": "$.ts",
                        "TimestampGreaterThan": "2026-06-01T12:00:00.5Z",
                        "Next": "Gt"
                    },
                    {
                        "Variable": "$.ts",
                        "TimestampGreaterThanEquals": "2026-06-01T11:00:00Z",
                        "Next": "Ge"
                    }
                ],
                "Default": "Def"
            },
            "Eq": { "Type": "Pass", "Result": "eq", "End": true },
            "Lt": { "Type": "Pass", "Result": "lt", "End": true },
            "Le": { "Type": "Pass", "Result": "le", "End": true },
            "Gt": { "Type": "Pass", "Result": "gt", "End": true },
            "Ge": { "Type": "Pass", "Result": "ge", "End": true },
            "Def": { "Type": "Pass", "Result": "def", "End": true }
        }
    });
    // +02:00 offset equals 10:00:00Z
    assert_eq!(
        run_asl(
            &sfn,
            def.clone(),
            json!({ "ts": "2026-06-01T12:00:00+02:00" })
        )
        .await
        .1,
        "eq"
    );
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({ "ts": "2026-06-01T08:59:59Z" }))
            .await
            .1,
        "lt"
    );
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({ "ts": "2026-06-01T09:30:00Z" }))
            .await
            .1,
        "le"
    );
    assert_eq!(
        run_asl(
            &sfn,
            def.clone(),
            json!({ "ts": "2026-06-01T12:00:00.75Z" })
        )
        .await
        .1,
        "gt"
    );
    assert_eq!(
        run_asl(&sfn, def, json!({ "ts": "2026-06-01T11:00:00Z" }))
            .await
            .1,
        "ge"
    );
}

#[tokio::test]
async fn e2e_894_sfn_choice_is_present_and_is_timestamp_predicates() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    let def = json!({
        "StartAt": "Check",
        "States": {
            "Check": {
                "Type": "Choice",
                "Choices": [
                    { "Variable": "$.when", "IsPresent": false, "Next": "Missing" },
                    { "Variable": "$.when", "IsTimestamp": true, "Next": "ValidTs" }
                ],
                "Default": "NotTs"
            },
            "Missing": { "Type": "Pass", "Result": "missing", "End": true },
            "ValidTs": { "Type": "Pass", "Result": "ts", "End": true },
            "NotTs": { "Type": "Pass", "Result": "not_ts", "End": true }
        }
    });
    assert_eq!(run_asl(&sfn, def.clone(), json!({})).await.1, "missing");
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({ "when": "2026-01-02T03:04:05Z" }))
            .await
            .1,
        "ts"
    );
    assert_eq!(
        run_asl(&sfn, def.clone(), json!({ "when": "not-a-timestamp" }))
            .await
            .1,
        "not_ts"
    );
    assert_eq!(
        run_asl(&sfn, def, json!({ "when": null })).await.1,
        "not_ts"
    );
}

#[tokio::test]
async fn e2e_895_sfn_choice_string_and_numeric_path_comparators() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    let def = json!({
        "StartAt": "Cmp",
        "States": {
            "Cmp": {
                "Type": "Choice",
                "Choices": [
                    {
                        "And": [
                            { "Variable": "$.n", "NumericGreaterThanEqualsPath": "$.lo" },
                            { "Variable": "$.n", "NumericLessThanEqualsPath": "$.hi" },
                            { "Variable": "$.s", "StringLessThanPath": "$.smax" }
                        ],
                        "Next": "InRange"
                    },
                    { "Variable": "$.n", "NumericEqualsPath": "$.special", "Next": "Spec" }
                ],
                "Default": "Out"
            },
            "InRange": { "Type": "Pass", "Result": "in", "End": true },
            "Spec": { "Type": "Pass", "Result": "spec", "End": true },
            "Out": { "Type": "Pass", "Result": "out", "End": true }
        }
    });
    assert_eq!(
        run_asl(
            &sfn,
            def.clone(),
            json!({ "n": 10, "lo": 10, "hi": 20, "s": "a", "smax": "z", "special": 99 })
        )
        .await
        .1,
        "in"
    );
    assert_eq!(
        run_asl(
            &sfn,
            def.clone(),
            json!({ "n": 99, "lo": 10, "hi": 20, "s": "a", "smax": "z", "special": 99 })
        )
        .await
        .1,
        "spec"
    );
    assert_eq!(
        run_asl(
            &sfn,
            def,
            json!({ "n": 15, "lo": 10, "hi": 20, "s": "z", "smax": "a", "special": 99 })
        )
        .await
        .1,
        "out"
    );
}

#[tokio::test]
async fn e2e_896_sfn_choice_boolean_and_timestamp_path_comparators() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    let def = json!({
        "StartAt": "Cmp",
        "States": {
            "Cmp": {
                "Type": "Choice",
                "Choices": [
                    {
                        "And": [
                            { "Variable": "$.flag", "BooleanEqualsPath": "$.want" },
                            { "Variable": "$.t", "TimestampGreaterThanPath": "$.start" },
                            { "Variable": "$.t", "TimestampLessThanPath": "$.end" }
                        ],
                        "Next": "Match"
                    },
                    { "Variable": "$.t", "TimestampEqualsPath": "$.start", "Next": "Boundary" }
                ],
                "Default": "Miss"
            },
            "Match": { "Type": "Pass", "Result": "match", "End": true },
            "Boundary": { "Type": "Pass", "Result": "boundary", "End": true },
            "Miss": { "Type": "Pass", "Result": "miss", "End": true }
        }
    });
    assert_eq!(
        run_asl(
            &sfn,
            def.clone(),
            json!({
                "flag": true,
                "want": true,
                "t": "2026-05-02T00:00:00Z",
                "start": "2026-05-01T00:00:00Z",
                "end": "2026-05-03T00:00:00Z"
            })
        )
        .await
        .1,
        "match"
    );
    assert_eq!(
        run_asl(
            &sfn,
            def,
            json!({
                "flag": false,
                "want": true,
                "t": "2026-05-01T00:00:00Z",
                "start": "2026-05-01T00:00:00Z",
                "end": "2026-05-03T00:00:00Z"
            })
        )
        .await
        .1,
        "boundary"
    );
}

#[tokio::test]
async fn e2e_897_sfn_choice_nested_and_or_not_boolean_algebra() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();
    let def = json!({
        "StartAt": "Eval",
        "States": {
            "Eval": {
                "Type": "Choice",
                "Choices": [
                    {
                        "And": [
                            { "Variable": "$.role", "IsPresent": true },
                            {
                                "Or": [
                                    { "Variable": "$.role", "StringEquals": "admin" },
                                    {
                                        "And": [
                                            { "Variable": "$.role", "StringEquals": "editor" },
                                            {
                                                "Not": {
                                                    "Variable": "$.suspended",
                                                    "BooleanEquals": true
                                                }
                                            }
                                        ]
                                    }
                                ]
                            }
                        ],
                        "Next": "Allow"
                    }
                ],
                "Default": "Deny"
            },
            "Allow": { "Type": "Pass", "Result": "allow", "End": true },
            "Deny": { "Type": "Pass", "Result": "deny", "End": true }
        }
    });
    // Missing $.role short-circuits safely
    assert_eq!(run_asl(&sfn, def.clone(), json!({})).await.1, "deny");
    assert_eq!(
        run_asl(
            &sfn,
            def.clone(),
            json!({ "role": "admin", "suspended": true })
        )
        .await
        .1,
        "allow"
    );
    assert_eq!(
        run_asl(
            &sfn,
            def.clone(),
            json!({ "role": "editor", "suspended": false })
        )
        .await
        .1,
        "allow"
    );
    assert_eq!(
        run_asl(&sfn, def, json!({ "role": "editor", "suspended": true }))
            .await
            .1,
        "deny"
    );
}

#[tokio::test]
async fn e2e_898_sfn_parallel_multi_branch_aggregation_and_result_path() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Par",
        "States": {
            "Par": {
                "Type": "Parallel",
                "ResultPath": "$.branches",
                "Branches": [
                    {
                        "StartAt": "B0",
                        "States": { "B0": { "Type": "Pass", "Result": "first", "End": true } }
                    },
                    {
                        "StartAt": "B1",
                        "States": { "B1": { "Type": "Pass", "Result": 2, "End": true } }
                    },
                    {
                        "StartAt": "B2",
                        "States": { "B2": { "Type": "Pass", "Result": { "k": true }, "End": true } }
                    }
                ],
                "End": true
            }
        }
    });
    let (st, out, _, _) = run_asl(&srv.sfn(), def, json!({ "orig": "keep" })).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(
        out,
        json!({ "orig": "keep", "branches": ["first", 2, { "k": true }] })
    );
}

#[tokio::test]
async fn e2e_899_sfn_parallel_branch_parameters_and_result_selector() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Par",
        "States": {
            "Par": {
                "Type": "Parallel",
                "Parameters": { "x.$": "$.val" },
                "Branches": [
                    {
                        "StartAt": "A",
                        "States": {
                            "A": {
                                "Type": "Pass",
                                "Parameters": { "plus1.$": "States.MathAdd($.x, 1)" },
                                "End": true
                            }
                        }
                    },
                    {
                        "StartAt": "B",
                        "States": {
                            "B": {
                                "Type": "Pass",
                                "Parameters": { "plus10.$": "States.MathAdd($.x, 10)" },
                                "End": true
                            }
                        }
                    }
                ],
                "ResultSelector": {
                    "a.$": "$[0].plus1",
                    "b.$": "$[1].plus10"
                },
                "End": true
            }
        }
    });
    let (st, out, _, _) = run_asl(&srv.sfn(), def, json!({ "val": 5 })).await;
    assert_eq!(
        (st, out),
        (ExecutionStatus::Succeeded, json!({ "a": 6, "b": 15 }))
    );
}

#[tokio::test]
async fn e2e_900_sfn_parallel_branch_fail_propagates_and_catches() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Par",
        "States": {
            "Par": {
                "Type": "Parallel",
                "Branches": [
                    {
                        "StartAt": "Ok",
                        "States": { "Ok": { "Type": "Pass", "Result": 1, "End": true } }
                    },
                    {
                        "StartAt": "Bad",
                        "States": {
                            "Bad": { "Type": "Fail", "Error": "BranchBoom", "Cause": "oops" }
                        }
                    }
                ],
                "Catch": [{
                    "ErrorEquals": ["BranchBoom"],
                    "ResultPath": "$.caught",
                    "Next": "Recovered"
                }],
                "End": true
            },
            "Recovered": { "Type": "Pass", "End": true }
        }
    });
    let (st, out, _, _) = run_asl(&srv.sfn(), def, json!({ "reqId": "r-1" })).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["reqId"], "r-1");
    assert_eq!(out["caught"]["Error"], "BranchBoom");
    assert_eq!(out["caught"]["Cause"], "oops");
}

#[tokio::test]
async fn e2e_901_sfn_map_items_path_max_concurrency_and_result_path() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Process",
        "States": {
            "Process": {
                "Type": "Map",
                "ItemsPath": "$.nums",
                "MaxConcurrency": 2,
                "ItemProcessor": {
                    "StartAt": "AddTen",
                    "States": {
                        "AddTen": {
                            "Type": "Pass",
                            "Parameters": { "v.$": "States.MathAdd($, 10)" },
                            "OutputPath": "$.v",
                            "End": true
                        }
                    }
                },
                "ResultPath": "$.out",
                "End": true
            }
        }
    });
    let (st, out, _, _) =
        run_asl(&srv.sfn(), def, json!({ "tag": "t", "nums": [1, 2, 3, 4] })).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(
        out,
        json!({ "tag": "t", "nums": [1, 2, 3, 4], "out": [11, 12, 13, 14] })
    );
}

#[tokio::test]
async fn e2e_902_sfn_map_item_selector_with_index_value_and_outer_input() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "MapItems",
        "States": {
            "MapItems": {
                "Type": "Map",
                "ItemsPath": "$.items",
                "MaxConcurrencyPath": "$.limit",
                "ItemSelector": {
                    "idx.$": "$$.Map.Item.Index",
                    "label.$": "States.Format('{}:{}', $.prefix, $$.Map.Item.Value)"
                },
                "ItemProcessor": {
                    "StartAt": "Id",
                    "States": { "Id": { "Type": "Pass", "End": true } }
                },
                "End": true
            }
        }
    });
    let (st, out, _, _) = run_asl(
        &srv.sfn(),
        def,
        json!({ "prefix": "item", "limit": 2, "items": ["a", "b", "c"] }),
    )
    .await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(
        out,
        json!([
            { "idx": 0, "label": "item:a" },
            { "idx": 1, "label": "item:b" },
            { "idx": 2, "label": "item:c" }
        ])
    );
}

#[tokio::test]
async fn e2e_903_sfn_map_legacy_iterator_and_catch_on_item_failure() {
    let srv = TestServer::spawn().await;
    let def = json!({
        "StartAt": "Scan",
        "States": {
            "Scan": {
                "Type": "Map",
                "ItemsPath": "$.vals",
                "Iterator": {
                    "StartAt": "Check",
                    "States": {
                        "Check": {
                            "Type": "Choice",
                            "Choices": [
                                { "Variable": "$", "NumericLessThan": 0, "Next": "NegFail" }
                            ],
                            "Default": "Ok"
                        },
                        "NegFail": { "Type": "Fail", "Error": "NegativeValue", "Cause": "bad" },
                        "Ok": { "Type": "Pass", "End": true }
                    }
                },
                "Catch": [{
                    "ErrorEquals": ["NegativeValue"],
                    "ResultPath": "$.err",
                    "Next": "Handled"
                }],
                "End": true
            },
            "Handled": { "Type": "Pass", "End": true }
        }
    });
    let (st, out, _, _) = run_asl(&srv.sfn(), def, json!({ "vals": [1, -3, 5] })).await;
    assert_eq!(st, ExecutionStatus::Succeeded);
    assert_eq!(out["err"]["Error"], "NegativeValue");
    assert_eq!(out["vals"], json!([1, -3, 5]));
}
