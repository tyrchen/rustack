//! Suite 04: SNS FilterPolicy Matrix across MessageAttributes & MessageBody Scopes
//! (21 tests: e2e_778..e2e_798).

use std::{fmt::Write, time::Duration};

use aws_sdk_sqs::types::QueueAttributeName;
use http::StatusCode;
use serde_json::{Value, json};

use crate::harness::{TestServer, uid};

fn enc(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_owned())
}

async fn setup_filtered_queue(
    srv: &TestServer,
    topic_arn: &str,
    filter_policy: &Value,
    scope: &str,
) -> (String, String) {
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("flt-q"))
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

    let raw_delivery = if scope == "MessageBody" {
        "true"
    } else {
        "false"
    };
    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={}&Protocol=sqs&Endpoint={}&Attributes.entry.1.\
                 key=RawMessageDelivery&Attributes.entry.1.value={raw_delivery}&Attributes.entry.\
                 2.key=FilterPolicy&Attributes.entry.2.value={}&Attributes.entry.3.\
                 key=FilterPolicyScope&Attributes.entry.3.value={}",
                enc(topic_arn),
                enc(&q_arn),
                enc(&filter_policy.to_string()),
                enc(scope)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "Subscribe with filter failed: {xml}");
    let sub_arn = xml_tag(&xml, "SubscriptionArn").unwrap();
    (q_url, sub_arn)
}

fn unwrap_sns_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body)
        && v.get("Type").and_then(Value::as_str) == Some("Notification")
        && let Some(msg) = v.get("Message").and_then(Value::as_str)
    {
        return msg.to_owned();
    }
    body.to_owned()
}

async fn create_topic(srv: &TestServer, prefix: &str) -> String {
    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=CreateTopic&Name={}", enc(&uid(prefix))),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    xml_tag(&xml, "TopicArn").unwrap()
}

async fn publish_with_attrs(
    srv: &TestServer,
    topic_arn: &str,
    msg: &str,
    attrs: &[(&str, &str, &str)],
) {
    let mut body = format!(
        "Action=Publish&TopicArn={}&Message={}",
        enc(topic_arn),
        enc(msg)
    );
    for (idx, (name, dtype, val)) in attrs.iter().enumerate() {
        let i = idx + 1;
        let _ = write!(
            body,
            "&MessageAttributes.entry.{i}.Name={}&MessageAttributes.entry.{i}.Value.DataType={}&\
             MessageAttributes.entry.{i}.Value.StringValue={}",
            enc(name),
            enc(dtype),
            enc(val)
        );
    }
    let (st, xml) = srv.form_rpc("sns", &body).await;
    assert_eq!(st, StatusCode::OK, "Publish failed: {xml}");
}

async fn drain_bodies(srv: &TestServer, q_url: &str, expected: usize) -> Vec<String> {
    let sqs = srv.sqs();
    let mut got = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while got.len() < expected && tokio::time::Instant::now() < deadline {
        let r = sqs
            .receive_message()
            .queue_url(q_url)
            .max_number_of_messages(10)
            .send()
            .await
            .unwrap();
        for m in r.messages() {
            got.push(unwrap_sns_message(m.body().unwrap()));
            sqs.delete_message()
                .queue_url(q_url)
                .receipt_handle(m.receipt_handle().unwrap())
                .send()
                .await
                .unwrap();
        }
        if got.len() < expected {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let extra = sqs
        .receive_message()
        .queue_url(q_url)
        .max_number_of_messages(10)
        .send()
        .await
        .unwrap();
    for m in extra.messages() {
        got.push(unwrap_sns_message(m.body().unwrap()));
    }
    got
}

#[tokio::test]
async fn e2e_778_sns_filter_attr_exact_string_and_array_or() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-str").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "env": ["prod", "staging"] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "m-prod", &[("env", "String", "prod")]).await;
    publish_with_attrs(&srv, &topic, "m-dev", &[("env", "String", "dev")]).await;
    publish_with_attrs(&srv, &topic, "m-stg", &[("env", "String", "staging")]).await;
    publish_with_attrs(&srv, &topic, "m-none", &[]).await;

    let mut bodies = drain_bodies(&srv, &q, 2).await;
    bodies.sort();
    assert_eq!(bodies, vec!["m-prod", "m-stg"]);
}

#[tokio::test]
async fn e2e_779_sns_filter_attr_exact_numeric_match() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-num").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "tier": [1, 3] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "t1", &[("tier", "Number", "1")]).await;
    publish_with_attrs(&srv, &topic, "t2", &[("tier", "Number", "2")]).await;
    publish_with_attrs(&srv, &topic, "t3", &[("tier", "Number", "3")]).await;

    let mut bodies = drain_bodies(&srv, &q, 2).await;
    bodies.sort();
    assert_eq!(bodies, vec!["t1", "t3"]);
}

