//! Suite 05: EventBridge EventBus CRUD, Permissions & Pattern Matching Matrix
//! (21 tests: e2e_799..e2e_819).

use std::time::Duration;

use aws_sdk_sqs::types::QueueAttributeName;
use http::StatusCode;
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

async fn eb(srv: &TestServer, op: &str, payload: &Value) -> (StatusCode, Value) {
    srv.json_rpc(&format!("AWSEvents.{op}"), payload).await
}

async fn test_pattern(srv: &TestServer, pattern: &Value, event: &Value) -> bool {
    let (st, out) = eb(
        srv,
        "TestEventPattern",
        &json!({
            "EventPattern": pattern.to_string(),
            "Event": event.to_string(),
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "TestEventPattern failed: {out}");
    out["Result"].as_bool().unwrap()
}

async fn create_sqs(srv: &TestServer, prefix: &str) -> (String, String) {
    let sqs = srv.sqs();
    let url = sqs
        .create_queue()
        .queue_name(uid(prefix))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();
    let arn = sqs
        .get_queue_attributes()
        .queue_url(&url)
        .attribute_names(QueueAttributeName::QueueArn)
        .send()
        .await
        .unwrap()
        .attributes()
        .unwrap()[&QueueAttributeName::QueueArn]
        .clone();
    (url, arn)
}

#[tokio::test]
async fn e2e_799_eb_event_bus_crud_update_and_delete_default_rejected() {
    let srv = TestServer::spawn().await;
    let bus_name = uid("eb-bus");

    let (st1, c_out) = eb(
        &srv,
        "CreateEventBus",
        &json!({ "Name": bus_name, "Description": "initial desc" }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "{c_out}");
    assert!(c_out["EventBusArn"].as_str().unwrap().contains(&bus_name));

    let (st2, d_out) = eb(&srv, "DescribeEventBus", &json!({ "Name": bus_name })).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(d_out["Name"], bus_name);

    let (st3, u_out) = eb(
        &srv,
        "UpdateEventBus",
        &json!({ "Name": bus_name, "Description": "updated desc" }),
    )
    .await;
    assert_eq!(st3, StatusCode::OK, "{u_out}");
    assert_eq!(u_out["Description"], "updated desc");

    let (st4, l_out) = eb(&srv, "ListEventBuses", &json!({ "NamePrefix": bus_name })).await;
    assert_eq!(st4, StatusCode::OK);
    assert_eq!(l_out["EventBuses"].as_array().unwrap().len(), 1);

    let (st5, _) = eb(&srv, "DeleteEventBus", &json!({ "Name": bus_name })).await;
    assert_eq!(st5, StatusCode::OK);

    // Deleting default bus must be rejected
    let (st_def, _) = eb(&srv, "DeleteEventBus", &json!({ "Name": "default" })).await;
    assert_eq!(st_def, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_800_eb_event_bus_duplicate_and_nonexistent_errors() {
    let srv = TestServer::spawn().await;
    let bus = uid("dup-bus");

    let (st1, _) = eb(&srv, "CreateEventBus", &json!({ "Name": bus })).await;
    assert_eq!(st1, StatusCode::OK);
    let (st2, _) = eb(&srv, "CreateEventBus", &json!({ "Name": bus })).await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);

    let (st3, _) = eb(&srv, "DescribeEventBus", &json!({ "Name": uid("missing") })).await;
    assert_eq!(st3, StatusCode::BAD_REQUEST);
    let (st4, _) = eb(&srv, "DeleteEventBus", &json!({ "Name": uid("missing") })).await;
    assert_eq!(st4, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_801_eb_put_permission_policy_and_remove_all_permissions() {
    let srv = TestServer::spawn().await;
    let bus = uid("perm-bus");
    eb(&srv, "CreateEventBus", &json!({ "Name": bus })).await;

    let (st1, _) = eb(
        &srv,
        "PutPermission",
        &json!({
            "EventBusName": bus,
            "Action": "events:PutEvents",
            "Principal": "111122223333",
            "StatementId": "StmtA"
        }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK);

    let (st2, _) = eb(
        &srv,
        "PutPermission",
        &json!({
            "EventBusName": bus,
            "Action": "events:PutEvents",
            "Principal": "444455556666",
            "StatementId": "StmtB"
        }),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);

    let (_, d1) = eb(&srv, "DescribeEventBus", &json!({ "Name": bus })).await;
    let pol1 = d1["Policy"].as_str().unwrap();
    assert!(pol1.contains("StmtA") && pol1.contains("StmtB"));

    let (st3, _) = eb(
        &srv,
        "RemovePermission",
        &json!({ "EventBusName": bus, "StatementId": "StmtA" }),
    )
    .await;
    assert_eq!(st3, StatusCode::OK);

    let (_, d2) = eb(&srv, "DescribeEventBus", &json!({ "Name": bus })).await;
    let pol2 = d2["Policy"].as_str().unwrap();
    assert!(!pol2.contains("StmtA") && pol2.contains("StmtB"));

    let (st4, _) = eb(
        &srv,
        "RemovePermission",
        &json!({ "EventBusName": bus, "RemoveAllPermissions": true }),
    )
    .await;
    assert_eq!(st4, StatusCode::OK);

    let (_, d3) = eb(&srv, "DescribeEventBus", &json!({ "Name": bus })).await;
    assert!(d3.get("Policy").is_none_or(Value::is_null));
}

#[tokio::test]
async fn e2e_802_eb_pattern_exact_string_numeric_and_null() {
    let srv = TestServer::spawn().await;
    let pat = json!({
        "source": ["app.billing"],
        "detail": {
            "version": [2],
            "error": [null]
        }
    });
    assert!(
        test_pattern(
            &srv,
            &pat,
            &json!({
                "source": "app.billing",
                "detail": { "version": 2, "error": null }
            })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({
                "source": "app.billing",
                "detail": { "version": 2, "error": "boom" }
            })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({
                "source": "app.billing",
                "detail": { "version": 3, "error": null }
            })
        )
        .await
    );
}

#[tokio::test]
async fn e2e_803_eb_pattern_prefix_and_prefix_ignore_case() {
    let srv = TestServer::spawn().await;
    let pat = json!({
        "detail": {
            "region": [{ "prefix": "us-" }],
            "env": [{ "prefix": { "equals-ignore-case": "prod-" } }]
        }
    });
    assert!(
        test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "region": "us-west-2", "env": "PROD-east" } })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "region": "US-west-2", "env": "PROD-east" } })
        )
        .await
    );
}

