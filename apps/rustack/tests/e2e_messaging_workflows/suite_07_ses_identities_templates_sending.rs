//! Suite 07: SES Identities, DKIM, Notifications, Policies, Templates, Sending & Retrospection
//! (21 tests: e2e_841..e2e_861).

use base64::Engine;
use http::{Method, StatusCode};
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

async fn ses_emails(srv: &TestServer, query: &str) -> Value {
    let path = if query.is_empty() {
        "/_aws/ses".to_owned()
    } else {
        format!("/_aws/ses?{query}")
    };
    let (st, bytes) = srv.raw_http(Method::GET, &path, &[], None).await.unwrap();
    assert_eq!(st, StatusCode::OK);
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn e2e_841_ses_verify_email_and_domain_identity_tokens() {
    let srv = TestServer::spawn().await;
    let email = format!("{}@example.com", uid("alice"));
    let domain = format!("{}.example.org", uid("dom"));

    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=VerifyEmailIdentity&EmailAddress={}", enc(&email)),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st2, xml2) = srv
        .form_rpc(
            "ses",
            &format!("Action=VerifyDomainIdentity&Domain={}", enc(&domain)),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    let token = xml_tag(&xml2, "VerificationToken").unwrap();
    assert!(!token.is_empty());

    let (st3, xml3) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityVerificationAttributes&Identities.member.1={}&Identities.\
                 member.2={}",
                enc(&email),
                enc(&domain)
            ),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);
    assert!(xml3.contains(&token));
    assert!(xml3.contains("<VerificationStatus>Success</VerificationStatus>"));
}

#[tokio::test]
async fn e2e_842_ses_list_identities_filtered_by_email_and_domain() {
    let srv = TestServer::spawn().await;
    let e1 = format!("{}@a.test", uid("u1"));
    let e2 = format!("{}@a.test", uid("u2"));
    let d1 = format!("{}.test", uid("d1"));
    let d2 = format!("{}.test", uid("d2"));

    for e in [&e1, &e2] {
        srv.form_rpc(
            "ses",
            &format!("Action=VerifyEmailIdentity&EmailAddress={}", enc(e)),
        )
        .await;
    }
    for d in [&d1, &d2] {
        srv.form_rpc(
            "ses",
            &format!("Action=VerifyDomainIdentity&Domain={}", enc(d)),
        )
        .await;
    }

    let (_, all_xml) = srv.form_rpc("ses", "Action=ListIdentities").await;
    let all = xml_all_tags(&all_xml, "member");
    assert_eq!(all.len(), 4);

    let (_, email_xml) = srv
        .form_rpc("ses", "Action=ListIdentities&IdentityType=EmailAddress")
        .await;
    let emails = xml_all_tags(&email_xml, "member");
    assert_eq!(emails.len(), 2);
    assert!(emails.contains(&e1) && emails.contains(&e2));

    let (_, dom_xml) = srv
        .form_rpc("ses", "Action=ListIdentities&IdentityType=Domain")
        .await;
    let doms = xml_all_tags(&dom_xml, "member");
    assert_eq!(doms.len(), 2);
    assert!(doms.contains(&d1) && doms.contains(&d2));
}

#[tokio::test]
async fn e2e_843_ses_legacy_verified_email_address_crud() {
    let srv = TestServer::spawn().await;
    let email = format!("{}@legacy.test", uid("leg"));

    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=VerifyEmailAddress&EmailAddress={}", enc(&email)),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st2, list1) = srv
        .form_rpc("ses", "Action=ListVerifiedEmailAddresses")
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert!(list1.contains(&email));

    let (st3, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DeleteVerifiedEmailAddress&EmailAddress={}",
                enc(&email)
            ),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);

    let (_, list2) = srv
        .form_rpc("ses", "Action=ListVerifiedEmailAddresses")
        .await;
    assert!(!list2.contains(&email));
}

