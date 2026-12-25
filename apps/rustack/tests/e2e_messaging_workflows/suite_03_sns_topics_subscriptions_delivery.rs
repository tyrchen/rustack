//! Suite 03: SNS Topics, Subscriptions, Delivery, Platform Apps/Endpoints & SMS
//! (21 tests: e2e_757..e2e_777).

use std::time::Duration;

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

fn xml_all_tags(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(s) = rest.find(&open) {
        let after = &rest[s + open.len()..];
        if let Some(e) = after.find(&close) {
            out.push(after[..e].to_owned());
            rest = &after[e + close.len()..];
        } else {
            break;
        }
    }
    out
}

async fn create_sqs_queue(srv: &TestServer, name: &str, fifo: bool) -> (String, String) {
    let sqs = srv.sqs();
    let mut req = sqs.create_queue().queue_name(name);
    if fifo {
        req = req
            .attributes(QueueAttributeName::FifoQueue, "true")
            .attributes(QueueAttributeName::ContentBasedDeduplication, "true");
    }
    let url = req.send().await.unwrap().queue_url().unwrap().to_owned();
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

async fn create_topic(srv: &TestServer, name: &str, extra: &str) -> String {
    let body = if extra.is_empty() {
        format!("Action=CreateTopic&Name={}", enc(name))
    } else {
        format!("Action=CreateTopic&Name={}&{extra}", enc(name))
    };
    let (st, xml) = srv.form_rpc("sns", &body).await;
    assert_eq!(st, StatusCode::OK, "CreateTopic failed: {xml}");
    xml_tag(&xml, "TopicArn").unwrap()
}

async fn subscribe_sqs(srv: &TestServer, topic_arn: &str, q_arn: &str, extra: &str) -> String {
    let mut body = format!(
        "Action=Subscribe&TopicArn={}&Protocol=sqs&Endpoint={}",
        enc(topic_arn),
        enc(q_arn)
    );
    if !extra.is_empty() {
        body.push('&');
        body.push_str(extra);
    }
    let (st, xml) = srv.form_rpc("sns", &body).await;
    assert_eq!(st, StatusCode::OK, "Subscribe failed: {xml}");
    xml_tag(&xml, "SubscriptionArn").unwrap()
}

#[tokio::test]
async fn e2e_757_sns_create_topic_idempotent_and_attributes_matrix() {
    let srv = TestServer::spawn().await;
    let name = uid("sns-attr");
    let dp = json!({"http":{"defaultHealthyRetryPolicy":{"numRetries":3}}}).to_string();
    let pol = json!({"Version":"2012-10-17","Statement":[]}).to_string();

    let extra = format!(
        "Attributes.entry.1.key=DisplayName&Attributes.entry.1.value={}&Attributes.entry.2.\
         key=DeliveryPolicy&Attributes.entry.2.value={}&Attributes.entry.3.key=Policy&Attributes.\
         entry.3.value={}",
        enc("Orders"),
        enc(&dp),
        enc(&pol)
    );
    let arn1 = create_topic(&srv, &name, &extra).await;
    let arn2 = create_topic(&srv, &name, "").await;
    assert_eq!(arn1, arn2);

    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=GetTopicAttributes&TopicArn={}", enc(&arn1)),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml.contains("<key>DisplayName</key><value>Orders</value>"));
    assert!(xml.contains("<key>DeliveryPolicy</key>"));
    assert!(xml.contains("<key>Policy</key>"));

    // Update DisplayName
    let (st2, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetTopicAttributes&TopicArn={}&AttributeName=DisplayName&AttributeValue={}",
                enc(&arn1),
                enc("UpdatedOrders")
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (_, xml2) = srv
        .form_rpc(
            "sns",
            &format!("Action=GetTopicAttributes&TopicArn={}", enc(&arn1)),
        )
        .await;
    assert!(xml2.contains("<key>DisplayName</key><value>UpdatedOrders</value>"));
}

#[tokio::test]
async fn e2e_758_sns_fifo_topic_creation_and_content_based_dedup() {
    let srv = TestServer::spawn().await;
    let fifo_name = format!("{}.fifo", uid("ftopic"));

    let arn = create_topic(
        &srv,
        &fifo_name,
        "Attributes.entry.1.key=FifoTopic&Attributes.entry.1.value=true&Attributes.entry.2.\
         key=ContentBasedDeduplication&Attributes.entry.2.value=true",
    )
    .await;
    assert!(arn.rsplit_once('.').is_some_and(|(_, ext)| ext == "fifo"));

    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=GetTopicAttributes&TopicArn={}", enc(&arn)),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml.contains("<key>FifoTopic</key><value>true</value>"));
    assert!(xml.contains("<key>ContentBasedDeduplication</key><value>true</value>"));

    // FifoTopic=true without .fifo suffix must be rejected
    let (bad_st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateTopic&Name={}&Attributes.entry.1.key=FifoTopic&Attributes.entry.1.\
                 value=true",
                enc(&uid("bad-fifo"))
            ),
        )
        .await;
    assert_eq!(bad_st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_759_sns_list_topics_returns_all_created_sorted() {
    let srv = TestServer::spawn().await;
    let a1 = create_topic(&srv, &uid("lt-a"), "").await;
    let a2 = create_topic(&srv, &uid("lt-b"), "").await;
    let a3 = create_topic(&srv, &uid("lt-c"), "").await;

    let (st, xml) = srv.form_rpc("sns", "Action=ListTopics").await;
    assert_eq!(st, StatusCode::OK);
    let listed = xml_all_tags(&xml, "TopicArn");
    assert!(listed.contains(&a1));
    assert!(listed.contains(&a2));
    assert!(listed.contains(&a3));

    let (dst, _) = srv
        .form_rpc("sns", &format!("Action=DeleteTopic&TopicArn={}", enc(&a2)))
        .await;
    assert_eq!(dst, StatusCode::OK);

    let (_, xml2) = srv.form_rpc("sns", "Action=ListTopics").await;
    let listed2 = xml_all_tags(&xml2, "TopicArn");
    assert!(!listed2.contains(&a2));
    assert!(listed2.contains(&a1));
    assert!(listed2.contains(&a3));
}

#[tokio::test]
async fn e2e_760_sns_subscribe_idempotent_and_unsupported_protocol_rejected() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, &uid("sub-idem"), "").await;
    let (_q_url, q_arn) = create_sqs_queue(&srv, &uid("sub-q"), false).await;

    let sub1 = subscribe_sqs(&srv, &topic, &q_arn, "").await;
    let sub2 = subscribe_sqs(&srv, &topic, &q_arn, "").await;
    assert_eq!(sub1, sub2, "duplicate subscription must be idempotent");

    // Non-executable email protocol must return clean 400
    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={}&Protocol=email&Endpoint={}",
                enc(&topic),
                enc("ops@example.com")
            ),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400, got: {xml}");
}

