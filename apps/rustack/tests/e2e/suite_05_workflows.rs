//! Suite 05: Step Functions (Choice/Parallel/Map, AWS SDK Optimized Integrations,
//! Catch Error Recovery, and EventBridge → Step Functions Triggering) (4 tests).

use std::time::Duration;

use aws_sdk_dynamodb::types::{
    AttributeDefinition, AttributeValue, BillingMode, KeySchemaElement, KeyType,
    ScalarAttributeType,
};
use aws_sdk_sfn::types::{ExecutionStatus, StateMachineType};
use http::StatusCode;
use serde_json::json;

use super::harness::{TestServer, uid};

const SFN_ROLE: &str = "arn:aws:iam::000000000000:role/sfn-exec";

async fn wait_sfn_done(
    sfn: &aws_sdk_sfn::Client,
    exec_arn: &str,
) -> aws_sdk_sfn::operation::describe_execution::DescribeExecutionOutput {
    for _ in 0..80 {
        let desc = sfn
            .describe_execution()
            .execution_arn(exec_arn)
            .send()
            .await
            .expect("describe_execution");
        if desc.status() != &ExecutionStatus::Running {
            return desc;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("Step Functions execution did not finish in time: {exec_arn}");
}

#[tokio::test]
async fn e2e_30_sfn_sdk_choice_parallel_map_execution_and_history() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let definition = json!({
        "StartAt": "CheckTier",
        "States": {
            "CheckTier": {
                "Type": "Choice",
                "Choices": [
                    {"Variable": "$.tier", "StringEquals": "vip", "Next": "FanOut"}
                ],
                "Default": "Standard"
            },
            "Standard": {
                "Type": "Pass",
                "Result": {"branch": "standard"},
                "End": true
            },
            "FanOut": {
                "Type": "Parallel",
                "Branches": [
                    {
                        "StartAt": "BranchA",
                        "States": {
                            "BranchA": {"Type": "Pass", "Result": "A", "End": true}
                        }
                    },
                    {
                        "StartAt": "DoubleAll",
                        "States": {
                            "DoubleAll": {
                                "Type": "Map",
                                "ItemsPath": "$.nums",
                                "ItemProcessor": {
                                    "StartAt": "Echo",
                                    "States": {
                                        "Echo": {"Type": "Pass", "End": true}
                                    }
                                },
                                "End": true
                            }
                        }
                    }
                ],
                "End": true
            }
        }
    });

    let sm = sfn
        .create_state_machine()
        .name(uid("structured"))
        .definition(definition.to_string())
        .role_arn(SFN_ROLE)
        .r#type(StateMachineType::Standard)
        .send()
        .await
        .expect("create_state_machine");

    let exec = sfn
        .start_execution()
        .state_machine_arn(sm.state_machine_arn())
        .input(json!({"tier": "vip", "nums": [10, 20, 30]}).to_string())
        .send()
        .await
        .expect("start_execution");

    let done = wait_sfn_done(&sfn, exec.execution_arn()).await;
    assert_eq!(done.status(), &ExecutionStatus::Succeeded);
    let out: serde_json::Value = serde_json::from_str(done.output().unwrap()).unwrap();
    assert_eq!(out, json!(["A", [10, 20, 30]]));

    let hist = sfn
        .get_execution_history()
        .execution_arn(exec.execution_arn())
        .send()
        .await
        .expect("get_execution_history");
    assert!(hist.events().len() >= 6);
}

#[tokio::test]
async fn e2e_31_sfn_sdk_optimized_dynamodb_and_sqs_pipeline() {
    let srv = TestServer::spawn().await;
    let ddb = srv.ddb();
    let sqs = srv.sqs();
    let sfn = srv.sfn();

    let table = uid("sfnddb");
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

    let q_url = sqs
        .create_queue()
        .queue_name(uid("sfnq"))
        .send()
        .await
        .unwrap()
        .queue_url()
        .unwrap()
        .to_owned();

    let definition = json!({
        "StartAt": "WriteOrder",
        "States": {
            "WriteOrder": {
                "Type": "Task",
                "Resource": "arn:aws:states:::dynamodb:putItem",
                "Parameters": {
                    "TableName": table,
                    "Item": {
                        "pk": {"S.$": "$.orderId"},
                        "status": {"S": "CONFIRMED"}
                    }
                },
                "ResultPath": "$.putResult",
                "Next": "ReadOrder"
            },
            "ReadOrder": {
                "Type": "Task",
                "Resource": "arn:aws:states:::dynamodb:getItem",
                "Parameters": {
                    "TableName": table,
                    "Key": {"pk": {"S.$": "$.orderId"}}
                },
                "ResultPath": "$.loaded",
                "Next": "NotifyQueue"
            },
            "NotifyQueue": {
                "Type": "Task",
                "Resource": "arn:aws:states:::sqs:sendMessage",
                "Parameters": {
                    "QueueUrl": q_url,
                    "MessageBody.$": "$.loaded.Item.status.S"
                },
                "End": true
            }
        }
    });

    let sm = sfn
        .create_state_machine()
        .name(uid("ddb-sqs-flow"))
        .definition(definition.to_string())
        .role_arn(SFN_ROLE)
        .send()
        .await
        .expect("create optimized sm");

    let exec = sfn
        .start_execution()
        .state_machine_arn(sm.state_machine_arn())
        .input(json!({"orderId": "ord-9001"}).to_string())
        .send()
        .await
        .unwrap();
    let done = wait_sfn_done(&sfn, exec.execution_arn()).await;
    assert_eq!(
        done.status(),
        &ExecutionStatus::Succeeded,
        "error={:?} cause={:?}",
        done.error(),
        done.cause()
    );

    // Verify DynamoDB row persisted AND SQS message received
    let got = ddb
        .get_item()
        .table_name(&table)
        .key("pk", AttributeValue::S("ord-9001".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(got.item().unwrap()["status"].as_s().unwrap(), "CONFIRMED");

    let msgs = sqs
        .receive_message()
        .queue_url(&q_url)
        .send()
        .await
        .unwrap();
    assert_eq!(msgs.messages().len(), 1);
    assert_eq!(msgs.messages()[0].body(), Some("CONFIRMED"));
}

#[tokio::test]
async fn e2e_32_sfn_sdk_optimized_s3_and_catch_error_recovery() {
    let srv = TestServer::spawn().await;
    let s3 = srv.s3();
    let sfn = srv.sfn();

    let bucket = uid("sfns3");
    s3.create_bucket().bucket(&bucket).send().await.unwrap();

    let definition = json!({
        "StartAt": "PutReport",
        "States": {
            "PutReport": {
                "Type": "Task",
                "Resource": "arn:aws:states:::aws-sdk:s3:putObject",
                "Parameters": {
                    "Bucket": bucket,
                    "Key": "report.txt",
                    "Body": "quarterly-ok"
                },
                "Next": "ReadMissingWithCatch"
            },
            "ReadMissingWithCatch": {
                "Type": "Task",
                "Resource": "arn:aws:states:::aws-sdk:s3:getObject",
                "Parameters": {
                    "Bucket": "nonexistent-bucket-xyz",
                    "Key": "missing.txt"
                },
                "Catch": [
                    {"ErrorEquals": ["States.ALL"], "ResultPath": "$.err", "Next": "ReadRealReport"}
                ],
                "End": true
            },
            "ReadRealReport": {
                "Type": "Task",
                "Resource": "arn:aws:states:::aws-sdk:s3:getObject",
                "Parameters": {
                    "Bucket": bucket,
                    "Key": "report.txt"
                },
                "End": true
            }
        }
    });

    let sm = sfn
        .create_state_machine()
        .name(uid("s3-catch"))
        .definition(definition.to_string())
        .role_arn(SFN_ROLE)
        .send()
        .await
        .unwrap();
    let exec = sfn
        .start_execution()
        .state_machine_arn(sm.state_machine_arn())
        .input("{}".to_owned())
        .send()
        .await
        .unwrap();

    let done = wait_sfn_done(&sfn, exec.execution_arn()).await;
    assert_eq!(done.status(), &ExecutionStatus::Succeeded);
    let out: serde_json::Value = serde_json::from_str(done.output().unwrap()).unwrap();
    assert_eq!(out["Body"], "quarterly-ok");
}

#[tokio::test]
async fn e2e_33_eventbridge_rule_triggers_stepfunctions_execution() {
    let srv = TestServer::spawn().await;
    let sfn = srv.sfn();

    let sm = sfn
        .create_state_machine()
        .name(uid("eb-target-sm"))
        .definition(
            json!({"StartAt":"Done","States":{"Done":{"Type":"Pass","End":true}}}).to_string(),
        )
        .role_arn(SFN_ROLE)
        .send()
        .await
        .unwrap();
    let sm_arn = sm.state_machine_arn().to_owned();

    let rule = uid("eb-to-sfn");
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutRule",
            &json!({ "Name": rule, "EventPattern": "{\"source\":[\"billing\"]}" }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = srv
        .json_rpc(
            "AWSEvents.PutTargets",
            &json!({ "Rule": rule, "Targets": [{"Id": "sfn1", "Arn": sm_arn}] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, out) = srv
        .json_rpc(
            "AWSEvents.PutEvents",
            &json!({
                "Entries": [{"Source": "billing", "DetailType": "InvoicePaid", "Detail": "{\"amt\":50}"}]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(out["FailedEntryCount"], 0);

    let mut found = false;
    for _ in 0..40 {
        let list = sfn
            .list_executions()
            .state_machine_arn(&sm_arn)
            .send()
            .await
            .unwrap();
        if !list.executions().is_empty() {
            let done = wait_sfn_done(&sfn, list.executions()[0].execution_arn()).await;
            assert_eq!(done.status(), &ExecutionStatus::Succeeded);
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        found,
        "EventBridge rule should trigger Step Functions execution"
    );
}
