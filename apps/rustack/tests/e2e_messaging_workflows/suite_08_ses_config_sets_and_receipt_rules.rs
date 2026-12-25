//! Suite 08: SES Configuration Sets, Event Destinations, Receipt Rules & Mail-From Domains
//! (21 tests: e2e_862..e2e_882).

use http::StatusCode;

use crate::harness::{TestServer, uid};

fn enc(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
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

#[tokio::test]
async fn e2e_862_ses_config_set_create_describe_list_delete() {
    let srv = TestServer::spawn().await;
    let name = uid("cs");

    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CreateConfigurationSet&ConfigurationSet.Name={}",
                enc(&name)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st2, desc) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DescribeConfigurationSet&ConfigurationSetName={}",
                enc(&name)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert!(desc.contains(&format!("<Name>{name}</Name>")));

    let (st3, list) = srv.form_rpc("ses", "Action=ListConfigurationSets").await;
    assert_eq!(st3, StatusCode::OK);
    assert!(xml_all_tags(&list, "Name").contains(&name));

    let (st4, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DeleteConfigurationSet&ConfigurationSetName={}",
                enc(&name)
            ),
        )
        .await;
    assert_eq!(st4, StatusCode::OK);

    let (_, list2) = srv.form_rpc("ses", "Action=ListConfigurationSets").await;
    assert!(!xml_all_tags(&list2, "Name").contains(&name));
}

#[tokio::test]
async fn e2e_863_ses_config_set_duplicate_and_nonexistent_errors() {
    let srv = TestServer::spawn().await;
    let name = uid("cs-dup");

    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CreateConfigurationSet&ConfigurationSet.Name={}",
                enc(&name)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st2, xml2) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CreateConfigurationSet&ConfigurationSet.Name={}",
                enc(&name)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST, "{xml2}");
    assert!(xml2.contains("ConfigurationSetAlreadyExists"));

    let missing = uid("no-cs");
    let (st3, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DescribeConfigurationSet&ConfigurationSetName={}",
                enc(&missing)
            ),
        )
        .await;
    assert_eq!(st3, StatusCode::BAD_REQUEST);

    let (st4, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DeleteConfigurationSet&ConfigurationSetName={}",
                enc(&missing)
            ),
        )
        .await;
    assert_eq!(st4, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_864_ses_config_set_event_destination_create_and_describe() {
    let srv = TestServer::spawn().await;
    let cs = uid("cs-ed");
    srv.form_rpc(
        "ses",
        &format!(
            "Action=CreateConfigurationSet&ConfigurationSet.Name={}",
            enc(&cs)
        ),
    )
    .await;

    let (st1, xml1) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CreateConfigurationSetEventDestination&ConfigurationSetName={}&\
                 EventDestination.Name=dest-1&EventDestination.Enabled=true&EventDestination.\
                 MatchingEventTypes.member.1=send&EventDestination.MatchingEventTypes.member.\
                 2=bounce&EventDestination.MatchingEventTypes.member.3=delivery",
                enc(&cs)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "{xml1}");

    let (st2, desc) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DescribeConfigurationSet&ConfigurationSetName={}",
                enc(&cs)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert!(desc.contains("<Name>dest-1</Name>"));
    assert!(desc.contains("<Enabled>true</Enabled>"));
    assert!(desc.contains("<member>send</member>"));
    assert!(desc.contains("<member>bounce</member>"));
    assert!(desc.contains("<member>delivery</member>"));
}