#[tokio::test]
async fn e2e_804_eb_pattern_suffix_and_suffix_ignore_case() {
    let srv = TestServer::spawn().await;
    let pat = json!({
        "detail": {
            "img": [{ "suffix": ".png" }],
            "doc": [{ "suffix": { "equals-ignore-case": ".json" } }]
        }
    });
    assert!(
        test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "img": "hero.png", "doc": "config.JSON" } })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "img": "hero.PNG", "doc": "config.JSON" } })
        )
        .await
    );
}

#[tokio::test]
async fn e2e_805_eb_pattern_equals_ignore_case() {
    let srv = TestServer::spawn().await;
    let pat = json!({
        "detail-type": [{ "equals-ignore-case": "OrderCreated" }]
    });
    assert!(test_pattern(&srv, &pat, &json!({ "detail-type": "ordercreated" })).await);
    assert!(test_pattern(&srv, &pat, &json!({ "detail-type": "ORDERCREATED" })).await);
    assert!(!test_pattern(&srv, &pat, &json!({ "detail-type": "OrderDeleted" })).await);
}

#[tokio::test]
async fn e2e_806_eb_pattern_anything_but_strings_and_numbers() {
    let srv = TestServer::spawn().await;
    let pat = json!({
        "detail": {
            "state": [{ "anything-but": ["initializing", "terminated"] }],
            "code": [{ "anything-but": [400, 500] }]
        }
    });
    assert!(
        test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "state": "running", "code": 200 } })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "state": "terminated", "code": 200 } })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "state": "running", "code": 500 } })
        )
        .await
    );
}

