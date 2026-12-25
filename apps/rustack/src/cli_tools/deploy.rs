//! Declarative CloudFormation / SAM / Stack YAML & JSON provisioner (`rustack deploy`).

use std::path::Path;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use http::{Method, StatusCode};

use super::http_client::http_request;

fn yaml_to_json(node: &yaml_rust2::Yaml) -> serde_json::Value {
    match node {
        yaml_rust2::Yaml::Null | yaml_rust2::Yaml::BadValue | yaml_rust2::Yaml::Alias(_) => {
            serde_json::Value::Null
        }
        yaml_rust2::Yaml::Boolean(b) => serde_json::Value::Bool(*b),
        yaml_rust2::Yaml::Integer(i) => serde_json::json!(i),
        yaml_rust2::Yaml::Real(r) => r.parse::<f64>().map_or_else(
            |_| serde_json::Value::String(r.clone()),
            |f| serde_json::json!(f),
        ),
        yaml_rust2::Yaml::String(s) => serde_json::Value::String(s.clone()),
        yaml_rust2::Yaml::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(yaml_to_json).collect())
        }
        yaml_rust2::Yaml::Hash(map) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in map {
                let key = match k {
                    yaml_rust2::Yaml::String(s) => s.clone(),
                    yaml_rust2::Yaml::Integer(i) => i.to_string(),
                    yaml_rust2::Yaml::Boolean(b) => b.to_string(),
                    other => format!("{other:?}"),
                };
                obj.insert(key, yaml_to_json(v));
            }
            serde_json::Value::Object(obj)
        }
    }
}

pub(super) fn parse_template_to_json(raw: &str) -> Result<serde_json::Value> {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
        return Ok(val);
    }
    let docs = yaml_rust2::YamlLoader::load_from_str(raw)
        .context("failed to parse template as JSON or YAML")?;
    let doc = docs
        .first()
        .ok_or_else(|| anyhow::anyhow!("empty YAML template"))?;
    Ok(yaml_to_json(doc))
}