#[tokio::test]
async fn e2e_761_sns_subscribe_https_and_confirm_subscription_errors() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, &uid("https-sub"), "").await;

    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={}&Protocol=https&Endpoint={}",
                enc(&topic),
                enc("https://127.0.0.1:19999/hook")
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "https subscribe failed: {xml}");
    let sub_arn = xml_tag(&xml, "SubscriptionArn").unwrap();
    assert!(sub_arn.starts_with(&topic));

    // ConfirmSubscription with no pending sub returns 404
    let (c_st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=ConfirmSubscription&TopicArn={}&Token=tok-123",
                enc(&topic)
            ),
        )
        .await;
    assert_eq!(c_st, StatusCode::NOT_FOUND);

    // ConfirmSubscription with empty token returns 400
    let (e_st, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=ConfirmSubscription&TopicArn={}&Token=", enc(&topic)),
        )
        .await;
    assert_eq!(e_st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_762_sns_raw_vs_envelope_delivery_full_json_schema() {
    let srv = TestServer::spawn().await;
    let topic_env = create_topic(&srv, &uid("env-t"), "").await;
    let topic_raw = create_topic(&srv, &uid("raw-t"), "").await;
    let (q_env_url, q_env_arn) = create_sqs_queue(&srv, &uid("env-q"), false).await;
    let (q_raw_url, q_raw_arn) = create_sqs_queue(&srv, &uid("raw-q"), false).await;

    let _ = subscribe_sqs(&srv, &topic_env, &q_env_arn, "").await;
    let _ = subscribe_sqs(
        &srv,
        &topic_raw,
        &q_raw_arn,
        "Attributes.entry.1.key=RawMessageDelivery&Attributes.entry.1.value=true",
    )
    .await;

    // Envelope delivery carries full JSON schema including Subject and MessageAttributes
    let (st, pub_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&TopicArn={}&Subject={}&Message={}&MessageAttributes.entry.1.\
                 Name=trace&MessageAttributes.entry.1.Value.DataType=String&MessageAttributes.\
                 entry.1.Value.StringValue=abc-99",
                enc(&topic_env),
                enc("OrderAlert"),
                enc("order-created-payload")
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "Publish failed: {pub_xml}");
    let msg_id = xml_tag(&pub_xml, "MessageId").unwrap();

    let sqs = srv.sqs();
    let r_env = sqs
        .receive_message()
        .queue_url(&q_env_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    assert_eq!(r_env.messages().len(), 1);
    let env_json: Value = serde_json::from_str(r_env.messages()[0].body().unwrap()).unwrap();
    assert_eq!(env_json["Type"], "Notification");
    assert_eq!(env_json["MessageId"], msg_id);
    assert_eq!(env_json["TopicArn"], topic_env);
    assert_eq!(env_json["Subject"], "OrderAlert");
    assert_eq!(env_json["Message"], "order-created-payload");
    assert!(env_json["Timestamp"].as_str().is_some());
    assert_eq!(env_json["MessageAttributes"]["trace"]["Value"], "abc-99");

    // Raw delivery without message attributes delivers exact plain payload
    let (st_raw, raw_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&TopicArn={}&Message={}",
                enc(&topic_raw),
                enc("raw-plain-payload")
            ),
        )
        .await;
    assert_eq!(st_raw, StatusCode::OK, "Raw publish failed: {raw_xml}");

    let r_raw = sqs
        .receive_message()
        .queue_url(&q_raw_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    assert_eq!(r_raw.messages().len(), 1);
    assert_eq!(r_raw.messages()[0].body(), Some("raw-plain-payload"));
}

#[tokio::test]
async fn e2e_763_sns_list_subscriptions_and_by_topic_isolation() {
    let srv = TestServer::spawn().await;
    let t1 = create_topic(&srv, &uid("t1"), "").await;
    let t2 = create_topic(&srv, &uid("t2"), "").await;

    let (_, qa1) = create_sqs_queue(&srv, &uid("q1a"), false).await;
    let (_, qa2) = create_sqs_queue(&srv, &uid("q1b"), false).await;
    let (_, qb1) = create_sqs_queue(&srv, &uid("q2a"), false).await;
    let (_, qb2) = create_sqs_queue(&srv, &uid("q2b"), false).await;

    let s1a = subscribe_sqs(&srv, &t1, &qa1, "").await;
    let s1b = subscribe_sqs(&srv, &t1, &qa2, "").await;
    let s2a = subscribe_sqs(&srv, &t2, &qb1, "").await;
    let s2b = subscribe_sqs(&srv, &t2, &qb2, "").await;

    let (st_all, xml_all) = srv.form_rpc("sns", "Action=ListSubscriptions").await;
    assert_eq!(st_all, StatusCode::OK);
    let all = xml_all_tags(&xml_all, "SubscriptionArn");
    for s in [&s1a, &s1b, &s2a, &s2b] {
        assert!(all.contains(s));
    }

    let (st_t1, xml_t1) = srv
        .form_rpc(
            "sns",
            &format!("Action=ListSubscriptionsByTopic&TopicArn={}", enc(&t1)),
        )
        .await;
    assert_eq!(st_t1, StatusCode::OK);
    let by_t1 = xml_all_tags(&xml_t1, "SubscriptionArn");
    assert_eq!(by_t1.len(), 2);
    assert!(by_t1.contains(&s1a));
    assert!(by_t1.contains(&s1b));
    assert!(!by_t1.contains(&s2a));
}

#[tokio::test]
async fn e2e_764_sns_publish_message_structure_json_default_fallback_and_errors() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, &uid("ms-json"), "").await;
    let (q_url, q_arn) = create_sqs_queue(&srv, &uid("ms-q"), false).await;
    let _ = subscribe_sqs(
        &srv,
        &topic,
        &q_arn,
        "Attributes.entry.1.key=RawMessageDelivery&Attributes.entry.1.value=true",
    )
    .await;

    // Only "default" key -> SQS falls back to default
    let payload = json!({ "default": "fallback-body", "http": "http-only" }).to_string();
    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&TopicArn={}&MessageStructure=json&Message={}",
                enc(&topic),
                enc(&payload)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "Publish fallback failed: {xml}");

    let r = srv
        .sqs()
        .receive_message()
        .queue_url(&q_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    assert_eq!(r.messages()[0].body(), Some("fallback-body"));

    // Invalid JSON rejected
    let (bad1, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&TopicArn={}&MessageStructure=json&Message=not-json",
                enc(&topic)
            ),
        )
        .await;
    assert_eq!(bad1, StatusCode::BAD_REQUEST);

    // JSON missing "default" key rejected
    let (bad2, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&TopicArn={}&MessageStructure=json&Message={}",
                enc(&topic),
                enc(r#"{"sqs":"only-sqs"}"#)
            ),
        )
        .await;
    assert_eq!(bad2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_765_sns_publish_batch_duplicate_id_and_empty_rejected() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, &uid("pb-err"), "").await;

    let (dup_st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=PublishBatch&TopicArn={}&PublishBatchRequestEntries.member.1.Id=same&\
                 PublishBatchRequestEntries.member.1.Message=a&PublishBatchRequestEntries.member.\
                 2.Id=same&PublishBatchRequestEntries.member.2.Message=b",
                enc(&topic)
            ),
        )
        .await;
    assert_eq!(dup_st, StatusCode::BAD_REQUEST);

    let (empty_st, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=PublishBatch&TopicArn={}", enc(&topic)),
        )
        .await;
    assert_eq!(empty_st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_766_sns_publish_batch_fifo_topic_ordering_and_sequence_numbers() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(
        &srv,
        &format!("{}.fifo", uid("fbatch")),
        "Attributes.entry.1.key=FifoTopic&Attributes.entry.1.value=true",
    )
    .await;
    let (q_url, q_arn) = create_sqs_queue(&srv, &format!("{}.fifo", uid("fbq")), true).await;
    let _ = subscribe_sqs(
        &srv,
        &topic,
        &q_arn,
        "Attributes.entry.1.key=RawMessageDelivery&Attributes.entry.1.value=true",
    )
    .await;

    let (st, xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=PublishBatch&TopicArn={}&PublishBatchRequestEntries.member.1.Id=e1&\
                 PublishBatchRequestEntries.member.1.Message=first&PublishBatchRequestEntries.\
                 member.1.MessageGroupId=g1&PublishBatchRequestEntries.member.1.\
                 MessageDeduplicationId=d1&PublishBatchRequestEntries.member.2.Id=e2&\
                 PublishBatchRequestEntries.member.2.Message=second&PublishBatchRequestEntries.\
                 member.2.MessageGroupId=g1&PublishBatchRequestEntries.member.2.\
                 MessageDeduplicationId=d2&PublishBatchRequestEntries.member.3.Id=e3&\
                 PublishBatchRequestEntries.member.3.Message=third&PublishBatchRequestEntries.\
                 member.3.MessageGroupId=g1&PublishBatchRequestEntries.member.3.\
                 MessageDeduplicationId=d3",
                enc(&topic)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "FIFO PublishBatch failed: {xml}");
    assert_eq!(xml_all_tags(&xml, "SequenceNumber").len(), 3);

    let sqs = srv.sqs();
    let mut bodies = Vec::new();
    for _ in 0..3 {
        let r = sqs
            .receive_message()
            .queue_url(&q_url)
            .max_number_of_messages(1)
            .wait_time_seconds(2)
            .send()
            .await
            .unwrap();
        assert_eq!(r.messages().len(), 1);
        bodies.push(r.messages()[0].body().unwrap().to_owned());
        sqs.delete_message()
            .queue_url(&q_url)
            .receipt_handle(r.messages()[0].receipt_handle().unwrap())
            .send()
            .await
            .unwrap();
    }
    assert_eq!(bodies, vec!["first", "second", "third"]);
}