#[tokio::test]
async fn e2e_807_eb_pattern_anything_but_prefix_suffix_ignore_case_wildcard() {
    let srv = TestServer::spawn().await;
    let pat = json!({
        "detail": {
            "a": [{ "anything-but": { "prefix": "tmp-" } }],
            "b": [{ "anything-but": { "suffix": ".bak" } }],
            "c": [{ "anything-but": { "equals-ignore-case": "debug" } }],
            "d": [{ "anything-but": { "wildcard": "test/*/skip" } }]
        }
    });
    assert!(
        test_pattern(
            &srv,
            &pat,
            &json!({
                "detail": { "a": "prod-1", "b": "file.csv", "c": "INFO", "d": "test/x/run" }
            })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({
                "detail": { "a": "tmp-1", "b": "file.csv", "c": "INFO", "d": "test/x/run" }
            })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({
                "detail": { "a": "prod-1", "b": "file.bak", "c": "INFO", "d": "test/x/run" }
            })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({
                "detail": { "a": "prod-1", "b": "file.csv", "c": "DEBUG", "d": "test/x/run" }
            })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({
                "detail": { "a": "prod-1", "b": "file.csv", "c": "INFO", "d": "test/abc/skip" }
            })
        )
        .await
    );
}

#[tokio::test]
async fn e2e_808_eb_pattern_numeric_all_operators_and_ranges() {
    let srv = TestServer::spawn().await;
    let pat = json!({
        "detail": {
            "exact": [{ "numeric": ["=", 42] }],
            "open": [{ "numeric": [">", -10.5, "<", 0.5] }],
            "closed": [{ "numeric": [">=", 100, "<=", 200] }]
        }
    });
    assert!(
        test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "exact": 42, "open": -5.25, "closed": 100 } })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "exact": 42, "open": -10.5, "closed": 100 } })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "exact": 42, "open": 0.0, "closed": 200.1 } })
        )
        .await
    );
}

#[tokio::test]
async fn e2e_809_eb_pattern_exists_true_and_false_nested() {
    let srv = TestServer::spawn().await;
    let pat = json!({
        "detail": {
            "meta": {
                "traceId": [{ "exists": true }],
                "deprecated": [{ "exists": false }]
            }
        }
    });
    assert!(
        test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "meta": { "traceId": "abc" } } })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "meta": { "traceId": "abc", "deprecated": true } } })
        )
        .await
    );
    assert!(!test_pattern(&srv, &pat, &json!({ "detail": { "meta": {} } })).await);
}

#[tokio::test]
async fn e2e_810_eb_pattern_cidr_ipv4_and_ipv6() {
    let srv = TestServer::spawn().await;
    let pat_v4 = json!({ "detail": { "ip": [{ "cidr": "10.20.0.0/16" }] } });
    assert!(test_pattern(&srv, &pat_v4, &json!({ "detail": { "ip": "10.20.42.7" } })).await);
    assert!(!test_pattern(&srv, &pat_v4, &json!({ "detail": { "ip": "10.21.0.1" } })).await);

    let pat_v6 = json!({ "detail": { "ip": [{ "cidr": "2001:db8::/32" }] } });
    assert!(
        test_pattern(
            &srv,
            &pat_v6,
            &json!({ "detail": { "ip": "2001:db8:abcd::1" } })
        )
        .await
    );
    assert!(!test_pattern(&srv, &pat_v6, &json!({ "detail": { "ip": "2001:db9::1" } })).await);
}

