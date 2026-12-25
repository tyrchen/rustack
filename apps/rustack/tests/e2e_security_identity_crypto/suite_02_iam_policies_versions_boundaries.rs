//! Suite 02: IAM Managed Policies, Policy Versions, Attachments, Inline Policies, Entity Tagging,
//! Authorization Details & Simulation (21 tests: e2e_1156..e2e_1176).

use http::StatusCode;

use crate::{
    harness::{TestServer, uid},
    helpers::{iam_rpc, xml_all_tags, xml_tag},
};

const TRUST_POLICY: &str = concat!(
    r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
    r#""Principal":{"AWS":"*"},"Action":"sts:AssumeRole"}]}"#
);
const DOC_V1: &str = concat!(
    r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
    r#""Action":"s3:GetObject","Resource":"*"}]}"#
);
const DOC_V2: &str = concat!(
    r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
    r#""Action":"s3:ListBucket","Resource":"*"}]}"#
);

#[tokio::test]
async fn e2e_1156_iam_create_get_policy_with_path_description_and_tags() {
    let srv = TestServer::spawn().await;
    let pname = uid("pol-meta");
    let (st, xml) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[
            ("PolicyName", &pname),
            ("Path", "/security/"),
            ("Description", "Read-only S3 policy"),
            ("PolicyDocument", DOC_V1),
            ("Tags.member.1.Key", "domain"),
            ("Tags.member.1.Value", "storage"),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "CreatePolicy: {xml}");
    let arn = xml_tag(&xml, "Arn").unwrap();
    assert!(arn.contains("/security/"));
    assert_eq!(xml_tag(&xml, "DefaultVersionId").as_deref(), Some("v1"));

    let (st, got) = iam_rpc(&srv, "GetPolicy", &[("PolicyArn", &arn)]).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_tag(&got, "Path").as_deref(), Some("/security/"));
    assert_eq!(
        xml_tag(&got, "Description").as_deref(),
        Some("Read-only S3 policy")
    );
    assert_eq!(xml_tag(&got, "AttachmentCount").as_deref(), Some("0"));
}

#[tokio::test]
async fn e2e_1157_iam_list_policies_scope_local_vs_aws_path_prefix_and_only_attached() {
    let srv = TestServer::spawn().await;
    let p1 = uid("pol-loc1");
    let p2 = uid("pol-loc2");
    let user = uid("u-pollist");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    let (_, x1) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[
            ("PolicyName", &p1),
            ("Path", "/custom/"),
            ("PolicyDocument", DOC_V1),
        ],
    )
    .await;
    let a1 = xml_tag(&x1, "Arn").unwrap();
    let (_, _x2) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[
            ("PolicyName", &p2),
            ("Path", "/other/"),
            ("PolicyDocument", DOC_V1),
        ],
    )
    .await;
    assert_eq!(
        iam_rpc(
            &srv,
            "AttachUserPolicy",
            &[("UserName", &user), ("PolicyArn", &a1)]
        )
        .await
        .0,
        StatusCode::OK
    );

    // Scope=Local + PathPrefix=/custom/ + OnlyAttached=true returns only p1.
    let (st, l_loc) = iam_rpc(
        &srv,
        "ListPolicies",
        &[
            ("Scope", "Local"),
            ("PathPrefix", "/custom/"),
            ("OnlyAttached", "true"),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let names = xml_all_tags(&l_loc, "PolicyName");
    assert_eq!(names, vec![p1.clone()]);

    // Scope=AWS excludes customer-managed policies.
    let (st, l_aws) = iam_rpc(&srv, "ListPolicies", &[("Scope", "AWS")]).await;
    assert_eq!(st, StatusCode::OK);
    let aws_names = xml_all_tags(&l_aws, "PolicyName");
    assert!(!aws_names.contains(&p1) && !aws_names.contains(&p2));
}

#[tokio::test]
async fn e2e_1158_iam_delete_policy_blocked_while_attached_succeeds_after_detach() {
    let srv = TestServer::spawn().await;
    let user = uid("u-dp");
    let pol = uid("p-dp");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)],
    )
    .await;
    let arn = xml_tag(&px, "Arn").unwrap();
    assert_eq!(
        iam_rpc(
            &srv,
            "AttachUserPolicy",
            &[("UserName", &user), ("PolicyArn", &arn)]
        )
        .await
        .0,
        StatusCode::OK
    );

    assert_eq!(
        iam_rpc(&srv, "DeletePolicy", &[("PolicyArn", &arn)])
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "DetachUserPolicy",
            &[("UserName", &user), ("PolicyArn", &arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "DeletePolicy", &[("PolicyArn", &arn)])
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "GetPolicy", &[("PolicyArn", &arn)]).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn e2e_1159_iam_policy_versions_create_v1_through_v5_and_sixth_rejected() {
    let srv = TestServer::spawn().await;
    let pol = uid("p-v5");
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)],
    )
    .await;
    let arn = xml_tag(&px, "Arn").unwrap();

    for expected in ["v2", "v3", "v4", "v5"] {
        let (st, vx) = iam_rpc(
            &srv,
            "CreatePolicyVersion",
            &[("PolicyArn", &arn), ("PolicyDocument", DOC_V2)],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(xml_tag(&vx, "VersionId").as_deref(), Some(expected));
    }

    // 6th version must fail with LimitExceeded.
    let (st6, body6) = iam_rpc(
        &srv,
        "CreatePolicyVersion",
        &[("PolicyArn", &arn), ("PolicyDocument", DOC_V2)],
    )
    .await;
    assert_eq!(st6, StatusCode::CONFLICT);
    assert!(body6.contains("LimitExceeded"));
}