#[tokio::test]
async fn e2e_780_sns_filter_attr_prefix_matching() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-pre").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "event": [{ "prefix": "order." }] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "hit", &[("event", "String", "order.created")]).await;
    publish_with_attrs(
        &srv,
        &topic,
        "miss1",
        &[("event", "String", "orders.created")],
    )
    .await;
    publish_with_attrs(
        &srv,
        &topic,
        "miss2",
        &[("event", "String", "my.order.created")],
    )
    .await;

    assert_eq!(drain_bodies(&srv, &q, 1).await, vec!["hit"]);
}

#[tokio::test]
async fn e2e_781_sns_filter_attr_suffix_matching() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-suf").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "file": [{ "suffix": ".parquet" }] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "hit", &[("file", "String", "sales.parquet")]).await;
    publish_with_attrs(
        &srv,
        &topic,
        "miss",
        &[("file", "String", "sales.parquet.tmp")],
    )
    .await;

    assert_eq!(drain_bodies(&srv, &q, 1).await, vec!["hit"]);
}

#[tokio::test]
async fn e2e_782_sns_filter_attr_anything_but_single_string() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-ab1").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "status": [{ "anything-but": "cancelled" }] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "ok", &[("status", "String", "active")]).await;
    publish_with_attrs(&srv, &topic, "drop1", &[("status", "String", "cancelled")]).await;
    publish_with_attrs(&srv, &topic, "drop2", &[]).await;

    assert_eq!(drain_bodies(&srv, &q, 1).await, vec!["ok"]);
}

#[tokio::test]
async fn e2e_783_sns_filter_attr_anything_but_string_array() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-aba").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "region": [{ "anything-but": ["ap-south-1", "eu-west-1"] }] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "keep", &[("region", "String", "us-east-1")]).await;
    publish_with_attrs(&srv, &topic, "drop1", &[("region", "String", "ap-south-1")]).await;
    publish_with_attrs(&srv, &topic, "drop2", &[("region", "String", "eu-west-1")]).await;

    assert_eq!(drain_bodies(&srv, &q, 1).await, vec!["keep"]);
}

#[tokio::test]
async fn e2e_784_sns_filter_attr_anything_but_numeric() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-abn").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "code": [{ "anything-but": [400, 500] }] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "ok200", &[("code", "Number", "200")]).await;
    publish_with_attrs(&srv, &topic, "bad400", &[("code", "Number", "400")]).await;
    publish_with_attrs(&srv, &topic, "bad500", &[("code", "Number", "500")]).await;

    assert_eq!(drain_bodies(&srv, &q, 1).await, vec!["ok200"]);
}

#[tokio::test]
async fn e2e_785_sns_filter_attr_numeric_exact_equals() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-neq").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "priority": [{ "numeric": ["=", 5] }] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "p4", &[("priority", "Number", "4")]).await;
    publish_with_attrs(&srv, &topic, "p5", &[("priority", "Number", "5")]).await;
    publish_with_attrs(&srv, &topic, "p5f", &[("priority", "Number", "5.0")]).await;
    publish_with_attrs(&srv, &topic, "p6", &[("priority", "Number", "6")]).await;

    let mut bodies = drain_bodies(&srv, &q, 2).await;
    bodies.sort();
    assert_eq!(bodies, vec!["p5", "p5f"]);
}

#[tokio::test]
async fn e2e_786_sns_filter_attr_numeric_strict_gt_and_lt() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-gtlt").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "score": [{ "numeric": [">", 10, "<", 20] }] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "at10", &[("score", "Number", "10")]).await;
    publish_with_attrs(&srv, &topic, "in15", &[("score", "Number", "15")]).await;
    publish_with_attrs(&srv, &topic, "at20", &[("score", "Number", "20")]).await;

    assert_eq!(drain_bodies(&srv, &q, 1).await, vec!["in15"]);
}

#[tokio::test]
async fn e2e_787_sns_filter_attr_numeric_inclusive_gte_and_lte() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-ge").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "score": [{ "numeric": [">=", 10, "<=", 20] }] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "low", &[("score", "Number", "9.9")]).await;
    publish_with_attrs(&srv, &topic, "b10", &[("score", "Number", "10")]).await;
    publish_with_attrs(&srv, &topic, "b20", &[("score", "Number", "20")]).await;
    publish_with_attrs(&srv, &topic, "high", &[("score", "Number", "20.1")]).await;

    let mut bodies = drain_bodies(&srv, &q, 2).await;
    bodies.sort();
    assert_eq!(bodies, vec!["b10", "b20"]);
}