#[tokio::test]
async fn e2e_865_ses_config_set_event_destination_update_toggles_enabled_and_types() {
    let srv = TestServer::spawn().await;
    let cs = uid("cs-upd");
    srv.form_rpc(
        "ses",
        &format!(
            "Action=CreateConfigurationSet&ConfigurationSet.Name={}",
            enc(&cs)
        ),
    )
    .await;
    srv.form_rpc(
        "ses",
        &format!(
            "Action=CreateConfigurationSetEventDestination&ConfigurationSetName={}&\
             EventDestination.Name=ev-dest&EventDestination.Enabled=true&EventDestination.\
             MatchingEventTypes.member.1=send",
            enc(&cs)
        ),
    )
    .await;

    let (st_u, xml_u) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=UpdateConfigurationSetEventDestination&ConfigurationSetName={}&\
                 EventDestination.Name=ev-dest&EventDestination.Enabled=false&EventDestination.\
                 MatchingEventTypes.member.1=complaint&EventDestination.MatchingEventTypes.member.\
                 2=reject",
                enc(&cs)
            ),
        )
        .await;
    assert_eq!(st_u, StatusCode::OK, "{xml_u}");

    let (_, desc) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DescribeConfigurationSet&ConfigurationSetName={}",
                enc(&cs)
            ),
        )
        .await;
    assert!(desc.contains("<Enabled>false</Enabled>"));
    assert!(desc.contains("<member>complaint</member>"));
    assert!(desc.contains("<member>reject</member>"));
    assert!(!desc.contains("<member>send</member>"));
}

#[tokio::test]
async fn e2e_866_ses_config_set_event_destination_delete_and_remaining_preserved() {
    let srv = TestServer::spawn().await;
    let cs = uid("cs-del-ed");
    srv.form_rpc(
        "ses",
        &format!(
            "Action=CreateConfigurationSet&ConfigurationSet.Name={}",
            enc(&cs)
        ),
    )
    .await;

    for dest in ["dest-keep", "dest-drop"] {
        srv.form_rpc(
            "ses",
            &format!(
                "Action=CreateConfigurationSetEventDestination&ConfigurationSetName={}&\
                 EventDestination.Name={dest}&EventDestination.Enabled=true",
                enc(&cs)
            ),
        )
        .await;
    }

    let (st, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DeleteConfigurationSetEventDestination&ConfigurationSetName={}&\
                 EventDestinationName=dest-drop",
                enc(&cs)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, desc) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DescribeConfigurationSet&ConfigurationSetName={}",
                enc(&cs)
            ),
        )
        .await;
    assert!(desc.contains("<Name>dest-keep</Name>"));
    assert!(!desc.contains("<Name>dest-drop</Name>"));
}