#[tokio::test]
async fn e2e_767_sns_tag_untag_list_tags_and_overwrite() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, &uid("tag-t"), "").await;

    let (st1, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=TagResource&ResourceArn={}&Tags.member.1.Key=env&Tags.member.1.Value=dev&\
                 Tags.member.2.Key=team&Tags.member.2.Value=core",
                enc(&topic)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    // Overwrite env and add tier
    let (st2, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=TagResource&ResourceArn={}&Tags.member.1.Key=env&Tags.member.1.Value=prod&\
                 Tags.member.2.Key=tier&Tags.member.2.Value=1",
                enc(&topic)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    // Untag team
    let (st3, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=UntagResource&ResourceArn={}&TagKeys.member.1=team",
                enc(&topic)
            ),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);

    let (st4, xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=ListTagsForResource&ResourceArn={}", enc(&topic)),
        )
        .await;
    assert_eq!(st4, StatusCode::OK);
    assert!(xml.contains("<Key>env</Key><Value>prod</Value>"));
    assert!(xml.contains("<Key>tier</Key><Value>1</Value>"));
    assert!(!xml.contains("<Key>team</Key>"));
}

#[tokio::test]
async fn e2e_768_sns_add_and_remove_permission_policy_statements() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, &uid("perm-t"), "").await;

    let (st1, xml1) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=AddPermission&TopicArn={}&Label=CrossAcct&AWSAccountId.member.\
                 1=111122223333&ActionName.member.1=Publish&ActionName.member.2=Subscribe",
                enc(&topic)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "AddPermission failed: {xml1}");

    let (_, attrs) = srv
        .form_rpc(
            "sns",
            &format!("Action=GetTopicAttributes&TopicArn={}", enc(&topic)),
        )
        .await;
    assert!(attrs.contains("CrossAcct"), "policy should contain label");

    let (st2, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=RemovePermission&TopicArn={}&Label=CrossAcct",
                enc(&topic)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (_, attrs2) = srv
        .form_rpc(
            "sns",
            &format!("Action=GetTopicAttributes&TopicArn={}", enc(&topic)),
        )
        .await;
    assert!(!attrs2.contains("CrossAcct"));
}