#[tokio::test]
async fn e2e_1160_iam_policy_version_set_default_and_delete_default_version_rejected() {
    let srv = TestServer::spawn().await;
    let pol = uid("p-def");
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)],
    )
    .await;
    let arn = xml_tag(&px, "Arn").unwrap();
    assert_eq!(
        iam_rpc(
            &srv,
            "CreatePolicyVersion",
            &[("PolicyArn", &arn), ("PolicyDocument", DOC_V2)]
        )
        .await
        .0,
        StatusCode::OK
    );

    // Deleting v1 while it is default must fail.
    assert_eq!(
        iam_rpc(
            &srv,
            "DeletePolicyVersion",
            &[("PolicyArn", &arn), ("VersionId", "v1")]
        )
        .await
        .0,
        StatusCode::CONFLICT
    );

    // Switch default to v2 -> now v2 cannot be deleted, but v1 can.
    assert_eq!(
        iam_rpc(
            &srv,
            "SetDefaultPolicyVersion",
            &[("PolicyArn", &arn), ("VersionId", "v2")]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "DeletePolicyVersion",
            &[("PolicyArn", &arn), ("VersionId", "v2")]
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "DeletePolicyVersion",
            &[("PolicyArn", &arn), ("VersionId", "v1")]
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn e2e_1161_iam_policy_version_get_list_and_create_with_set_as_default_true() {
    let srv = TestServer::spawn().await;
    let pol = uid("p-getv");
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)],
    )
    .await;
    let arn = xml_tag(&px, "Arn").unwrap();

    let (st, cv) = iam_rpc(
        &srv,
        "CreatePolicyVersion",
        &[
            ("PolicyArn", &arn),
            ("PolicyDocument", DOC_V2),
            ("SetAsDefault", "true"),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_tag(&cv, "IsDefaultVersion").as_deref(), Some("true"));

    let (st, gv) = iam_rpc(
        &srv,
        "GetPolicyVersion",
        &[("PolicyArn", &arn), ("VersionId", "v2")],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(gv.contains("ListBucket"));

    let (st, lv) = iam_rpc(&srv, "ListPolicyVersions", &[("PolicyArn", &arn)]).await;
    assert_eq!(st, StatusCode::OK);
    let vids = xml_all_tags(&lv, "VersionId");
    assert!(vids.contains(&"v1".to_owned()) && vids.contains(&"v2".to_owned()));
}

#[tokio::test]
async fn e2e_1162_iam_policy_version_delete_non_default_frees_slot_for_v6() {
    let srv = TestServer::spawn().await;
    let pol = uid("p-v6");
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)],
    )
    .await;
    let arn = xml_tag(&px, "Arn").unwrap();
    for _ in 0..4 {
        assert_eq!(
            iam_rpc(
                &srv,
                "CreatePolicyVersion",
                &[("PolicyArn", &arn), ("PolicyDocument", DOC_V2)]
            )
            .await
            .0,
            StatusCode::OK
        );
    }

    // Delete v2, then create v6.
    assert_eq!(
        iam_rpc(
            &srv,
            "DeletePolicyVersion",
            &[("PolicyArn", &arn), ("VersionId", "v2")]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st, v6) = iam_rpc(
        &srv,
        "CreatePolicyVersion",
        &[("PolicyArn", &arn), ("PolicyDocument", DOC_V2)],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_tag(&v6, "VersionId").as_deref(), Some("v6"));
}