#[tokio::test]
async fn e2e_811_eb_pattern_wildcard_and_consecutive_stars_rejected() {
    let srv = TestServer::spawn().await;
    let pat = json!({
        "detail": { "path": [{ "wildcard": "dir/*/file-*.log" }] }
    });
    assert!(
        test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "path": "dir/2026/file-app.log" } })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({ "detail": { "path": "dir/2026/file-app.txt" } })
        )
        .await
    );

    // Consecutive ** rejected
    let (st, _) = eb(
        &srv,
        "TestEventPattern",
        &json!({
            "EventPattern": json!({ "detail": { "p": [{ "wildcard": "a**b" }] } }).to_string(),
            "Event": json!({ "detail": { "p": "axxb" } }).to_string()
        }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_812_eb_pattern_or_top_level_and_nested() {
    let srv = TestServer::spawn().await;
    let pat = json!({
        "source": ["svc.checkout"],
        "detail": {
            "$or": [
                { "currency": ["USD"], "amount": [{ "numeric": [">=", 100] }] },
                { "vip": ["gold"] }
            ]
        }
    });
    // Branch 1 matches
    assert!(
        test_pattern(
            &srv,
            &pat,
            &json!({ "source": "svc.checkout", "detail": { "currency": "USD", "amount": 150 } })
        )
        .await
    );
    // Branch 2 matches
    assert!(
        test_pattern(
            &srv,
            &pat,
            &json!({
                "source": "svc.checkout",
                "detail": { "currency": "EUR", "amount": 5, "vip": "gold" }
            })
        )
        .await
    );
    // Neither matches
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({
                "source": "svc.checkout",
                "detail": { "currency": "USD", "amount": 50, "vip": "silver" }
            })
        )
        .await
    );
}

#[tokio::test]
async fn e2e_813_eb_pattern_nested_objects_and_array_element_matching() {
    let srv = TestServer::spawn().await;
    let pat = json!({
        "detail": {
            "org": { "team": { "name": ["platform"] } },
            "tags": ["urgent"]
        }
    });
    assert!(
        test_pattern(
            &srv,
            &pat,
            &json!({
                "detail": {
                    "org": { "team": { "name": "platform" } },
                    "tags": ["billing", "urgent", "v2"]
                }
            })
        )
        .await
    );
    assert!(
        !test_pattern(
            &srv,
            &pat,
            &json!({
                "detail": {
                    "org": { "team": { "name": "platform" } },
                    "tags": ["billing", "normal"]
                }
            })
        )
        .await
    );
}

#[tokio::test]
async fn e2e_814_eb_pattern_source_detail_type_detail_multi_and() {
    let srv = TestServer::spawn().await;
    let (q_url, q_arn) = create_sqs(&srv, "eb-and-q").await;
    let rule = uid("and-rule");

    let (st1, _) = eb(
        &srv,
        "PutRule",
        &json!({
            "Name": rule,
            "EventPattern": json!({
                "source": ["com.acme.orders"],
                "detail-type": ["OrderPlaced"],
                "detail": { "region": ["us-east-1"] }
            }).to_string()
        }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK);
    let (st2, _) = eb(
        &srv,
        "PutTargets",
        &json!({ "Rule": rule, "Targets": [{ "Id": "t1", "Arn": q_arn }] }),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);

    // Non-matching detail-type, non-matching region, and full match
    let (st3, out) = eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [
                {
                    "Source": "com.acme.orders",
                    "DetailType": "OrderCancelled",
                    "Detail": json!({"region": "us-east-1", "id": "drop1"}).to_string()
                },
                {
                    "Source": "com.acme.orders",
                    "DetailType": "OrderPlaced",
                    "Detail": json!({"region": "eu-west-1", "id": "drop2"}).to_string()
                },
                {
                    "Source": "com.acme.orders",
                    "DetailType": "OrderPlaced",
                    "Detail": json!({"region": "us-east-1", "id": "hit"}).to_string()
                }
            ]
        }),
    )
    .await;
    assert_eq!(st3, StatusCode::OK);
    assert_eq!(out["FailedEntryCount"], 0);

    let r = srv
        .sqs()
        .receive_message()
        .queue_url(&q_url)
        .wait_time_seconds(2)
        .max_number_of_messages(5)
        .send()
        .await
        .unwrap();
    assert_eq!(r.messages().len(), 1);
    let body: Value = serde_json::from_str(r.messages()[0].body().unwrap()).unwrap();
    assert_eq!(body["detail"]["id"], "hit");
}