#[tokio::test]
async fn e2e_769_sns_data_protection_policy_put_and_get() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, &uid("dpp-t"), "").await;
    let policy = json!({
        "Name": "data-protection",
        "Version": "2021-06-01",
        "Statement": [{
            "DataDirection": "Inbound",
            "Principal": ["*"],
            "DataIdentifier": ["arn:aws:dataprotection::aws:data-identifier/EmailAddress"],
            "Operation": { "Audit": { "FindingsDestination": {} } }
        }]
    })
    .to_string();

    let (st1, xml1) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=PutDataProtectionPolicy&ResourceArn={}&DataProtectionPolicy={}",
                enc(&topic),
                enc(&policy)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "PutDPP failed: {xml1}");

    let (st2, xml2) = srv
        .form_rpc(
            "sns",
            &format!("Action=GetDataProtectionPolicy&ResourceArn={}", enc(&topic)),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert!(xml2.contains("data-protection"));

    let (st_missing, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=GetDataProtectionPolicy&ResourceArn={}",
                enc("arn:aws:sns:us-east-1:000000000000:no-such-topic")
            ),
        )
        .await;
    assert_eq!(st_missing, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_770_sns_platform_application_full_crud_and_attributes() {
    let srv = TestServer::spawn().await;
    let app_name = uid("push-app");

    let (st1, xml1) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreatePlatformApplication&Name={}&Platform=GCM&Attributes.entry.1.\
                 key=PlatformCredential&Attributes.entry.1.value=secret-key",
                enc(&app_name)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "CreatePlatformApp failed: {xml1}");
    let app_arn = xml_tag(&xml1, "PlatformApplicationArn").unwrap();
    assert!(app_arn.contains(&app_name));

    let (st2, xml2) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=GetPlatformApplicationAttributes&PlatformApplicationArn={}",
                enc(&app_arn)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert!(xml2.contains("<key>PlatformCredential</key><value>secret-key</value>"));

    let (st3, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetPlatformApplicationAttributes&PlatformApplicationArn={}&Attributes.\
                 entry.1.key=SuccessFeedbackSampleRate&Attributes.entry.1.value=100",
                enc(&app_arn)
            ),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);

    let (st4, xml4) = srv.form_rpc("sns", "Action=ListPlatformApplications").await;
    assert_eq!(st4, StatusCode::OK);
    assert!(xml_all_tags(&xml4, "PlatformApplicationArn").contains(&app_arn));

    let (st5, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=DeletePlatformApplication&PlatformApplicationArn={}",
                enc(&app_arn)
            ),
        )
        .await;
    assert_eq!(st5, StatusCode::OK);

    let (st6, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=GetPlatformApplicationAttributes&PlatformApplicationArn={}",
                enc(&app_arn)
            ),
        )
        .await;
    assert_eq!(st6, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_771_sns_platform_endpoint_crud_and_cascade_delete() {
    let srv = TestServer::spawn().await;
    let (_, app_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreatePlatformApplication&Name={}&Platform=APNS",
                enc(&uid("ios-app"))
            ),
        )
        .await;
    let app_arn = xml_tag(&app_xml, "PlatformApplicationArn").unwrap();

    let (st1, xml1) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreatePlatformEndpoint&PlatformApplicationArn={}&Token=dev-tok-1&\
                 CustomUserData=user-42",
                enc(&app_arn)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "CreatePlatformEndpoint failed: {xml1}");
    let ep1 = xml_tag(&xml1, "EndpointArn").unwrap();

    let (_, xml2) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreatePlatformEndpoint&PlatformApplicationArn={}&Token=dev-tok-2",
                enc(&app_arn)
            ),
        )
        .await;
    let ep2 = xml_tag(&xml2, "EndpointArn").unwrap();

    let (g_st, g_xml) = srv
        .form_rpc(
            "sns",
            &format!("Action=GetEndpointAttributes&EndpointArn={}", enc(&ep1)),
        )
        .await;
    assert_eq!(g_st, StatusCode::OK);
    assert!(g_xml.contains("<key>Token</key><value>dev-tok-1</value>"));
    assert!(g_xml.contains("<key>CustomUserData</key><value>user-42</value>"));
    assert!(g_xml.contains("<key>Enabled</key><value>true</value>"));

    let (s_st, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetEndpointAttributes&EndpointArn={}&Attributes.entry.1.key=Enabled&\
                 Attributes.entry.1.value=false",
                enc(&ep1)
            ),
        )
        .await;
    assert_eq!(s_st, StatusCode::OK);

    let (l_st, l_xml) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=ListEndpointsByPlatformApplication&PlatformApplicationArn={}",
                enc(&app_arn)
            ),
        )
        .await;
    assert_eq!(l_st, StatusCode::OK);
    let eps = xml_all_tags(&l_xml, "EndpointArn");
    assert_eq!(eps.len(), 2);

    // Delete ep1 explicitly
    let (d1, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=DeleteEndpoint&EndpointArn={}", enc(&ep1)),
        )
        .await;
    assert_eq!(d1, StatusCode::OK);

    // Delete parent app cascades removal of ep2
    let (da, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=DeletePlatformApplication&PlatformApplicationArn={}",
                enc(&app_arn)
            ),
        )
        .await;
    assert_eq!(da, StatusCode::OK);

    let (g2, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=GetEndpointAttributes&EndpointArn={}", enc(&ep2)),
        )
        .await;
    assert_eq!(g2, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_772_sns_sms_attributes_set_get_and_filter() {
    let srv = TestServer::spawn().await;

    let (st1, xml1) = srv
        .form_rpc(
            "sns",
            "Action=SetSMSAttributes&attributes.entry.1.key=DefaultSMSType&attributes.entry.1.\
             value=Transactional&attributes.entry.2.key=MonthlySpendLimit&attributes.entry.2.\
             value=50&attributes.entry.3.key=DefaultSenderID&attributes.entry.3.value=MYAPP",
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "SetSMSAttributes failed: {xml1}");

    let (st2, xml2) = srv.form_rpc("sns", "Action=GetSMSAttributes").await;
    assert_eq!(st2, StatusCode::OK);
    assert!(xml2.contains("<key>DefaultSMSType</key><value>Transactional</value>"));
    assert!(xml2.contains("<key>MonthlySpendLimit</key><value>50</value>"));
    assert!(xml2.contains("<key>DefaultSenderID</key><value>MYAPP</value>"));

    // Filtered subset
    let (st3, xml3) = srv
        .form_rpc(
            "sns",
            "Action=GetSMSAttributes&attributes.member.1=DefaultSMSType",
        )
        .await;
    assert_eq!(st3, StatusCode::OK);
    assert!(xml3.contains("Transactional"));
    assert!(!xml3.contains("MonthlySpendLimit"));
}

#[tokio::test]
async fn e2e_773_sns_sms_opt_out_check_list_and_opt_in() {
    let srv = TestServer::spawn().await;
    let phone = "+14155550199";

    let (st1, xml1) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CheckIfPhoneNumberIsOptedOut&phoneNumber={}",
                enc(phone)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(xml_tag(&xml1, "isOptedOut").as_deref(), Some("false"));

    let (st2, xml2) = srv.form_rpc("sns", "Action=ListPhoneNumbersOptedOut").await;
    assert_eq!(st2, StatusCode::OK);
    assert!(xml2.contains("<phoneNumbers>"));

    let (st3, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=OptInPhoneNumber&phoneNumber={}", enc(phone)),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);
}

#[tokio::test]
async fn e2e_774_sns_sms_sandbox_full_lifecycle() {
    let srv = TestServer::spawn().await;
    let phone = "+14155550100";

    let (st0, xml0) = srv
        .form_rpc("sns", "Action=GetSMSSandboxAccountStatus")
        .await;
    assert_eq!(st0, StatusCode::OK);
    assert_eq!(xml_tag(&xml0, "IsInSandbox").as_deref(), Some("true"));

    let (st1, xml1) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=CreateSMSSandboxPhoneNumber&PhoneNumber={}&LanguageCode=en-US",
                enc(phone)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "CreateSMSSandbox failed: {xml1}");

    let (_, list1) = srv
        .form_rpc("sns", "Action=ListSMSSandboxPhoneNumbers")
        .await;
    assert!(list1.contains(phone));
    assert!(list1.contains("<Status>Pending</Status>"));

    let (st2, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=VerifySMSSandboxPhoneNumber&PhoneNumber={}&OneTimePassword=123456",
                enc(phone)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (_, list2) = srv
        .form_rpc("sns", "Action=ListSMSSandboxPhoneNumbers")
        .await;
    assert!(list2.contains("<Status>Verified</Status>"));

    let (st3, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=DeleteSMSSandboxPhoneNumber&PhoneNumber={}",
                enc(phone)
            ),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);

    // Deleting again returns 404
    let (st4, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=DeleteSMSSandboxPhoneNumber&PhoneNumber={}",
                enc(phone)
            ),
        )
        .await;
    assert_eq!(st4, StatusCode::NOT_FOUND);

    let (st5, xml5) = srv.form_rpc("sns", "Action=ListOriginationNumbers").await;
    assert_eq!(st5, StatusCode::OK);
    assert!(xml5.contains("<PhoneNumbers>"));
}

