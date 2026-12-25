use bytes::Bytes;
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::harness::TestServer;

#[tokio::test]
async fn v6_009_bedrock2_tool_calling_agent_chaos_and_apply_guardrail() {
    let srv = TestServer::spawn().await;

    // 1. Deterministic Tool Calling (`toolUse` + `stopReason: "tool_use"`).
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/bedrock/rules",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "modelPattern": "anthropic.claude",
                    "promptContains": "weather",
                    "toolUseName": "get_weather",
                    "toolUseInput": { "city": "Seattle", "unit": "celsius" }
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/model/anthropic.claude-3-5-sonnet-20241022-v2:0/converse",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "messages": [{ "role": "user", "content": [{ "text": "What is the weather?" }] }]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let tool_resp: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(tool_resp["stopReason"], "tool_use");
    assert_eq!(
        tool_resp["output"]["message"]["content"][0]["toolUse"]["name"],
        "get_weather"
    );
    assert_eq!(
        tool_resp["output"]["message"]["content"][0]["toolUse"]["input"]["city"],
        "Seattle"
    );

    // 2. Agent Chaos: Context Window Overflow (400 ValidationException).
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/bedrock/rules",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "modelPattern": "anthropic.claude",
                    "promptContains": "huge-prompt",
                    "contextOverflow": true
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, hdrs, _) = srv
        .raw_http_with_headers(
            Method::POST,
            "/model/anthropic.claude-3-5-sonnet-20241022-v2:0/converse",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "messages": [{ "role": "user", "content": [{ "text": "huge-prompt payload" }] }]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        hdrs.get("x-amzn-errortype").and_then(|v| v.to_str().ok()),
        Some("ValidationException")
    );

    // 3. Agent Chaos: max_tokens mid-sentence truncation.
    let (st, _) = srv
        .raw_http(
            Method::POST,
            "/_rustack/bedrock/rules",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "modelPattern": "amazon.nova",
                    "responseText": "First half of answer and second half cut off",
                    "maxTokensTruncate": true
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::CREATED);

    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/model/amazon.nova-pro-v1:0/converse",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "messages": [{ "role": "user", "content": [{ "text": "summarize" }] }]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let trunc: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(trunc["stopReason"], "max_tokens");
    assert!(
        trunc["output"]["message"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .len()
            < 30
    );

    // 4. Bedrock ApplyGuardrail: intervenes on SSN PII and prompt attacks, passes clean text!
    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/guardrail/gr-prod-01/version/1/apply",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "source": "INPUT",
                    "content": [{ "text": { "text": "My SSN is 123-45-6789" } }]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let g_hit: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(g_hit["action"], "GUARDRAIL_INTERVENED");

    let (st, raw) = srv
        .raw_http(
            Method::POST,
            "/guardrail/gr-prod-01/version/1/apply",
            &[("content-type", "application/json")],
            Some(Bytes::from(
                json!({
                    "source": "INPUT",
                    "content": [{ "text": { "text": "Hello, help me write a unit test" } }]
                })
                .to_string(),
            )),
        )
        .await
        .unwrap();
    assert_eq!(st, StatusCode::OK);
    let g_ok: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(g_ok["action"], "NONE");
}