#[tokio::test]
async fn e2e_815_eb_invalid_pattern_json_and_unknown_operator_rejected() {
    let srv = TestServer::spawn().await;
    let bad_patterns = [
        "{not-json".to_owned(),
        "[]".to_owned(),
        json!({ "detail": { "x": [{ "unknown-op": "foo" }] } }).to_string(),
        json!({ "detail": { "ip": [{ "cidr": "not-a-cidr" }] } }).to_string(),
    ];
    for (i, pat) in bad_patterns.iter().enumerate() {
        let (st, _) = eb(
            &srv,
            "PutRule",
            &json!({ "Name": uid(&format!("bad-{i}")), "EventPattern": pat }),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400 for {pat}");
    }
}

#[tokio::test]
async fn e2e_816_eb_enable_disable_rule_toggles_live_delivery() {
    let srv = TestServer::spawn().await;
    let (q_url, q_arn) = create_sqs(&srv, "eb-tog-q").await;
    let rule = uid("tog-rule");

    eb(
        &srv,
        "PutRule",
        &json!({
            "Name": rule,
            "EventPattern": json!({ "source": ["toggle.test"] }).to_string()
        }),
    )
    .await;
    eb(
        &srv,
        "PutTargets",
        &json!({ "Rule": rule, "Targets": [{ "Id": "t1", "Arn": q_arn }] }),
    )
    .await;

    // Disable rule
    let (d_st, _) = eb(&srv, "DisableRule", &json!({ "Name": rule })).await;
    assert_eq!(d_st, StatusCode::OK);
    let (_, desc) = eb(&srv, "DescribeRule", &json!({ "Name": rule })).await;
    assert_eq!(desc["State"], "DISABLED");

    eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [{
                "Source": "toggle.test",
                "DetailType": "ev",
                "Detail": r#"{"n":1}"#
            }]
        }),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        srv.sqs()
            .receive_message()
            .queue_url(&q_url)
            .send()
            .await
            .unwrap()
            .messages()
            .is_empty()
    );

    // Re-enable rule
    let (e_st, _) = eb(&srv, "EnableRule", &json!({ "Name": rule })).await;
    assert_eq!(e_st, StatusCode::OK);
    eb(
        &srv,
        "PutEvents",
        &json!({
            "Entries": [{
                "Source": "toggle.test",
                "DetailType": "ev",
                "Detail": r#"{"n":2}"#
            }]
        }),
    )
    .await;

    let r = srv
        .sqs()
        .receive_message()
        .queue_url(&q_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    assert_eq!(r.messages().len(), 1);
    let ev: Value = serde_json::from_str(r.messages()[0].body().unwrap()).unwrap();
    assert_eq!(ev["detail"]["n"], 2);
}