#[tokio::test]
async fn e2e_844_ses_verify_domain_dkim_and_get_dkim_attributes() {
    let srv = TestServer::spawn().await;
    let domain = format!("{}.dkim.test", uid("dk"));

    let (st1, xml1) = srv
        .form_rpc(
            "ses",
            &format!("Action=VerifyDomainDkim&Domain={}", enc(&domain)),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "{xml1}");
    let tokens = xml_all_tags(&xml1, "member");
    assert_eq!(tokens.len(), 3, "AWS SES returns 3 DKIM tokens");

    let (st2, xml2) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityDkimAttributes&Identities.member.1={}",
                enc(&domain)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert!(xml2.contains("<DkimEnabled>true</DkimEnabled>"));
    assert!(xml2.contains("<DkimVerificationStatus>Success</DkimVerificationStatus>"));
    for tok in &tokens {
        assert!(xml2.contains(tok));
    }
}

#[tokio::test]
async fn e2e_845_ses_identity_notification_topics_bounce_complaint_delivery() {
    let srv = TestServer::spawn().await;
    let email = format!("{}@notify.test", uid("ntf"));
    srv.form_rpc(
        "ses",
        &format!("Action=VerifyEmailIdentity&EmailAddress={}", enc(&email)),
    )
    .await;

    let bounce = "arn:aws:sns:us-east-1:000000000000:ses-bounces";
    let complaint = "arn:aws:sns:us-east-1:000000000000:ses-complaints";
    let delivery = "arn:aws:sns:us-east-1:000000000000:ses-deliveries";

    for (nt, arn) in [
        ("Bounce", bounce),
        ("Complaint", complaint),
        ("Delivery", delivery),
    ] {
        let (st, _) = srv
            .form_rpc(
                "ses",
                &format!(
                    "Action=SetIdentityNotificationTopic&Identity={}&NotificationType={nt}&\
                     SnsTopic={}",
                    enc(&email),
                    enc(arn)
                ),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    let (st, xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityNotificationAttributes&Identities.member.1={}",
                enc(&email)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml.contains(&format!("<BounceTopic>{bounce}</BounceTopic>")));
    assert!(xml.contains(&format!("<ComplaintTopic>{complaint}</ComplaintTopic>")));
    assert!(xml.contains(&format!("<DeliveryTopic>{delivery}</DeliveryTopic>")));

    // Clear Bounce topic by omitting SnsTopic
    srv.form_rpc(
        "ses",
        &format!(
            "Action=SetIdentityNotificationTopic&Identity={}&NotificationType=Bounce",
            enc(&email)
        ),
    )
    .await;
    let (_, xml2) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityNotificationAttributes&Identities.member.1={}",
                enc(&email)
            ),
        )
        .await;
    assert!(xml2.contains("<BounceTopic></BounceTopic>"));
    assert!(xml2.contains(complaint));
}

#[tokio::test]
async fn e2e_846_ses_identity_feedback_forwarding_toggle() {
    let srv = TestServer::spawn().await;
    let email = format!("{}@fwd.test", uid("fwd"));
    srv.form_rpc(
        "ses",
        &format!("Action=VerifyEmailIdentity&EmailAddress={}", enc(&email)),
    )
    .await;

    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SetIdentityFeedbackForwardingEnabled&Identity={}&ForwardingEnabled=false",
                enc(&email)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (_, xml1) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityNotificationAttributes&Identities.member.1={}",
                enc(&email)
            ),
        )
        .await;
    assert!(xml1.contains("<ForwardingEnabled>false</ForwardingEnabled>"));

    srv.form_rpc(
        "ses",
        &format!(
            "Action=SetIdentityFeedbackForwardingEnabled&Identity={}&ForwardingEnabled=true",
            enc(&email)
        ),
    )
    .await;
    let (_, xml2) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityNotificationAttributes&Identities.member.1={}",
                enc(&email)
            ),
        )
        .await;
    assert!(xml2.contains("<ForwardingEnabled>true</ForwardingEnabled>"));
}