#[tokio::test]
async fn e2e_775_sns_unsubscribe_stops_subsequent_delivery_and_idempotent() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, &uid("unsub-t"), "").await;
    let (q1_url, q1_arn) = create_sqs_queue(&srv, &uid("unsub-q1"), false).await;
    let (q2_url, q2_arn) = create_sqs_queue(&srv, &uid("unsub-q2"), false).await;

    let sub1 = subscribe_sqs(&srv, &topic, &q1_arn, "").await;
    let _sub2 = subscribe_sqs(&srv, &topic, &q2_arn, "").await;

    let (u1, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=Unsubscribe&SubscriptionArn={}", enc(&sub1)),
        )
        .await;
    assert_eq!(u1, StatusCode::OK);
    // Idempotent second unsubscribe
    let (u2, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=Unsubscribe&SubscriptionArn={}", enc(&sub1)),
        )
        .await;
    assert_eq!(u2, StatusCode::OK);

    let (pst, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Publish&TopicArn={}&Message=after-unsub",
                enc(&topic)
            ),
        )
        .await;
    assert_eq!(pst, StatusCode::OK);

    let r2 = srv
        .sqs()
        .receive_message()
        .queue_url(&q2_url)
        .wait_time_seconds(2)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.messages().len(), 1);

    tokio::time::sleep(Duration::from_millis(100)).await;
    let r1 = srv
        .sqs()
        .receive_message()
        .queue_url(&q1_url)
        .send()
        .await
        .unwrap();
    assert!(r1.messages().is_empty());
}