#[tokio::test]
async fn e2e_788_sns_filter_attr_numeric_negative_and_decimal() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-neg").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "temp": [{ "numeric": [">=", -10.5, "<=", -2.5] }] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "cold", &[("temp", "Number", "-11")]).await;
    publish_with_attrs(&srv, &topic, "mid", &[("temp", "Number", "-5.25")]).await;
    publish_with_attrs(&srv, &topic, "warm", &[("temp", "Number", "0")]).await;

    assert_eq!(drain_bodies(&srv, &q, 1).await, vec!["mid"]);
}

#[tokio::test]
async fn e2e_789_sns_filter_attr_exists_true_and_false() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-ex").await;
    let (q_has, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "trace_id": [{ "exists": true }] }),
        "MessageAttributes",
    )
    .await;
    let (q_no, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "trace_id": [{ "exists": false }] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "with-trace", &[("trace_id", "String", "t1")]).await;
    publish_with_attrs(&srv, &topic, "no-trace", &[]).await;

    assert_eq!(drain_bodies(&srv, &q_has, 1).await, vec!["with-trace"]);
    assert_eq!(drain_bodies(&srv, &q_no, 1).await, vec!["no-trace"]);
}

#[tokio::test]
async fn e2e_790_sns_filter_attr_multi_key_and_semantics() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-and").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({
            "service": ["billing"],
            "severity": ["high", "critical"],
            "amount": [{ "numeric": [">=", 100] }]
        }),
        "MessageAttributes",
    )
    .await;

    // Missing amount -> rejected
    publish_with_attrs(
        &srv,
        &topic,
        "miss-amt",
        &[
            ("service", "String", "billing"),
            ("severity", "String", "high"),
        ],
    )
    .await;
    // Low amount -> rejected
    publish_with_attrs(
        &srv,
        &topic,
        "low-amt",
        &[
            ("service", "String", "billing"),
            ("severity", "String", "critical"),
            ("amount", "Number", "99"),
        ],
    )
    .await;
    // All 3 match -> delivered
    publish_with_attrs(
        &srv,
        &topic,
        "all-match",
        &[
            ("service", "String", "billing"),
            ("severity", "String", "critical"),
            ("amount", "Number", "150"),
        ],
    )
    .await;

    assert_eq!(drain_bodies(&srv, &q, 1).await, vec!["all-match"]);
}

#[tokio::test]
async fn e2e_791_sns_filter_attr_mixed_or_conditions_single_key() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-mix").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({
            "code": ["OK", { "prefix": "WARN_" }, { "suffix": "_RETRY" }]
        }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "m1", &[("code", "String", "OK")]).await;
    publish_with_attrs(&srv, &topic, "m2", &[("code", "String", "WARN_DISK")]).await;
    publish_with_attrs(&srv, &topic, "m3", &[("code", "String", "NET_RETRY")]).await;
    publish_with_attrs(&srv, &topic, "m4", &[("code", "String", "FATAL")]).await;

    let mut bodies = drain_bodies(&srv, &q, 3).await;
    bodies.sort();
    assert_eq!(bodies, vec!["m1", "m2", "m3"]);
}

#[tokio::test]
async fn e2e_792_sns_filter_body_scope_exact_and_array_or() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-bstr").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "type": ["invoice", "receipt"] }),
        "MessageBody",
    )
    .await;

    publish_with_attrs(&srv, &topic, r#"{"type":"invoice","id":1}"#, &[]).await;
    publish_with_attrs(&srv, &topic, r#"{"type":"quote","id":2}"#, &[]).await;
    publish_with_attrs(&srv, &topic, r#"{"type":"receipt","id":3}"#, &[]).await;

    let bodies = drain_bodies(&srv, &q, 2).await;
    assert_eq!(bodies.len(), 2);
    assert!(bodies.iter().any(|b| b.contains("invoice")));
    assert!(bodies.iter().any(|b| b.contains("receipt")));
}

#[tokio::test]
async fn e2e_793_sns_filter_body_scope_prefix_and_suffix() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-bps").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({
            "topic": [{ "prefix": "payments." }],
            "ext": [{ "suffix": ".json" }]
        }),
        "MessageBody",
    )
    .await;

    publish_with_attrs(
        &srv,
        &topic,
        r#"{"topic":"payments.refund","ext":"a.json"}"#,
        &[],
    )
    .await;
    publish_with_attrs(
        &srv,
        &topic,
        r#"{"topic":"payments.refund","ext":"a.xml"}"#,
        &[],
    )
    .await;

    let bodies = drain_bodies(&srv, &q, 1).await;
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains("a.json"));
}