#[tokio::test]
async fn e2e_1163_iam_attach_detach_list_policies_on_user_group_and_role() {
    let srv = TestServer::spawn().await;
    let user = uid("u-att");
    let group = uid("g-att");
    let role = uid("r-att");
    let pol = uid("p-att");

    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "CreateGroup", &[("GroupName", &group)])
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateRole",
            &[
                ("RoleName", &role),
                ("AssumeRolePolicyDocument", TRUST_POLICY),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)],
    )
    .await;
    let arn = xml_tag(&px, "Arn").unwrap();

    assert_eq!(
        iam_rpc(
            &srv,
            "AttachUserPolicy",
            &[("UserName", &user), ("PolicyArn", &arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "AttachGroupPolicy",
            &[("GroupName", &group), ("PolicyArn", &arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "AttachRolePolicy",
            &[("RoleName", &role), ("PolicyArn", &arn)]
        )
        .await
        .0,
        StatusCode::OK
    );

    let (_, lu) = iam_rpc(&srv, "ListAttachedUserPolicies", &[("UserName", &user)]).await;
    let (_, lg) = iam_rpc(&srv, "ListAttachedGroupPolicies", &[("GroupName", &group)]).await;
    let (_, lr) = iam_rpc(&srv, "ListAttachedRolePolicies", &[("RoleName", &role)]).await;
    assert!(xml_all_tags(&lu, "PolicyArn").contains(&arn));
    assert!(xml_all_tags(&lg, "PolicyArn").contains(&arn));
    assert!(xml_all_tags(&lr, "PolicyArn").contains(&arn));

    assert_eq!(
        iam_rpc(
            &srv,
            "DetachGroupPolicy",
            &[("GroupName", &group), ("PolicyArn", &arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, lg2) = iam_rpc(&srv, "ListAttachedGroupPolicies", &[("GroupName", &group)]).await;
    assert!(xml_all_tags(&lg2, "PolicyArn").is_empty());
}

#[tokio::test]
async fn e2e_1164_iam_list_entities_for_policy_tracks_users_groups_and_roles() {
    let srv = TestServer::spawn().await;
    let user = uid("u-efp");
    let group = uid("g-efp");
    let role = uid("r-efp");
    let pol = uid("p-efp");

    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "CreateGroup", &[("GroupName", &group)])
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateRole",
            &[
                ("RoleName", &role),
                ("AssumeRolePolicyDocument", TRUST_POLICY),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)],
    )
    .await;
    let arn = xml_tag(&px, "Arn").unwrap();

    for (act, key, val) in [
        ("AttachUserPolicy", "UserName", user.as_str()),
        ("AttachGroupPolicy", "GroupName", group.as_str()),
        ("AttachRolePolicy", "RoleName", role.as_str()),
    ] {
        assert_eq!(
            iam_rpc(&srv, act, &[(key, val), ("PolicyArn", &arn)])
                .await
                .0,
            StatusCode::OK
        );
    }

    let (st, ent) = iam_rpc(&srv, "ListEntitiesForPolicy", &[("PolicyArn", &arn)]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml_all_tags(&ent, "UserName").contains(&user));
    assert!(xml_all_tags(&ent, "GroupName").contains(&group));
    assert!(xml_all_tags(&ent, "RoleName").contains(&role));
}

#[tokio::test]
async fn e2e_1165_iam_inline_user_policy_put_get_overwrite_list_delete() {
    let srv = TestServer::spawn().await;
    let user = uid("u-inl");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );

    assert_eq!(
        iam_rpc(
            &srv,
            "PutUserPolicy",
            &[
                ("UserName", &user),
                ("PolicyName", "p1"),
                ("PolicyDocument", DOC_V1),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st, got) = iam_rpc(
        &srv,
        "GetUserPolicy",
        &[("UserName", &user), ("PolicyName", "p1")],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got.contains("GetObject"));

    // Overwrite inline policy in place.
    assert_eq!(
        iam_rpc(
            &srv,
            "PutUserPolicy",
            &[
                ("UserName", &user),
                ("PolicyName", "p1"),
                ("PolicyDocument", DOC_V2),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, got2) = iam_rpc(
        &srv,
        "GetUserPolicy",
        &[("UserName", &user), ("PolicyName", "p1")],
    )
    .await;
    assert!(got2.contains("ListBucket"));

    let (st, lp) = iam_rpc(&srv, "ListUserPolicies", &[("UserName", &user)]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(lp.contains("<member>p1</member>"));

    assert_eq!(
        iam_rpc(
            &srv,
            "DeleteUserPolicy",
            &[("UserName", &user), ("PolicyName", "p1")]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "GetUserPolicy",
            &[("UserName", &user), ("PolicyName", "p1")]
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn e2e_1166_iam_inline_group_policy_put_get_overwrite_list_delete() {
    let srv = TestServer::spawn().await;
    let group = uid("g-inl");
    assert_eq!(
        iam_rpc(&srv, "CreateGroup", &[("GroupName", &group)])
            .await
            .0,
        StatusCode::OK
    );

    assert_eq!(
        iam_rpc(
            &srv,
            "PutGroupPolicy",
            &[
                ("GroupName", &group),
                ("PolicyName", "gp1"),
                ("PolicyDocument", DOC_V1),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st, got) = iam_rpc(
        &srv,
        "GetGroupPolicy",
        &[("GroupName", &group), ("PolicyName", "gp1")],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got.contains("GetObject"));

    assert_eq!(
        iam_rpc(
            &srv,
            "PutGroupPolicy",
            &[
                ("GroupName", &group),
                ("PolicyName", "gp1"),
                ("PolicyDocument", DOC_V2),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, lp) = iam_rpc(&srv, "ListGroupPolicies", &[("GroupName", &group)]).await;
    assert!(lp.contains("<member>gp1</member>"));

    assert_eq!(
        iam_rpc(
            &srv,
            "DeleteGroupPolicy",
            &[("GroupName", &group), ("PolicyName", "gp1")]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "GetGroupPolicy",
            &[("GroupName", &group), ("PolicyName", "gp1")]
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn e2e_1167_iam_inline_role_policy_put_get_overwrite_list_delete() {
    let srv = TestServer::spawn().await;
    let role = uid("r-inl");
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateRole",
            &[
                ("RoleName", &role),
                ("AssumeRolePolicyDocument", TRUST_POLICY),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );

    assert_eq!(
        iam_rpc(
            &srv,
            "PutRolePolicy",
            &[
                ("RoleName", &role),
                ("PolicyName", "rp1"),
                ("PolicyDocument", DOC_V1),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st, got) = iam_rpc(
        &srv,
        "GetRolePolicy",
        &[("RoleName", &role), ("PolicyName", "rp1")],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got.contains("GetObject"));

    let (_, lr) = iam_rpc(&srv, "ListRolePolicies", &[("RoleName", &role)]).await;
    assert!(lr.contains("<member>rp1</member>"));

    assert_eq!(
        iam_rpc(
            &srv,
            "DeleteRolePolicy",
            &[("RoleName", &role), ("PolicyName", "rp1")]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "GetRolePolicy",
            &[("RoleName", &role), ("PolicyName", "rp1")]
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn e2e_1168_iam_inline_policy_invalid_json_and_missing_entity_errors() {
    let srv = TestServer::spawn().await;
    let user = uid("u-badinl");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "PutUserPolicy",
            &[
                ("UserName", &user),
                ("PolicyName", "bad"),
                ("PolicyDocument", "not-json"),
            ]
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "PutRolePolicy",
            &[
                ("RoleName", "missing-role"),
                ("PolicyName", "p"),
                ("PolicyDocument", DOC_V1),
            ]
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn e2e_1169_iam_user_tag_untag_overwrite_and_list_tags() {
    let srv = TestServer::spawn().await;
    let user = uid("u-tag");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );

    assert_eq!(
        iam_rpc(
            &srv,
            "TagUser",
            &[
                ("UserName", &user),
                ("Tags.member.1.Key", "env"),
                ("Tags.member.1.Value", "dev"),
                ("Tags.member.2.Key", "cost"),
                ("Tags.member.2.Value", "100"),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    // Overwrite env tag.
    assert_eq!(
        iam_rpc(
            &srv,
            "TagUser",
            &[
                ("UserName", &user),
                ("Tags.member.1.Key", "env"),
                ("Tags.member.1.Value", "prod"),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st, lt) = iam_rpc(&srv, "ListUserTags", &[("UserName", &user)]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(lt.contains("<Value>prod</Value>") && !lt.contains("<Value>dev</Value>"));

    assert_eq!(
        iam_rpc(
            &srv,
            "UntagUser",
            &[("UserName", &user), ("TagKeys.member.1", "cost")]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, lt2) = iam_rpc(&srv, "ListUserTags", &[("UserName", &user)]).await;
    assert!(lt2.contains("<Key>env</Key>") && !lt2.contains("<Key>cost</Key>"));
}

#[tokio::test]
async fn e2e_1170_iam_role_tag_untag_overwrite_and_list_tags() {
    let srv = TestServer::spawn().await;
    let role = uid("r-tag");
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateRole",
            &[
                ("RoleName", &role),
                ("AssumeRolePolicyDocument", TRUST_POLICY),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "TagRole",
            &[
                ("RoleName", &role),
                ("Tags.member.1.Key", "svc"),
                ("Tags.member.1.Value", "billing"),
                ("Tags.member.2.Key", "tier"),
                ("Tags.member.2.Value", "gold"),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st, lt) = iam_rpc(&srv, "ListRoleTags", &[("RoleName", &role)]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(lt.contains("<Value>billing</Value>") && lt.contains("<Value>gold</Value>"));

    assert_eq!(
        iam_rpc(
            &srv,
            "UntagRole",
            &[("RoleName", &role), ("TagKeys.member.1", "tier")]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, lt2) = iam_rpc(&srv, "ListRoleTags", &[("RoleName", &role)]).await;
    assert!(lt2.contains("<Key>svc</Key>") && !lt2.contains("<Key>tier</Key>"));
}

#[tokio::test]
async fn e2e_1171_iam_policy_tag_untag_overwrite_and_list_tags() {
    let srv = TestServer::spawn().await;
    let pol = uid("p-tag");
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)],
    )
    .await;
    let arn = xml_tag(&px, "Arn").unwrap();

    assert_eq!(
        iam_rpc(
            &srv,
            "TagPolicy",
            &[
                ("PolicyArn", &arn),
                ("Tags.member.1.Key", "compliance"),
                ("Tags.member.1.Value", "soc2"),
                ("Tags.member.2.Key", "team"),
                ("Tags.member.2.Value", "iam"),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st, lt) = iam_rpc(&srv, "ListPolicyTags", &[("PolicyArn", &arn)]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(lt.contains("<Value>soc2</Value>") && lt.contains("<Value>iam</Value>"));

    assert_eq!(
        iam_rpc(
            &srv,
            "UntagPolicy",
            &[("PolicyArn", &arn), ("TagKeys.member.1", "team")]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, lt2) = iam_rpc(&srv, "ListPolicyTags", &[("PolicyArn", &arn)]).await;
    assert!(lt2.contains("<Key>compliance</Key>") && !lt2.contains("<Key>team</Key>"));
}

#[tokio::test]
async fn e2e_1172_iam_get_account_authorization_details_unfiltered_and_filtered() {
    let srv = TestServer::spawn().await;
    let user = uid("u-aad");
    let group = uid("g-aad");
    let role = uid("r-aad");
    let pol = uid("p-aad");

    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "CreateGroup", &[("GroupName", &group)])
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateRole",
            &[
                ("RoleName", &role),
                ("AssumeRolePolicyDocument", TRUST_POLICY),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "CreatePolicy",
            &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)]
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st, all_xml) = iam_rpc(&srv, "GetAccountAuthorizationDetails", &[]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(all_xml.contains(&user) && all_xml.contains(&group));
    assert!(all_xml.contains(&role) && all_xml.contains(&pol));

    // Filter only User -> excludes Role and Group names.
    let (st, u_only) = iam_rpc(
        &srv,
        "GetAccountAuthorizationDetails",
        &[("Filter.member.1", "User")],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(u_only.contains(&user) && !u_only.contains(&role) && !u_only.contains(&group));
}

#[tokio::test]
async fn e2e_1173_iam_simulate_principal_policy_returns_evaluation_results() {
    let srv = TestServer::spawn().await;
    let user = uid("u-sim");
    let (_, ux) = iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await;
    let u_arn = xml_tag(&ux, "Arn").unwrap();

    let (st, sim) = iam_rpc(
        &srv,
        "SimulatePrincipalPolicy",
        &[
            ("PolicySourceArn", &u_arn),
            ("ActionNames.member.1", "s3:GetObject"),
            ("ActionNames.member.2", "dynamodb:PutItem"),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let eval_actions = xml_all_tags(&sim, "EvalActionName");
    assert_eq!(eval_actions, vec!["s3:GetObject", "dynamodb:PutItem"]);
    assert!(sim.contains("<EvalDecision>"));
}

#[tokio::test]
async fn e2e_1174_iam_simulate_custom_policy_evaluates_multiple_actions() {
    let srv = TestServer::spawn().await;
    let (st, sim) = iam_rpc(
        &srv,
        "SimulateCustomPolicy",
        &[
            ("PolicyInputList.member.1", DOC_V1),
            ("ActionNames.member.1", "s3:GetObject"),
            ("ActionNames.member.2", "kms:Decrypt"),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let eval_actions = xml_all_tags(&sim, "EvalActionName");
    assert_eq!(eval_actions, vec!["s3:GetObject", "kms:Decrypt"]);
    assert_eq!(xml_all_tags(&sim, "EvalDecision").len(), 2);
}

#[tokio::test]
async fn e2e_1175_iam_managed_policy_attachment_count_tracks_attach_and_detach() {
    let srv = TestServer::spawn().await;
    let u1 = uid("u-cnt1");
    let u2 = uid("u-cnt2");
    let pol = uid("p-cnt");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &u1)]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &u2)]).await.0,
        StatusCode::OK
    );
    let (_, px) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)],
    )
    .await;
    let arn = xml_tag(&px, "Arn").unwrap();

    assert_eq!(
        iam_rpc(
            &srv,
            "AttachUserPolicy",
            &[("UserName", &u1), ("PolicyArn", &arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "AttachUserPolicy",
            &[("UserName", &u2), ("PolicyArn", &arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, g1) = iam_rpc(&srv, "GetPolicy", &[("PolicyArn", &arn)]).await;
    assert_eq!(xml_tag(&g1, "AttachmentCount").as_deref(), Some("2"));

    assert_eq!(
        iam_rpc(
            &srv,
            "DetachUserPolicy",
            &[("UserName", &u1), ("PolicyArn", &arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, g2) = iam_rpc(&srv, "GetPolicy", &[("PolicyArn", &arn)]).await;
    assert_eq!(xml_tag(&g2, "AttachmentCount").as_deref(), Some("1"));
}

#[tokio::test]
async fn e2e_1176_iam_create_policy_rejects_malformed_json_and_duplicate_name() {
    let srv = TestServer::spawn().await;
    let pol = uid("p-bad");
    let (st_bad, body_bad) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", "{broken-json")],
    )
    .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);
    assert!(body_bad.contains("MalformedPolicyDocument"));

    assert_eq!(
        iam_rpc(
            &srv,
            "CreatePolicy",
            &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st_dup, body_dup) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", DOC_V1)],
    )
    .await;
    assert_eq!(st_dup, StatusCode::CONFLICT);
    assert!(body_dup.contains("EntityAlreadyExists"));
}