#[allow(clippy::too_many_lines)]
pub(super) async fn run_deploy(
    template_path: &Path,
    endpoint: &str,
    snapshot: Option<&str>,
    admin_token: Option<&str>,
) -> Result<()> {
    let raw = tokio::fs::read_to_string(template_path)
        .await
        .with_context(|| format!("read template {}", template_path.display()))?;
    let doc = parse_template_to_json(&raw)?;
    let resources = doc
        .get("Resources")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("template missing top-level `Resources` map"))?;

    let mut deployed = Vec::new();
    let mut skipped = Vec::new();
    let mut failures = Vec::new();

    // Provision core storage/messaging primitives first so rules/subscriptions can reference them.
    let mut ordered: Vec<(&String, &serde_json::Value)> = resources.iter().collect();
    ordered.sort_by_key(
        |(_, res)| match res.get("Type").and_then(serde_json::Value::as_str) {
            Some(
                "AWS::S3::Bucket"
                | "AWS::DynamoDB::Table"
                | "AWS::SQS::Queue"
                | "AWS::SNS::Topic"
                | "AWS::Kinesis::Stream"
                | "AWS::Cognito::UserPool",
            ) => 0u8,
            Some(
                "AWS::SSM::Parameter"
                | "AWS::SecretsManager::Secret"
                | "AWS::Cognito::UserPoolClient",
            ) => 1u8,
            _ => 2u8,
        },
    );

    for (logical_id, res) in ordered {
        let Some(res_type) = res.get("Type").and_then(serde_json::Value::as_str) else {
            skipped.push(serde_json::json!({"logicalId": logical_id, "reason": "missing Type"}));
            continue;
        };
        let props = res
            .get("Properties")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));

        let result: Result<serde_json::Value> = match res_type {
            "AWS::DynamoDB::Table" => {
                let mut payload = props.clone();
                if payload.get("TableName").is_none()
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("TableName".to_owned(), serde_json::json!(logical_id));
                }
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "DynamoDB_20120810.CreateTable"),
                        ("content-type", "application/x-amz-json-1.0"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success()
                    || String::from_utf8_lossy(&resp).contains("ResourceInUseException")
                {
                    Ok(serde_json::json!({"tableName": payload["TableName"]}))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::S3::Bucket" => {
                let bucket = props
                    .get("BucketName")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(logical_id.as_str())
                    .to_ascii_lowercase();
                let (st, resp) =
                    http_request(endpoint, Method::PUT, &format!("/{bucket}"), &[], None).await?;
                if st.is_success() || st == StatusCode::CONFLICT {
                    Ok(serde_json::json!({"bucket": bucket}))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::SQS::Queue" => {
                let queue_name = props
                    .get("QueueName")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(logical_id.as_str());
                let payload = serde_json::json!({ "QueueName": queue_name });
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "AmazonSQS.CreateQueue"),
                        ("content-type", "application/x-amz-json-1.0"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::from_slice(&resp)
                        .unwrap_or_else(|_| serde_json::json!({"queueName": queue_name})))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::SNS::Topic" => {
                let topic_name = props
                    .get("TopicName")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(logical_id.as_str());
                let form = format!("Action=CreateTopic&Name={topic_name}&Version=2010-03-31");
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("content-type", "application/x-www-form-urlencoded"),
                        (
                            "authorization",
                            "AWS4-HMAC-SHA256 \
                             Credential=test/20260101/us-east-1/sns/aws4_request, \
                             SignedHeaders=host, Signature=00",
                        ),
                    ],
                    Some(Bytes::from(form)),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::json!({"topicName": topic_name}))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::Events::Rule" => {
                let mut payload = props.clone();
                if payload.get("Name").is_none()
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("Name".to_owned(), serde_json::json!(logical_id));
                }
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "AWSEvents.PutRule"),
                        ("content-type", "application/x-amz-json-1.1"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    if let Some(targets) =
                        props.get("Targets").and_then(serde_json::Value::as_array)
                        && !targets.is_empty()
                    {
                        let pt = serde_json::json!({
                            "Rule": payload["Name"],
                            "Targets": targets,
                        });
                        let _ = http_request(
                            endpoint,
                            Method::POST,
                            "/",
                            &[
                                ("x-amz-target", "AWSEvents.PutTargets"),
                                ("content-type", "application/x-amz-json-1.1"),
                            ],
                            Some(Bytes::from(pt.to_string())),
                        )
                        .await;
                    }
                    Ok(serde_json::from_slice(&resp)
                        .unwrap_or_else(|_| serde_json::json!({"rule": payload["Name"]})))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::Cognito::UserPool" => {
                let pool_name = props
                    .get("UserPoolName")
                    .or_else(|| props.get("PoolName"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(logical_id.as_str());
                let payload = serde_json::json!({ "PoolName": pool_name });
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        (
                            "x-amz-target",
                            "AWSCognitoIdentityProviderService.CreateUserPool",
                        ),
                        ("content-type", "application/x-amz-json-1.1"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::from_slice(&resp)
                        .unwrap_or_else(|_| serde_json::json!({"poolName": pool_name})))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::SSM::Parameter" => {
                let mut payload = props.clone();
                if payload.get("Overwrite").is_none()
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("Overwrite".to_owned(), serde_json::json!(true));
                }
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "AmazonSSM.PutParameter"),
                        ("content-type", "application/x-amz-json-1.1"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::json!({"name": payload["Name"]}))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::SecretsManager::Secret" => {
                let mut payload = props.clone();
                if payload.get("Name").is_none()
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert("Name".to_owned(), serde_json::json!(logical_id));
                }
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "secretsmanager.CreateSecret"),
                        ("content-type", "application/x-amz-json-1.1"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::from_slice(&resp)
                        .unwrap_or_else(|_| serde_json::json!({"name": payload["Name"]})))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            "AWS::Kinesis::Stream" => {
                let stream_name = props
                    .get("Name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(logical_id.as_str());
                let shards = props
                    .get("ShardCount")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1);
                let payload =
                    serde_json::json!({ "StreamName": stream_name, "ShardCount": shards });
                let (st, resp) = http_request(
                    endpoint,
                    Method::POST,
                    "/",
                    &[
                        ("x-amz-target", "Kinesis_20131202.CreateStream"),
                        ("content-type", "application/x-amz-json-1.1"),
                    ],
                    Some(Bytes::from(payload.to_string())),
                )
                .await?;
                if st.is_success() {
                    Ok(serde_json::json!({"streamName": stream_name, "shardCount": shards}))
                } else {
                    bail!("HTTP {} {}", st.as_u16(), String::from_utf8_lossy(&resp))
                }
            }
            _ => {
                skipped.push(serde_json::json!({"logicalId": logical_id, "type": res_type}));
                continue;
            }
        };

        match result {
            Ok(out) => deployed.push(serde_json::json!({
                "logicalId": logical_id,
                "type": res_type,
                "output": out,
            })),
            Err(err) => failures.push(serde_json::json!({
                "logicalId": logical_id,
                "type": res_type,
                "error": err.to_string(),
            })),
        }
    }

    let mut snapshot_saved = None;
    if failures.is_empty()
        && let Some(snap_name) = snapshot
    {
        let mut hdrs: Vec<(&str, &str)> = Vec::new();
        let bearer;
        if let Some(tok) = admin_token {
            bearer = format!("Bearer {tok}");
            hdrs.push(("authorization", &bearer));
        }
        let (st, resp) = http_request(
            endpoint,
            Method::POST,
            &format!("/_rustack/snapshots/hot/{snap_name}/take"),
            &hdrs,
            None,
        )
        .await?;
        if !st.is_success() {
            bail!(
                "deploy succeeded but snapshot '{snap_name}' failed: HTTP {} {}",
                st.as_u16(),
                String::from_utf8_lossy(&resp)
            );
        }
        snapshot_saved = Some(snap_name.to_owned());
    }

    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "template": template_path.display().to_string(),
            "endpoint": endpoint,
            "deployed": deployed,
            "skipped": skipped,
            "failures": failures,
            "snapshot": snapshot_saved,
        }))?
    );
    if !failures.is_empty() {
        bail!("{} resource(s) failed to deploy", failures.len());
    }
    Ok(())
}