#[tokio::test]
async fn e2e_847_ses_identity_policies_put_get_list_delete() {
    let srv = TestServer::spawn().await;
    let domain = format!("{}.pol.test", uid("pol"));
    srv.form_rpc(
        "ses",
        &format!("Action=VerifyDomainIdentity&Domain={}", enc(&domain)),
    )
    .await;

    let p1 =
        json!({"Version":"2012-10-17","Statement":[{"Sid":"S1","Effect":"Allow"}]}).to_string();
    let p2 =
        json!({"Version":"2012-10-17","Statement":[{"Sid":"S2","Effect":"Allow"}]}).to_string();

    for (name, doc) in [("PolOne", &p1), ("PolTwo", &p2)] {
        let (st, _) = srv
            .form_rpc(
                "ses",
                &format!(
                    "Action=PutIdentityPolicy&Identity={}&PolicyName={name}&Policy={}",
                    enc(&domain),
                    enc(doc)
                ),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }

    let (st_l, xml_l) = srv
        .form_rpc(
            "ses",
            &format!("Action=ListIdentityPolicies&Identity={}", enc(&domain)),
        )
        .await;
    assert_eq!(st_l, StatusCode::OK);
    let names = xml_all_tags(&xml_l, "member");
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"PolOne".to_owned()));
    assert!(names.contains(&"PolTwo".to_owned()));

    let (st_g, xml_g) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityPolicies&Identity={}&PolicyNames.member.1=PolOne",
                enc(&domain)
            ),
        )
        .await;
    assert_eq!(st_g, StatusCode::OK);
    assert!(xml_g.contains("S1"));
    assert!(!xml_g.contains("S2"));

    let (st_d, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DeleteIdentityPolicy&Identity={}&PolicyName=PolOne",
                enc(&domain)
            ),
        )
        .await;
    assert_eq!(st_d, StatusCode::OK);

    let (_, xml_l2) = srv
        .form_rpc(
            "ses",
            &format!("Action=ListIdentityPolicies&Identity={}", enc(&domain)),
        )
        .await;
    assert_eq!(xml_all_tags(&xml_l2, "member"), vec!["PolTwo"]);
}