#[tokio::test]
async fn e2e_794_sns_filter_body_scope_numeric_range_and_exact() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-bnum").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({
            "version": [2],
            "latencyMs": [{ "numeric": [">=", 50, "<", 200] }]
        }),
        "MessageBody",
    )
    .await;

    publish_with_attrs(&srv, &topic, r#"{"version":2,"latencyMs":120}"#, &[]).await;
    publish_with_attrs(&srv, &topic, r#"{"version":2,"latencyMs":200}"#, &[]).await;
    publish_with_attrs(&srv, &topic, r#"{"version":1,"latencyMs":120}"#, &[]).await;

    let bodies = drain_bodies(&srv, &q, 1).await;
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains("120"));
}

#[tokio::test]
async fn e2e_795_sns_filter_body_scope_anything_but_and_exists() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-bab").await;
    let (q, _) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({
            "kind": [{ "anything-but": "heartbeat" }],
            "debug": [{ "exists": false }]
        }),
        "MessageBody",
    )
    .await;

    publish_with_attrs(&srv, &topic, r#"{"kind":"alert"}"#, &[]).await;
    publish_with_attrs(&srv, &topic, r#"{"kind":"heartbeat"}"#, &[]).await;
    publish_with_attrs(&srv, &topic, r#"{"kind":"alert","debug":true}"#, &[]).await;

    let bodies = drain_bodies(&srv, &q, 1).await;
    assert_eq!(bodies, vec![r#"{"kind":"alert"}"#]);
}

#[tokio::test]
async fn e2e_796_sns_filter_invalid_policy_json_rejected() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-inv").await;
    let sqs = srv.sqs();
    let q_url = sqs
        .create_queue()
        .queue_name(uid("flt-inv-q"))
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

    let (st1, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={}&Protocol=sqs&Endpoint={}&Attributes.entry.1.\
                 key=FilterPolicy&Attributes.entry.1.value={}",
                enc(&topic),
                enc(&q_arn),
                enc("{not-valid-json")
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    // Subscribe cleanly then attempt invalid update
    let (_, sub_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={}&Protocol=sqs&Endpoint={}",
                enc(&topic),
                enc(&q_arn)
            ),
        )
        .await;
    let sub_arn = xml_tag(&sub_xml, "SubscriptionArn").unwrap();
    let (st2, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetSubscriptionAttributes&SubscriptionArn={}&AttributeName=FilterPolicy&\
                 AttributeValue={}",
                enc(&sub_arn),
                enc("[[[broken")
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_797_sns_filter_live_update_changes_subsequent_delivery() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-upd").await;
    let (q, sub_arn) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "color": ["red"] }),
        "MessageAttributes",
    )
    .await;

    publish_with_attrs(&srv, &topic, "r1", &[("color", "String", "red")]).await;
    publish_with_attrs(&srv, &topic, "b1", &[("color", "String", "blue")]).await;
    assert_eq!(drain_bodies(&srv, &q, 1).await, vec!["r1"]);

    // Update filter policy live to blue
    let (st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetSubscriptionAttributes&SubscriptionArn={}&AttributeName=FilterPolicy&\
                 AttributeValue={}",
                enc(&sub_arn),
                enc(r#"{"color":["blue"]}"#)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    publish_with_attrs(&srv, &topic, "r2", &[("color", "String", "red")]).await;
    publish_with_attrs(&srv, &topic, "b2", &[("color", "String", "blue")]).await;
    assert_eq!(drain_bodies(&srv, &q, 1).await, vec!["b2"]);
}

#[tokio::test]
async fn e2e_798_sns_filter_clear_and_scope_switch_live() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, "flt-clr").await;
    let (q, sub_arn) = setup_filtered_queue(
        &srv,
        &topic,
        &json!({ "tag": ["keep"] }),
        "MessageAttributes",
    )
    .await;

    // Switch scope to MessageBody
    let (st1, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetSubscriptionAttributes&SubscriptionArn={}&\
                 AttributeName=FilterPolicyScope&AttributeValue=MessageBody",
                enc(&sub_arn)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    publish_with_attrs(&srv, &topic, r#"{"tag":"keep"}"#, &[]).await;
    publish_with_attrs(&srv, &topic, r#"{"tag":"skip"}"#, &[]).await;
    assert_eq!(drain_bodies(&srv, &q, 1).await, vec![r#"{"tag":"keep"}"#]);

    // Clear FilterPolicy completely -> all messages pass
    let (st2, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetSubscriptionAttributes&SubscriptionArn={}&AttributeName=FilterPolicy&\
                 AttributeValue=",
                enc(&sub_arn)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    publish_with_attrs(&srv, &topic, "unfiltered-plain-text", &[]).await;
    assert_eq!(
        drain_bodies(&srv, &q, 1).await,
        vec!["unfiltered-plain-text"]
    );
}