#[tokio::test]
async fn e2e_867_ses_config_set_event_destination_duplicate_and_missing_errors() {
    let srv = TestServer::spawn().await;
    let cs = uid("cs-ed-err");
    srv.form_rpc(
        "ses",
        &format!(
            "Action=CreateConfigurationSet&ConfigurationSet.Name={}",
            enc(&cs)
        ),
    )
    .await;

    let req = format!(
        "Action=CreateConfigurationSetEventDestination&ConfigurationSetName={}&EventDestination.\
         Name=dup-d&EventDestination.Enabled=true",
        enc(&cs)
    );
    assert_eq!(srv.form_rpc("ses", &req).await.0, StatusCode::OK);
    assert_eq!(srv.form_rpc("ses", &req).await.0, StatusCode::BAD_REQUEST);

    // Update nonexistent destination
    let (st_u, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=UpdateConfigurationSetEventDestination&ConfigurationSetName={}&\
                 EventDestination.Name=no-such-dest&EventDestination.Enabled=false",
                enc(&cs)
            ),
        )
        .await;
    assert_eq!(st_u, StatusCode::BAD_REQUEST);

    // Operate on nonexistent config set
    let (st_m, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DeleteConfigurationSetEventDestination&ConfigurationSetName={}&\
                 EventDestinationName=dup-d",
                enc(&uid("no-cs"))
            ),
        )
        .await;
    assert_eq!(st_m, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_868_ses_config_set_multiple_sets_isolation() {
    let srv = TestServer::spawn().await;
    let cs1 = uid("cs-iso1");
    let cs2 = uid("cs-iso2");

    for (cs, dest) in [(&cs1, "d-one"), (&cs2, "d-two")] {
        srv.form_rpc(
            "ses",
            &format!(
                "Action=CreateConfigurationSet&ConfigurationSet.Name={}",
                enc(cs)
            ),
        )
        .await;
        srv.form_rpc(
            "ses",
            &format!(
                "Action=CreateConfigurationSetEventDestination&ConfigurationSetName={}&\
                 EventDestination.Name={dest}&EventDestination.Enabled=true",
                enc(cs)
            ),
        )
        .await;
    }

    srv.form_rpc(
        "ses",
        &format!(
            "Action=DeleteConfigurationSet&ConfigurationSetName={}",
            enc(&cs1)
        ),
    )
    .await;

    let (st, desc2) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DescribeConfigurationSet&ConfigurationSetName={}",
                enc(&cs2)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(desc2.contains("<Name>d-two</Name>"));
}

#[tokio::test]
async fn e2e_869_ses_send_email_with_configuration_set_name() {
    let srv = TestServer::spawn().await;
    let cs = uid("cs-send");
    srv.form_rpc(
        "ses",
        &format!(
            "Action=CreateConfigurationSet&ConfigurationSet.Name={}",
            enc(&cs)
        ),
    )
    .await;

    let (st, xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SendEmail&Source=sender@acme.test&Destination.ToAddresses.member.1=dest@\
                 acme.test&Message.Subject.Data=Tracked&Message.Body.Text.Data=Hello&\
                 ConfigurationSetName={}",
                enc(&cs)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    assert!(xml.contains("<MessageId>"));
}

#[tokio::test]
async fn e2e_870_ses_receipt_rule_set_create_describe_delete() {
    let srv = TestServer::spawn().await;
    let rs = uid("rrs");

    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=CreateReceiptRuleSet&RuleSetName={}", enc(&rs)),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st2, desc) = srv
        .form_rpc(
            "ses",
            &format!("Action=DescribeReceiptRuleSet&RuleSetName={}", enc(&rs)),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert!(desc.contains(&format!("<Name>{rs}</Name>")));
    assert!(desc.contains("<CreatedTimestamp>"));
    assert!(desc.contains("<Rules></Rules>"));

    let (st3, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=DeleteReceiptRuleSet&RuleSetName={}", enc(&rs)),
        )
        .await;
    assert_eq!(st3, StatusCode::OK);

    let (st4, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=DescribeReceiptRuleSet&RuleSetName={}", enc(&rs)),
        )
        .await;
    assert_eq!(st4, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_871_ses_receipt_rule_set_duplicate_and_nonexistent_errors() {
    let srv = TestServer::spawn().await;
    let rs = uid("rrs-dup");

    assert_eq!(
        srv.form_rpc(
            "ses",
            &format!("Action=CreateReceiptRuleSet&RuleSetName={}", enc(&rs))
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st_dup, xml_dup) = srv
        .form_rpc(
            "ses",
            &format!("Action=CreateReceiptRuleSet&RuleSetName={}", enc(&rs)),
        )
        .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST, "{xml_dup}");

    let missing = uid("no-rrs");
    assert_eq!(
        srv.form_rpc(
            "ses",
            &format!(
                "Action=DescribeReceiptRuleSet&RuleSetName={}",
                enc(&missing)
            )
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        srv.form_rpc(
            "ses",
            &format!("Action=DeleteReceiptRuleSet&RuleSetName={}", enc(&missing))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_872_ses_receipt_rule_set_active_set_switch_and_clear() {
    let srv = TestServer::spawn().await;
    let rs1 = uid("act-1");
    let rs2 = uid("act-2");

    for rs in [&rs1, &rs2] {
        srv.form_rpc(
            "ses",
            &format!("Action=CreateReceiptRuleSet&RuleSetName={}", enc(rs)),
        )
        .await;
    }

    // Initially no active rule set
    let (st0, xml0) = srv
        .form_rpc("ses", "Action=DescribeActiveReceiptRuleSet")
        .await;
    assert_eq!(st0, StatusCode::OK);
    assert!(!xml0.contains("<Metadata>"));

    // Activate rs1
    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=SetActiveReceiptRuleSet&RuleSetName={}", enc(&rs1)),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    let (_, xml1) = srv
        .form_rpc("ses", "Action=DescribeActiveReceiptRuleSet")
        .await;
    assert!(xml1.contains(&format!("<Name>{rs1}</Name>")));

    // Switch to rs2
    srv.form_rpc(
        "ses",
        &format!("Action=SetActiveReceiptRuleSet&RuleSetName={}", enc(&rs2)),
    )
    .await;
    let (_, xml2) = srv
        .form_rpc("ses", "Action=DescribeActiveReceiptRuleSet")
        .await;
    assert!(xml2.contains(&format!("<Name>{rs2}</Name>")));

    // Clear active rule set by omitting RuleSetName
    let (st3, _) = srv.form_rpc("ses", "Action=SetActiveReceiptRuleSet").await;
    assert_eq!(st3, StatusCode::OK);
    let (_, xml3) = srv
        .form_rpc("ses", "Action=DescribeActiveReceiptRuleSet")
        .await;
    assert!(!xml3.contains("<Metadata>"));
}

#[tokio::test]
async fn e2e_873_ses_receipt_rule_set_set_active_nonexistent_rejected() {
    let srv = TestServer::spawn().await;
    let (st, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SetActiveReceiptRuleSet&RuleSetName={}",
                enc(&uid("ghost-rs"))
            ),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_874_ses_receipt_rule_set_delete_active_clears_active() {
    let srv = TestServer::spawn().await;
    let rs = uid("del-act");
    srv.form_rpc(
        "ses",
        &format!("Action=CreateReceiptRuleSet&RuleSetName={}", enc(&rs)),
    )
    .await;
    srv.form_rpc(
        "ses",
        &format!("Action=SetActiveReceiptRuleSet&RuleSetName={}", enc(&rs)),
    )
    .await;

    let (st, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=DeleteReceiptRuleSet&RuleSetName={}", enc(&rs)),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, active) = srv
        .form_rpc("ses", "Action=DescribeActiveReceiptRuleSet")
        .await;
    assert!(!active.contains("<Metadata>"));
}

#[tokio::test]
async fn e2e_875_ses_receipt_rule_create_with_recipients_flags_and_describe() {
    let srv = TestServer::spawn().await;
    let rs = uid("rr-flags");
    srv.form_rpc(
        "ses",
        &format!("Action=CreateReceiptRuleSet&RuleSetName={}", enc(&rs)),
    )
    .await;

    let (st1, xml1) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CreateReceiptRule&RuleSetName={}&Rule.Name=inbound-support&Rule.\
                 Enabled=true&Rule.ScanEnabled=true&Rule.Recipients.member.1=support@acme.test&\
                 Rule.Recipients.member.2=help@acme.test",
                enc(&rs)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK, "{xml1}");

    let (st2, desc) = srv
        .form_rpc(
            "ses",
            &format!("Action=DescribeReceiptRuleSet&RuleSetName={}", enc(&rs)),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert!(desc.contains("<Name>inbound-support</Name>"));
    assert!(desc.contains("<Enabled>true</Enabled>"));
    assert!(desc.contains("<ScanEnabled>true</ScanEnabled>"));
    assert!(desc.contains("<member>support@acme.test</member>"));
    assert!(desc.contains("<member>help@acme.test</member>"));
}

#[tokio::test]
async fn e2e_876_ses_receipt_rule_after_insertion_ordering() {
    let srv = TestServer::spawn().await;
    let rs = uid("rr-order");
    srv.form_rpc(
        "ses",
        &format!("Action=CreateReceiptRuleSet&RuleSetName={}", enc(&rs)),
    )
    .await;

    for r in ["rule-first", "rule-last"] {
        srv.form_rpc(
            "ses",
            &format!(
                "Action=CreateReceiptRule&RuleSetName={}&Rule.Name={r}",
                enc(&rs)
            ),
        )
        .await;
    }
    srv.form_rpc(
        "ses",
        &format!(
            "Action=CreateReceiptRule&RuleSetName={}&Rule.Name=rule-middle&After=rule-first",
            enc(&rs)
        ),
    )
    .await;

    let (_, desc) = srv
        .form_rpc(
            "ses",
            &format!("Action=DescribeReceiptRuleSet&RuleSetName={}", enc(&rs)),
        )
        .await;
    let rules_section = desc.split("<Rules>").nth(1).unwrap();
    let names = xml_all_tags(rules_section, "Name");
    assert_eq!(names, vec!["rule-first", "rule-middle", "rule-last"]);
}

#[tokio::test]
async fn e2e_877_ses_receipt_rule_delete_and_missing_set_error() {
    let srv = TestServer::spawn().await;
    let rs = uid("rr-del");
    srv.form_rpc(
        "ses",
        &format!("Action=CreateReceiptRuleSet&RuleSetName={}", enc(&rs)),
    )
    .await;

    for r in ["keep-r", "drop-r"] {
        srv.form_rpc(
            "ses",
            &format!(
                "Action=CreateReceiptRule&RuleSetName={}&Rule.Name={r}",
                enc(&rs)
            ),
        )
        .await;
    }

    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DeleteReceiptRule&RuleSetName={}&RuleName=drop-r",
                enc(&rs)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (_, desc) = srv
        .form_rpc(
            "ses",
            &format!("Action=DescribeReceiptRuleSet&RuleSetName={}", enc(&rs)),
        )
        .await;
    assert!(desc.contains("<Name>keep-r</Name>"));
    assert!(!desc.contains("<Name>drop-r</Name>"));

    // Create/delete rule on nonexistent rule set returns error
    let (st_bad1, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CreateReceiptRule&RuleSetName={}&Rule.Name=x",
                enc(&uid("missing-rs"))
            ),
        )
        .await;
    assert_eq!(st_bad1, StatusCode::BAD_REQUEST);
    let (st_bad2, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=DeleteReceiptRule&RuleSetName={}&RuleName=x",
                enc(&uid("missing-rs"))
            ),
        )
        .await;
    assert_eq!(st_bad2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_878_ses_receipt_rule_set_clone_preserves_rules_independently() {
    let srv = TestServer::spawn().await;
    let orig = uid("rr-orig");
    let clone = uid("rr-clone");

    srv.form_rpc(
        "ses",
        &format!("Action=CreateReceiptRuleSet&RuleSetName={}", enc(&orig)),
    )
    .await;
    for r in ["alpha", "beta"] {
        srv.form_rpc(
            "ses",
            &format!(
                "Action=CreateReceiptRule&RuleSetName={}&Rule.Name={r}",
                enc(&orig)
            ),
        )
        .await;
    }

    let (st_c, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CloneReceiptRuleSet&OriginalRuleSetName={}&RuleSetName={}",
                enc(&orig),
                enc(&clone)
            ),
        )
        .await;
    assert_eq!(st_c, StatusCode::OK);

    // Mutate original by deleting alpha; clone must still have both
    srv.form_rpc(
        "ses",
        &format!(
            "Action=DeleteReceiptRule&RuleSetName={}&RuleName=alpha",
            enc(&orig)
        ),
    )
    .await;

    let (_, desc_clone) = srv
        .form_rpc(
            "ses",
            &format!("Action=DescribeReceiptRuleSet&RuleSetName={}", enc(&clone)),
        )
        .await;
    let rules_section = desc_clone.split("<Rules>").nth(1).unwrap();
    assert_eq!(xml_all_tags(rules_section, "Name"), vec!["alpha", "beta"]);
}

#[tokio::test]
async fn e2e_879_ses_receipt_rule_set_clone_missing_source_and_duplicate_dest_errors() {
    let srv = TestServer::spawn().await;
    let existing = uid("rr-exist");
    srv.form_rpc(
        "ses",
        &format!("Action=CreateReceiptRuleSet&RuleSetName={}", enc(&existing)),
    )
    .await;

    // Missing source
    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CloneReceiptRuleSet&OriginalRuleSetName={}&RuleSetName={}",
                enc(&uid("no-src")),
                enc(&uid("new-dst"))
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);

    // Duplicate destination
    let (st2, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=CloneReceiptRuleSet&OriginalRuleSetName={}&RuleSetName={}",
                enc(&existing),
                enc(&existing)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_880_ses_mail_from_domain_set_get_and_behavior_variants() {
    let srv = TestServer::spawn().await;
    let domain = format!("{}.mf.test", uid("mf"));
    srv.form_rpc(
        "ses",
        &format!("Action=VerifyDomainIdentity&Domain={}", enc(&domain)),
    )
    .await;

    let mf_sub = format!("bounce.{domain}");
    let (st1, _) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=SetIdentityMailFromDomain&Identity={}&MailFromDomain={}&\
                 BehaviorOnMXFailure=RejectMessage",
                enc(&domain),
                enc(&mf_sub)
            ),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);

    let (st2, xml2) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityMailFromDomainAttributes&Identities.member.1={}",
                enc(&domain)
            ),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert!(xml2.contains(&format!("<MailFromDomain>{mf_sub}</MailFromDomain>")));
    assert!(xml2.contains("<MailFromDomainStatus>Success</MailFromDomainStatus>"));
    assert!(xml2.contains("<BehaviorOnMXFailure>RejectMessage</BehaviorOnMXFailure>"));

    // Update behavior to UseDefaultValue
    srv.form_rpc(
        "ses",
        &format!(
            "Action=SetIdentityMailFromDomain&Identity={}&MailFromDomain={}&\
             BehaviorOnMXFailure=UseDefaultValue",
            enc(&domain),
            enc(&mf_sub)
        ),
    )
    .await;
    let (_, xml3) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityMailFromDomainAttributes&Identities.member.1={}",
                enc(&domain)
            ),
        )
        .await;
    assert!(xml3.contains("<BehaviorOnMXFailure>UseDefaultValue</BehaviorOnMXFailure>"));
}

#[tokio::test]
async fn e2e_881_ses_mail_from_domain_clear_resets_attributes() {
    let srv = TestServer::spawn().await;
    let domain = format!("{}.mfc.test", uid("mfc"));
    srv.form_rpc(
        "ses",
        &format!("Action=VerifyDomainIdentity&Domain={}", enc(&domain)),
    )
    .await;
    srv.form_rpc(
        "ses",
        &format!(
            "Action=SetIdentityMailFromDomain&Identity={}&MailFromDomain=mail.{}",
            enc(&domain),
            enc(&domain)
        ),
    )
    .await;

    // Clear by omitting MailFromDomain
    let (st, _) = srv
        .form_rpc(
            "ses",
            &format!("Action=SetIdentityMailFromDomain&Identity={}", enc(&domain)),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityMailFromDomainAttributes&Identities.member.1={}",
                enc(&domain)
            ),
        )
        .await;
    assert!(xml.contains("<MailFromDomain></MailFromDomain>"));
}

#[tokio::test]
async fn e2e_882_ses_mail_from_domain_multiple_identities_batch_query() {
    let srv = TestServer::spawn().await;
    let d1 = format!("{}.b1.test", uid("d1"));
    let d2 = format!("{}.b2.test", uid("d2"));

    for (d, sub) in [(&d1, "m1"), (&d2, "m2")] {
        srv.form_rpc(
            "ses",
            &format!("Action=VerifyDomainIdentity&Domain={}", enc(d)),
        )
        .await;
        srv.form_rpc(
            "ses",
            &format!(
                "Action=SetIdentityMailFromDomain&Identity={}&MailFromDomain={sub}.{d}",
                enc(d)
            ),
        )
        .await;
    }

    let (st, xml) = srv
        .form_rpc(
            "ses",
            &format!(
                "Action=GetIdentityMailFromDomainAttributes&Identities.member.1={}&Identities.\
                 member.2={}",
                enc(&d1),
                enc(&d2)
            ),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml.contains(&format!("<MailFromDomain>m1.{d1}</MailFromDomain>")));
    assert!(xml.contains(&format!("<MailFromDomain>m2.{d2}</MailFromDomain>")));
}