#[tokio::test]
async fn e2e_848_ses_identity_policy_overwrite_and_missing_query() {
    let srv = TestServer::spawn().await;
    let email = format!("{}@pol2.test", uid("p2"));
    srv.form_rpc(
        "ses",
        &format!("Action=VerifyEmailIdentity&EmailAddress={}", enc(&email)),
    )
    .await;

    srv.form_rpc(
        "ses",
        &format!(
            "Action=PutIdentityPolicy&Identity={}&PolicyName=P&Policy={}",
            enc(&email),
            enc(r#"{"Version":"2012-10-17","Statement":[{"Sid":"V1"}]}"#)
        ),
    )
    .await;
    srv.form_rpc(
        "ses",
        &format!(
            "Action=PutIdentityPolicy&Identity={}&PolicyName=P&Policy={}",
            enc(&email),
            enc(r#"{"Version":"2012-10-17","Statement":[{"Sid":"V2"}]}"#)
        ),
    )
    .await;

    let (st, xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityPolicies&Identity={}&PolicyNames.member.1=P&PolicyNames.member.\
                 2=Missing",
                enc(&email)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml.contains("V2") && !xml.contains("V1"));
    assert!(!xml.contains("<key>Missing</key>"));
}

#[tokio::test]
async fn e2e_849_ses_delete_identity_removes_from_list_and_idempotent() {
    let srv = TestServer::spawn().await;
    let email = format!("{}@del.test", uid("del"));
    srv.form_rpc(
        "ses",
        &format!("Action=VerifyEmailIdentity&EmailAddress={}", enc(&email)),
    )
    .await;

    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=DeleteIdentity&Identity={}", enc(&email)),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    // Second delete is idempotent
    let (st2, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=DeleteIdentity&Identity={}", enc(&email)),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);

    let (_, list) = srv.form_rpc("ses", "Action=ListIdentities").await;
    assert!(!list.contains(&email));
}

#[tokio::test]
async fn e2e_850_ses_template_full_crud_and_duplicate_rejected() {
    let srv = TestServer::spawn().await;
    let name = uid("tmpl");

    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CreateTemplate&Template.TemplateName={}&Template.SubjectPart={}&Template.\
                 TextPart={}&Template.HtmlPart={}",
                enc(&name),
                enc("Welcome {{user}}"),
                enc("Hi {{user}}"),
                enc("<h1>Hi {{user}}</h1>")
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    // Duplicate create rejected
    let (st_dup, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CreateTemplate&Template.TemplateName={}&Template.SubjectPart=x",
                enc(&name)
            ),
        )
        .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST);

    let (st_get, xml_get) = srv
        .form_rpc(
            "ses",
            &format!("Action=GetTemplate&TemplateName={}", enc(&name)),
        )
        .await;
    assert_eq!(st_get, StatusCode::OK);
    assert!(xml_get.contains("Welcome {{user}}"));

    let (st_upd, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=UpdateTemplate&Template.TemplateName={}&Template.SubjectPart={}&Template.\
                 TextPart={}",
                enc(&name),
                enc("Updated {{user}}"),
                enc("New body {{user}}")
            ),
        )
        .await;
    assert_eq!(st_upd, StatusCode::OK);

    let (_, xml_list) = srv.form_rpc("ses", "Action=ListTemplates").await;
    assert!(xml_list.contains(&name));

    let (st_del, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=DeleteTemplate&TemplateName={}", enc(&name)),
        )
        .await;
    assert_eq!(st_del, StatusCode::OK);

    let (st_after, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=GetTemplate&TemplateName={}", enc(&name)),
        )
        .await;
    assert_eq!(st_after, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_851_ses_template_update_nonexistent_rejected() {
    let srv = TestServer::spawn().await;
    let (st, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=UpdateTemplate&Template.TemplateName={}&Template.SubjectPart=x",
                enc(&uid("no-tmpl"))
            ),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_852_ses_send_email_text_html_cc_bcc_reply_to_tags() {
    let srv = TestServer::spawn().await;
    let src = "billing@acme.test";
    let (st, xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SendEmail&Source={}&Destination.ToAddresses.member.1=to1@acme.test&\
                 Destination.CcAddresses.member.1=cc1@acme.test&Destination.BccAddresses.member.\
                 1=bcc1@acme.test&ReplyToAddresses.member.1=reply@acme.test&Message.Subject.\
                 Data={}&Message.Body.Text.Data={}&Message.Body.Html.Data={}&Tags.member.1.\
                 Name=campaign&Tags.member.1.Value=q4_launch",
                enc(src),
                enc("Invoice #42"),
                enc("Plain invoice text"),
                enc("<p>HTML invoice</p>")
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    let msg_id = xml_tag(&xml, "MessageId").unwrap();

    let retro = ses_emails(&srv, &format!("id={msg_id}")).await;
    let msgs = retro["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0]["source"], src);
    assert_eq!(msgs[0]["subject"], "Invoice #42");
    assert_eq!(
        msgs[0]["destination"]["toAddresses"],
        json!(["to1@acme.test"])
    );
    assert_eq!(
        msgs[0]["destination"]["ccAddresses"],
        json!(["cc1@acme.test"])
    );
    assert_eq!(
        msgs[0]["destination"]["bccAddresses"],
        json!(["bcc1@acme.test"])
    );
    assert_eq!(msgs[0]["body"]["textPart"], "Plain invoice text");
    assert_eq!(msgs[0]["body"]["htmlPart"], "<p>HTML invoice</p>");
    assert_eq!(msgs[0]["tags"][0]["name"], "campaign");
    assert_eq!(msgs[0]["tags"][0]["value"], "q4_launch");
}

#[tokio::test]
async fn e2e_853_ses_send_email_invalid_tag_characters_rejected() {
    let srv = TestServer::spawn().await;
    let (st, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SendEmail&Source={}&Destination.ToAddresses.member.1=r@acme.test&Message.\
                 Subject.Data=Hi&Message.Body.Text.Data=Body&Tags.member.1.Name={}&Tags.member.1.\
                 Value=ok",
                enc("s@acme.test"),
                enc("bad tag name!")
            ),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_854_ses_send_raw_email_explicit_source_and_destinations() {
    let srv = TestServer::spawn().await;
    let raw_mime = "From: raw@acme.test\r\nTo: dest@acme.test\r\nSubject: Raw\r\n\r\nRaw body!";
    let encoded = base64::engine::general_purpose::STANDARD.encode(raw_mime);

    let (st, xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SendRawEmail&Source={}&Destinations.member.1={}&RawMessage.Data={}",
                enc("raw@acme.test"),
                enc("dest@acme.test"),
                enc(&encoded)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    let msg_id = xml_tag(&xml, "MessageId").unwrap();

    let retro = ses_emails(&srv, &format!("id={msg_id}")).await;
    assert_eq!(retro["messages"][0]["source"], "raw@acme.test");
    assert!(
        retro["messages"][0]["rawData"]
            .as_str()
            .unwrap()
            .contains("Raw body!")
    );
}

#[tokio::test]
async fn e2e_855_ses_send_raw_email_extracts_from_header_and_rejects_bad_base64() {
    let srv = TestServer::spawn().await;
    let raw_mime = "From: inferred@acme.test\r\nTo: dest@acme.test\r\n\r\nHello";
    let encoded = base64::engine::general_purpose::STANDARD.encode(raw_mime);

    let (st, xml) = srv
        .form_rpc(
            "ses",
            &format!("Action=SendRawEmail&RawMessage.Data={}", enc(&encoded)),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    let msg_id = xml_tag(&xml, "MessageId").unwrap();
    let retro = ses_emails(&srv, &format!("id={msg_id}")).await;
    assert_eq!(retro["messages"][0]["source"], "inferred@acme.test");

    // Invalid base64 rejected
    let (bad_b64, _) = srv
        .form_rpc(
            "ses",
            "Action=SendRawEmail&RawMessage.Data=!!!not_base64!!!",
        )
        .await;
    assert_eq!(bad_b64, StatusCode::BAD_REQUEST);

    // No From header and no Source rejected
    let no_from =
        base64::engine::general_purpose::STANDARD.encode("Subject: MissingFrom\r\n\r\nHi");
    let (bad_src, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=SendRawEmail&RawMessage.Data={}", enc(&no_from)),
        )
        .await;
    assert_eq!(bad_src, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_856_ses_send_templated_email_renders_subject_text_html() {
    let srv = TestServer::spawn().await;
    let tmpl = uid("ord-tmpl");

    srv.form_rpc(
        "ses",
        &format!(
            "Action=CreateTemplate&Template.TemplateName={}&Template.SubjectPart={}&Template.\
             TextPart={}&Template.HtmlPart={}",
            enc(&tmpl),
            enc("Order {{orderId}} for {{name}}"),
            enc("Total: {{amount}}"),
            enc("<b>Total: {{amount}}</b>")
        ),
    )
    .await;

    let data = json!({ "orderId": "ORD-88", "name": "Ada", "amount": 99 }).to_string();
    let (st, xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SendTemplatedEmail&Source={}&Destination.ToAddresses.member.1=ada@acme.\
                 test&Template={}&TemplateData={}",
                enc("shop@acme.test"),
                enc(&tmpl),
                enc(&data)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    let msg_id = xml_tag(&xml, "MessageId").unwrap();

    let retro = ses_emails(&srv, &format!("id={msg_id}")).await;
    let m = &retro["messages"][0];
    assert_eq!(m["subject"], "Order ORD-88 for Ada");
    assert_eq!(m["body"]["textPart"], "Total: 99");
    assert_eq!(m["body"]["htmlPart"], "<b>Total: 99</b>");
    assert_eq!(m["template"], tmpl);
}

#[tokio::test]
async fn e2e_857_ses_send_templated_email_missing_template_and_bad_json_rejected() {
    let srv = TestServer::spawn().await;

    // Missing template
    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SendTemplatedEmail&Source=a@b.test&Destination.ToAddresses.member.1=c@d.\
                 test&Template={}&TemplateData={}",
                enc(&uid("missing")),
                enc("{}")
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    // Create valid template, send invalid JSON and array JSON
    let tmpl = uid("bad-data-t");
    srv.form_rpc(
        "ses",
        &format!(
            "Action=CreateTemplate&Template.TemplateName={}&Template.SubjectPart=Hi",
            enc(&tmpl)
        ),
    )
    .await;

    let (st2, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SendTemplatedEmail&Source=a@b.test&Destination.ToAddresses.member.1=c@d.\
                 test&Template={}&TemplateData={}",
                enc(&tmpl),
                enc("{not-json")
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);

    let (st3, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SendTemplatedEmail&Source=a@b.test&Destination.ToAddresses.member.1=c@d.\
                 test&Template={}&TemplateData={}",
                enc(&tmpl),
                enc("[1,2,3]")
            ),
        )
        .await;
    assert_eq!(st3, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_858_ses_retrospection_filter_by_id_source_and_delete() {
    let srv = TestServer::spawn().await;
    let mut ids = Vec::new();
    for (src, subj) in [
        ("alpha@acme.test", "one"),
        ("alpha@acme.test", "two"),
        ("beta@acme.test", "three"),
    ] {
        let (_, xml) = srv
            .form_rpc(
                "ses",
                &format!(
                    "Action=SendEmail&Source={}&Destination.ToAddresses.member.1=x@y.test&Message.\
                     Subject.Data={subj}&Message.Body.Text.Data=body",
                    enc(src)
                ),
            )
            .await;
        ids.push(xml_tag(&xml, "MessageId").unwrap());
    }

    assert_eq!(
        ses_emails(&srv, "").await["messages"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        ses_emails(&srv, "email=alpha@acme.test").await["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        ses_emails(&srv, &format!("id={}", ids[2])).await["messages"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Delete single email by id
    let (d1, _) = srv
        .raw_http(
            Method::DELETE,
            &format!("/_aws/ses?id={}", ids[0]),
            &[],
            None,
        )
        .await
        .unwrap();
    assert_eq!(d1, StatusCode::OK);
    assert_eq!(
        ses_emails(&srv, "").await["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Clear all remaining emails
    let (d2, _) = srv
        .raw_http(Method::DELETE, "/_aws/ses", &[], None)
        .await
        .unwrap();
    assert_eq!(d2, StatusCode::OK);
    assert!(
        ses_emails(&srv, "").await["messages"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn e2e_859_ses_get_send_quota_tracks_sent_last_24_hours() {
    let srv = TestServer::spawn().await;

    let (st0, q0) = srv.form_rpc("ses", "Action=GetSendQuota").await;
    assert_eq!(st0, StatusCode::OK);
    let max24: f64 = xml_tag(&q0, "Max24HourSend").unwrap().parse().unwrap();
    let rate: f64 = xml_tag(&q0, "MaxSendRate").unwrap().parse().unwrap();
    assert!(max24 > 0.0 && rate > 0.0);

    for i in 0..3 {
        srv.form_rpc(
            "ses",
            &format!(
                "Action=SendEmail&Source=q@acme.test&Destination.ToAddresses.member.1=r@acme.test&\
                 Message.Subject.Data=s{i}&Message.Body.Text.Data=b{i}"
            ),
        )
        .await;
    }

    // Clear retrospection store; SentLast24Hours must remain 3
    let _ = srv.raw_http(Method::DELETE, "/_aws/ses", &[], None).await;
    let (_, q1) = srv.form_rpc("ses", "Action=GetSendQuota").await;
    let sent: f64 = xml_tag(&q1, "SentLast24Hours").unwrap().parse().unwrap();
    assert!((sent - 3.0).abs() < f64::EPSILON);
}

#[tokio::test]
async fn e2e_860_ses_get_send_statistics_increments_delivery_attempts() {
    let srv = TestServer::spawn().await;

    for i in 0..2 {
        srv.form_rpc(
            "ses",
            &format!(
                "Action=SendEmail&Source=st@acme.test&Destination.ToAddresses.member.1=r@acme.\
                 test&Message.Subject.Data=st{i}&Message.Body.Text.Data=body"
            ),
        )
        .await;
    }

    let (st, xml) = srv.form_rpc("ses", "Action=GetSendStatistics").await;
    assert_eq!(st, StatusCode::OK);
    let attempts: i64 = xml_tag(&xml, "DeliveryAttempts").unwrap().parse().unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(xml_tag(&xml, "Bounces").as_deref(), Some("0"));
    assert_eq!(xml_tag(&xml, "Complaints").as_deref(), Some("0"));
    assert_eq!(xml_tag(&xml, "Rejects").as_deref(), Some("0"));
}

#[tokio::test]
async fn e2e_861_ses_domain_verification_authorizes_subdomain_email_send() {
    let srv = TestServer::spawn().await;
    let domain = format!("{}.corp.test", uid("dom"));

    srv.form_rpc(
        "ses",
        &format!("Action=VerifyDomainIdentity&Domain={}", enc(&domain)),
    )
    .await;

    let sender = format!("noreply@{domain}");
    let (st, xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SendEmail&Source={}&Destination.ToAddresses.member.1=user@ext.test&\
                 Message.Subject.Data=DomainSend&Message.Body.Text.Data=Verified",
                enc(&sender)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    let msg_id = xml_tag(&xml, "MessageId").unwrap();
    let retro = ses_emails(&srv, &format!("id={msg_id}")).await;
    assert_eq!(retro["messages"][0]["source"], sender);
}