#[tokio::test]
async fn e2e_817_eb_list_rules_prefix_bus_isolation_and_describe() {
    let srv = TestServer::spawn().await;
    let bus = uid("lr-bus");
    eb(&srv, "CreateEventBus", &json!({ "Name": bus })).await;

    let pfx = uid("lrp");
    for i in 0..2 {
        eb(
            &srv,
            "PutRule",
            &json!({
                "Name": format!("{pfx}-{i}"),
                "EventBusName": bus,
                "Description": format!("rule {i}"),
                "EventPattern": json!({"source":["s"]}).to_string()
            }),
        )
        .await;
    }
    eb(
        &srv,
        "PutRule",
        &json!({
            "Name": format!("{pfx}-default"),
            "EventPattern": json!({"source":["s"]}).to_string()
        }),
    )
    .await;

    let (st, list_custom) = eb(
        &srv,
        "ListRules",
        &json!({ "EventBusName": bus, "NamePrefix": pfx }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list_custom["Rules"].as_array().unwrap().len(), 2);

    let (_, list_def) = eb(&srv, "ListRules", &json!({ "NamePrefix": pfx })).await;
    assert_eq!(list_def["Rules"].as_array().unwrap().len(), 1);

    let (dst, desc) = eb(
        &srv,
        "DescribeRule",
        &json!({ "Name": format!("{pfx}-0"), "EventBusName": bus }),
    )
    .await;
    assert_eq!(dst, StatusCode::OK);
    assert_eq!(desc["Description"], "rule 0");
    assert_eq!(desc["EventBusName"], bus);
}

#[tokio::test]
async fn e2e_818_eb_list_rule_names_by_target_multiple_rules() {
    let srv = TestServer::spawn().await;
    let (_q_url, q_arn) = create_sqs(&srv, "rev-q").await;
    let mut rules = Vec::new();
    for i in 0..3 {
        let name = uid(&format!("rev-r{i}"));
        eb(
            &srv,
            "PutRule",
            &json!({ "Name": name, "EventPattern": json!({"source":["x"]}).to_string() }),
        )
        .await;
        eb(
            &srv,
            "PutTargets",
            &json!({ "Rule": name, "Targets": [{ "Id": "t", "Arn": q_arn }] }),
        )
        .await;
        rules.push(name);
    }

    let (st1, out1) = eb(
        &srv,
        "ListRuleNamesByTarget",
        &json!({ "TargetArn": q_arn }),
    )
    .await;
    assert_eq!(st1, StatusCode::OK);
    let names1: Vec<&str> = out1["RuleNames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(names1.len(), 3);
    for r in &rules {
        assert!(names1.contains(&r.as_str()));
    }

    eb(
        &srv,
        "RemoveTargets",
        &json!({ "Rule": rules[0], "Ids": ["t"] }),
    )
    .await;
    let (_, out2) = eb(
        &srv,
        "ListRuleNamesByTarget",
        &json!({ "TargetArn": q_arn }),
    )
    .await;
    assert_eq!(out2["RuleNames"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn e2e_819_eb_delete_rule_with_targets_rejected_until_removed_or_forced() {
    let srv = TestServer::spawn().await;
    let (_q_url, q_arn) = create_sqs(&srv, "delr-q").await;
    let r1 = uid("delr-1");
    let r2 = uid("delr-2");

    for r in [&r1, &r2] {
        eb(
            &srv,
            "PutRule",
            &json!({ "Name": r, "EventPattern": json!({"source":["s"]}).to_string() }),
        )
        .await;
        eb(
            &srv,
            "PutTargets",
            &json!({ "Rule": r, "Targets": [{ "Id": "t1", "Arn": q_arn }] }),
        )
        .await;
    }

    // Deleting without Force fails when targets exist
    let (st_fail, _) = eb(&srv, "DeleteRule", &json!({ "Name": r1 })).await;
    assert_eq!(st_fail, StatusCode::BAD_REQUEST);

    // RemoveTargets then DeleteRule succeeds
    let (st_rm, _) = eb(&srv, "RemoveTargets", &json!({ "Rule": r1, "Ids": ["t1"] })).await;
    assert_eq!(st_rm, StatusCode::OK);
    let (st_ok1, _) = eb(&srv, "DeleteRule", &json!({ "Name": r1 })).await;
    assert_eq!(st_ok1, StatusCode::OK);

    // DeleteRule with Force=true succeeds directly
    let (st_ok2, _) = eb(&srv, "DeleteRule", &json!({ "Name": r2, "Force": true })).await;
    assert_eq!(st_ok2, StatusCode::OK);
}