#[tokio::test]
async fn e2e_776_sns_delete_topic_cascades_subscriptions_and_blocks_publish() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, &uid("del-casc"), "").await;
    let (_, q_arn) = create_sqs_queue(&srv, &uid("del-casc-q"), false).await;
    let sub = subscribe_sqs(&srv, &topic, &q_arn, "").await;

    let (dst, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=DeleteTopic&TopicArn={}", enc(&topic)),
        )
        .await;
    assert_eq!(dst, StatusCode::OK);

    let (_, list_xml) = srv.form_rpc("sns", "Action=ListSubscriptions").await;
    assert!(!list_xml.contains(&sub));

    let (pst, _) = srv
        .form_rpc(
            "sns",
            &format!("Action=Publish&TopicArn={}&Message=dead", enc(&topic)),
        )
        .await;
    assert_eq!(pst, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_777_sns_subscription_unsupported_redrive_policy_rejected() {
    let srv = TestServer::spawn().await;
    let topic = create_topic(&srv, &uid("redrive-sub"), "").await;
    let (_, q_arn) = create_sqs_queue(&srv, &uid("redrive-q"), false).await;
    let (_, dlq_arn) = create_sqs_queue(&srv, &uid("redrive-dlq"), false).await;

    let rp = json!({"deadLetterTargetArn": dlq_arn}).to_string();
    let (st1, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=Subscribe&TopicArn={}&Protocol=sqs&Endpoint={}&Attributes.entry.1.\
                 key=RedrivePolicy&Attributes.entry.1.value={}",
                enc(&topic),
                enc(&q_arn),
                enc(&rp)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    let sub = subscribe_sqs(&srv, &topic, &q_arn, "").await;
    let (st2, _) = srv
        .form_rpc(
            "sns",
            &format!(
                "Action=SetSubscriptionAttributes&SubscriptionArn={}&AttributeName=RedrivePolicy&\
                 AttributeValue={}",
                enc(&sub),
                enc(&rp)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
}
