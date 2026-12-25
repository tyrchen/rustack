//! Suite 01: IAM Entities, Groups, Roles, Instance Profiles, Access Keys, OIDC & Service-Linked
//! Roles (21 tests: e2e_1135..e2e_1155).

use http::StatusCode;

use crate::{
    harness::{TestServer, uid},
    helpers::{iam_rpc, xml_all_tags, xml_tag},
};

const TRUST_POLICY: &str = concat!(
    r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
    r#""Principal":{"Service":"ec2.amazonaws.com"},"Action":"sts:AssumeRole"}]}"#
);
const SIMPLE_POLICY: &str = concat!(
    r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
    r#""Action":"s3:GetObject","Resource":"*"}]}"#
);

#[tokio::test]
async fn e2e_1135_iam_create_user_with_path_tags_and_permissions_boundary() {
    let srv = TestServer::spawn().await;
    let p_name = uid("pb-pol");
    let (st, p_xml) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &p_name), ("PolicyDocument", SIMPLE_POLICY)],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "CreatePolicy: {p_xml}");
    let p_arn = xml_tag(&p_xml, "Arn").unwrap();

    let user = uid("u-path");
    let (st, u_xml) = iam_rpc(
        &srv,
        "CreateUser",
        &[
            ("UserName", &user),
            ("Path", "/eng/backend/"),
            ("PermissionsBoundary", &p_arn),
            ("Tags.member.1.Key", "team"),
            ("Tags.member.1.Value", "core"),
            ("Tags.member.2.Key", "tier"),
            ("Tags.member.2.Value", "1"),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "CreateUser: {u_xml}");
    assert_eq!(xml_tag(&u_xml, "Path").as_deref(), Some("/eng/backend/"));
    assert_eq!(
        xml_tag(&u_xml, "PermissionsBoundaryArn").as_deref(),
        Some(p_arn.as_str())
    );
    assert!(xml_tag(&u_xml, "Arn").unwrap().contains("/eng/backend/"));
    assert!(xml_tag(&u_xml, "UserId").unwrap().starts_with("AIDA"));

    let (st, got) = iam_rpc(&srv, "GetUser", &[("UserName", &user)]).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        xml_tag(&got, "PermissionsBoundaryArn").as_deref(),
        Some(p_arn.as_str())
    );
    assert!(got.contains("<Key>team</Key>") && got.contains("<Value>core</Value>"));
}

#[tokio::test]
async fn e2e_1136_iam_update_user_rename_and_new_path_updates_arn() {
    let srv = TestServer::spawn().await;
    let old_name = uid("old-u");
    let new_name = uid("new-u");
    let (st, _) = iam_rpc(
        &srv,
        "CreateUser",
        &[("UserName", &old_name), ("Path", "/a/")],
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = iam_rpc(
        &srv,
        "UpdateUser",
        &[
            ("UserName", &old_name),
            ("NewUserName", &new_name),
            ("NewPath", "/b/c/"),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Old name no longer exists.
    let (st_old, _) = iam_rpc(&srv, "GetUser", &[("UserName", &old_name)]).await;
    assert_eq!(st_old, StatusCode::NOT_FOUND);

    let (st_new, got) = iam_rpc(&srv, "GetUser", &[("UserName", &new_name)]).await;
    assert_eq!(st_new, StatusCode::OK);
    assert_eq!(xml_tag(&got, "Path").as_deref(), Some("/b/c/"));
    assert!(
        xml_tag(&got, "Arn")
            .unwrap()
            .ends_with(&format!(":user/b/c/{new_name}"))
    );
}

#[tokio::test]
async fn e2e_1137_iam_list_users_path_prefix_and_pagination_marker() {
    let srv = TestServer::spawn().await;
    for i in 0..3 {
        let name = format!("eng-u-{i}-{}", uid("x"));
        let (st, _) = iam_rpc(
            &srv,
            "CreateUser",
            &[("UserName", &name), ("Path", "/eng/")],
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }
    let ops_name = uid("ops-u");
    let (st, _) = iam_rpc(
        &srv,
        "CreateUser",
        &[("UserName", &ops_name), ("Path", "/ops/")],
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Page 1 with PathPrefix=/eng/ and MaxItems=2.
    let (st, p1) = iam_rpc(
        &srv,
        "ListUsers",
        &[("PathPrefix", "/eng/"), ("MaxItems", "2")],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let page1_users = xml_all_tags(&p1, "UserName");
    assert_eq!(page1_users.len(), 2);
    assert_eq!(xml_tag(&p1, "IsTruncated").as_deref(), Some("true"));
    let marker = xml_tag(&p1, "Marker").expect("pagination marker");

    // Page 2 resumes and completes without ops user.
    let (st, p2) = iam_rpc(
        &srv,
        "ListUsers",
        &[
            ("PathPrefix", "/eng/"),
            ("MaxItems", "2"),
            ("Marker", &marker),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let page2_users = xml_all_tags(&p2, "UserName");
    assert_eq!(page2_users.len(), 1);
    assert_eq!(xml_tag(&p2, "IsTruncated").as_deref(), Some("false"));
    assert!(!page1_users.contains(&ops_name) && !page2_users.contains(&ops_name));
}

#[tokio::test]
async fn e2e_1138_iam_delete_user_blocked_by_access_key_group_inline_and_managed_policy() {
    let srv = TestServer::spawn().await;
    let user = uid("u-del");
    let group = uid("g-del");
    let pol = uid("p-del");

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
    let (_, p_xml) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &pol), ("PolicyDocument", SIMPLE_POLICY)],
    )
    .await;
    let p_arn = xml_tag(&p_xml, "Arn").unwrap();

    // Attach managed policy, inline policy, group membership, and access key.
    assert_eq!(
        iam_rpc(
            &srv,
            "AttachUserPolicy",
            &[("UserName", &user), ("PolicyArn", &p_arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "PutUserPolicy",
            &[
                ("UserName", &user),
                ("PolicyName", "inl"),
                ("PolicyDocument", SIMPLE_POLICY),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "AddUserToGroup",
            &[("GroupName", &group), ("UserName", &user)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, ak_xml) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    let ak_id = xml_tag(&ak_xml, "AccessKeyId").unwrap();

    // Blocked by managed policy -> detach -> blocked by inline -> delete -> blocked by group ->
    // remove -> blocked by access key -> delete -> succeeds.
    assert_eq!(
        iam_rpc(&srv, "DeleteUser", &[("UserName", &user)]).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "DetachUserPolicy",
            &[("UserName", &user), ("PolicyArn", &p_arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "DeleteUser", &[("UserName", &user)]).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "DeleteUserPolicy",
            &[("UserName", &user), ("PolicyName", "inl")]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "DeleteUser", &[("UserName", &user)]).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "RemoveUserFromGroup",
            &[("GroupName", &group), ("UserName", &user)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "DeleteUser", &[("UserName", &user)]).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "DeleteAccessKey",
            &[("UserName", &user), ("AccessKeyId", &ak_id)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "DeleteUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn e2e_1139_iam_create_user_validation_rejects_duplicate_invalid_name_and_bad_path() {
    let srv = TestServer::spawn().await;
    let user = uid("u-dup");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    let (st_dup, body_dup) = iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await;
    assert_eq!(st_dup, StatusCode::CONFLICT);
    assert!(body_dup.contains("EntityAlreadyExists"));

    let (st_char, _) = iam_rpc(&srv, "CreateUser", &[("UserName", "bad user!")]).await;
    assert_eq!(st_char, StatusCode::BAD_REQUEST);

    let (st_path, _) = iam_rpc(
        &srv,
        "CreateUser",
        &[("UserName", &uid("u-p")), ("Path", "no-slashes")],
    )
    .await;
    assert_eq!(st_path, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1140_iam_group_crud_update_path_and_non_empty_delete_conflict() {
    let srv = TestServer::spawn().await;
    let grp = uid("g-orig");
    let renamed = uid("g-ren");
    let user = uid("g-mem");

    let (st, c_xml) = iam_rpc(
        &srv,
        "CreateGroup",
        &[("GroupName", &grp), ("Path", "/teams/")],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml_tag(&c_xml, "GroupId").unwrap().starts_with("AGPA"));
    assert_eq!(xml_tag(&c_xml, "Path").as_deref(), Some("/teams/"));

    assert_eq!(
        iam_rpc(
            &srv,
            "UpdateGroup",
            &[
                ("GroupName", &grp),
                ("NewGroupName", &renamed),
                ("NewPath", "/orgs/"),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st, list_xml) = iam_rpc(&srv, "ListGroups", &[("PathPrefix", "/orgs/")]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml_all_tags(&list_xml, "GroupName").contains(&renamed));

    // Add member -> delete group must fail with Conflict until member removed.
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "AddUserToGroup",
            &[("GroupName", &renamed), ("UserName", &user)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "DeleteGroup", &[("GroupName", &renamed)])
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "RemoveUserFromGroup",
            &[("GroupName", &renamed), ("UserName", &user)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "DeleteGroup", &[("GroupName", &renamed)])
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn e2e_1141_iam_group_membership_add_remove_list_groups_for_user_and_get_group_users() {
    let srv = TestServer::spawn().await;
    let user = uid("u-multi");
    let g1 = uid("g-one");
    let g2 = uid("g-two");

    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "CreateGroup", &[("GroupName", &g1)]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "CreateGroup", &[("GroupName", &g2)]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "AddUserToGroup",
            &[("GroupName", &g1), ("UserName", &user)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "AddUserToGroup",
            &[("GroupName", &g2), ("UserName", &user)]
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st, lgu) = iam_rpc(&srv, "ListGroupsForUser", &[("UserName", &user)]).await;
    assert_eq!(st, StatusCode::OK);
    let gnames = xml_all_tags(&lgu, "GroupName");
    assert!(gnames.contains(&g1) && gnames.contains(&g2));

    let (st, gg) = iam_rpc(&srv, "GetGroup", &[("GroupName", &g1)]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml_all_tags(&gg, "UserName").contains(&user));

    assert_eq!(
        iam_rpc(
            &srv,
            "RemoveUserFromGroup",
            &[("GroupName", &g1), ("UserName", &user)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, lgu2) = iam_rpc(&srv, "ListGroupsForUser", &[("UserName", &user)]).await;
    let gnames2 = xml_all_tags(&lgu2, "GroupName");
    assert!(!gnames2.contains(&g1) && gnames2.contains(&g2));
}

#[tokio::test]
async fn e2e_1142_iam_role_create_with_path_description_max_session_and_boundary() {
    let srv = TestServer::spawn().await;
    let p_name = uid("rb-pol");
    let (_, p_xml) = iam_rpc(
        &srv,
        "CreatePolicy",
        &[("PolicyName", &p_name), ("PolicyDocument", SIMPLE_POLICY)],
    )
    .await;
    let p_arn = xml_tag(&p_xml, "Arn").unwrap();

    let role = uid("r-full");
    let (st, r_xml) = iam_rpc(
        &srv,
        "CreateRole",
        &[
            ("RoleName", &role),
            ("Path", "/service/"),
            ("Description", "Worker execution role"),
            ("MaxSessionDuration", "7200"),
            ("AssumeRolePolicyDocument", TRUST_POLICY),
            ("PermissionsBoundary", &p_arn),
            ("Tags.member.1.Key", "env"),
            ("Tags.member.1.Value", "prod"),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "CreateRole: {r_xml}");
    assert!(xml_tag(&r_xml, "RoleId").unwrap().starts_with("AROA"));
    assert_eq!(xml_tag(&r_xml, "Path").as_deref(), Some("/service/"));
    assert_eq!(
        xml_tag(&r_xml, "MaxSessionDuration").as_deref(),
        Some("7200")
    );
    assert_eq!(
        xml_tag(&r_xml, "Description").as_deref(),
        Some("Worker execution role")
    );
    assert_eq!(
        xml_tag(&r_xml, "PermissionsBoundaryArn").as_deref(),
        Some(p_arn.as_str())
    );

    let (st, got) = iam_rpc(&srv, "GetRole", &[("RoleName", &role)]).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_tag(&got, "MaxSessionDuration").as_deref(), Some("7200"));
}

#[tokio::test]
async fn e2e_1143_iam_update_role_description_max_session_and_out_of_range_rejected() {
    let srv = TestServer::spawn().await;
    let role = uid("r-upd");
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
            "UpdateRole",
            &[
                ("RoleName", &role),
                ("Description", "Updated desc"),
                ("MaxSessionDuration", "14400"),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, got) = iam_rpc(&srv, "GetRole", &[("RoleName", &role)]).await;
    assert_eq!(
        xml_tag(&got, "Description").as_deref(),
        Some("Updated desc")
    );
    assert_eq!(
        xml_tag(&got, "MaxSessionDuration").as_deref(),
        Some("14400")
    );

    // Below 3600 and above 43200 must be rejected.
    assert_eq!(
        iam_rpc(
            &srv,
            "UpdateRole",
            &[("RoleName", &role), ("MaxSessionDuration", "3599")]
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "UpdateRole",
            &[("RoleName", &role), ("MaxSessionDuration", "43201")]
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1144_iam_update_assume_role_policy_and_invalid_json_rejected() {
    let srv = TestServer::spawn().await;
    let role = uid("r-trust");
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

    let new_trust = concat!(
        r#"{"Version":"2012-10-17","Statement":[{"Effect":"Allow","#,
        r#""Principal":{"Service":"lambda.amazonaws.com"},"Action":"sts:AssumeRole"}]}"#
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "UpdateAssumeRolePolicy",
            &[("RoleName", &role), ("PolicyDocument", new_trust)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, got) = iam_rpc(&srv, "GetRole", &[("RoleName", &role)]).await;
    let doc_enc = xml_tag(&got, "AssumeRolePolicyDocument").unwrap();
    assert!(doc_enc.contains("lambda.amazonaws.com"));

    let (st_bad, _) = iam_rpc(
        &srv,
        "UpdateAssumeRolePolicy",
        &[("RoleName", &role), ("PolicyDocument", "{not-json")],
    )
    .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1145_iam_list_roles_path_prefix_pagination_and_delete_conflict_with_policies() {
    let srv = TestServer::spawn().await;
    let r1 = uid("r-app1");
    let r2 = uid("r-app2");
    let r_other = uid("r-oth");
    for (r, p) in [(&r1, "/app/"), (&r2, "/app/"), (&r_other, "/sys/")] {
        assert_eq!(
            iam_rpc(
                &srv,
                "CreateRole",
                &[
                    ("RoleName", r),
                    ("Path", p),
                    ("AssumeRolePolicyDocument", TRUST_POLICY),
                ]
            )
            .await
            .0,
            StatusCode::OK
        );
    }

    let (st, p1) = iam_rpc(
        &srv,
        "ListRoles",
        &[("PathPrefix", "/app/"), ("MaxItems", "1")],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_all_tags(&p1, "RoleName").len(), 1);
    assert_eq!(xml_tag(&p1, "IsTruncated").as_deref(), Some("true"));
    let marker = xml_tag(&p1, "Marker").unwrap();
    let (st, p2) = iam_rpc(
        &srv,
        "ListRoles",
        &[
            ("PathPrefix", "/app/"),
            ("MaxItems", "1"),
            ("Marker", &marker),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_all_tags(&p2, "RoleName").len(), 1);
    assert!(!p1.contains(&r_other) && !p2.contains(&r_other));

    // Inline policy blocks DeleteRole until removed.
    assert_eq!(
        iam_rpc(
            &srv,
            "PutRolePolicy",
            &[
                ("RoleName", &r1),
                ("PolicyName", "rp"),
                ("PolicyDocument", SIMPLE_POLICY),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "DeleteRole", &[("RoleName", &r1)]).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "DeleteRolePolicy",
            &[("RoleName", &r1), ("PolicyName", "rp")]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(&srv, "DeleteRole", &[("RoleName", &r1)]).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn e2e_1146_iam_instance_profile_crud_add_remove_role_and_list_for_role() {
    let srv = TestServer::spawn().await;
    let role = uid("ip-role");
    let ip = uid("ip-prof");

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
    let (st, c_xml) = iam_rpc(
        &srv,
        "CreateInstanceProfile",
        &[("InstanceProfileName", &ip), ("Path", "/ec2/")],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        xml_tag(&c_xml, "InstanceProfileId")
            .unwrap()
            .starts_with("AIPA")
    );

    assert_eq!(
        iam_rpc(
            &srv,
            "AddRoleToInstanceProfile",
            &[("InstanceProfileName", &ip), ("RoleName", &role)]
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st, got) = iam_rpc(&srv, "GetInstanceProfile", &[("InstanceProfileName", &ip)]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml_all_tags(&got, "RoleName").contains(&role));

    let (st, lfr) = iam_rpc(&srv, "ListInstanceProfilesForRole", &[("RoleName", &role)]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml_all_tags(&lfr, "InstanceProfileName").contains(&ip));

    let (st, list_all) = iam_rpc(&srv, "ListInstanceProfiles", &[("PathPrefix", "/ec2/")]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml_all_tags(&list_all, "InstanceProfileName").contains(&ip));

    assert_eq!(
        iam_rpc(
            &srv,
            "RemoveRoleFromInstanceProfile",
            &[("InstanceProfileName", &ip), ("RoleName", &role)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "DeleteInstanceProfile",
            &[("InstanceProfileName", &ip)]
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn e2e_1147_iam_instance_profile_max_one_role_limit_and_delete_conflict() {
    let srv = TestServer::spawn().await;
    let r1 = uid("ipr1");
    let r2 = uid("ipr2");
    let ip = uid("ip-lim");
    for r in [&r1, &r2] {
        assert_eq!(
            iam_rpc(
                &srv,
                "CreateRole",
                &[("RoleName", r), ("AssumeRolePolicyDocument", TRUST_POLICY)]
            )
            .await
            .0,
            StatusCode::OK
        );
    }
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateInstanceProfile",
            &[("InstanceProfileName", &ip)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "AddRoleToInstanceProfile",
            &[("InstanceProfileName", &ip), ("RoleName", &r1)]
        )
        .await
        .0,
        StatusCode::OK
    );

    // Adding a second distinct role hits LimitExceeded (409).
    let (st_lim, body_lim) = iam_rpc(
        &srv,
        "AddRoleToInstanceProfile",
        &[("InstanceProfileName", &ip), ("RoleName", &r2)],
    )
    .await;
    assert_eq!(st_lim, StatusCode::CONFLICT);
    assert!(body_lim.contains("LimitExceeded"));

    // Deleting instance profile while role attached must fail with Conflict.
    assert_eq!(
        iam_rpc(
            &srv,
            "DeleteInstanceProfile",
            &[("InstanceProfileName", &ip)]
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn e2e_1148_iam_instance_profile_tag_untag_and_list_tags() {
    let srv = TestServer::spawn().await;
    let ip = uid("ip-tag");
    assert_eq!(
        iam_rpc(
            &srv,
            "CreateInstanceProfile",
            &[("InstanceProfileName", &ip)]
        )
        .await
        .0,
        StatusCode::OK
    );

    assert_eq!(
        iam_rpc(
            &srv,
            "TagInstanceProfile",
            &[
                ("InstanceProfileName", &ip),
                ("Tags.member.1.Key", "env"),
                ("Tags.member.1.Value", "staging"),
                ("Tags.member.2.Key", "owner"),
                ("Tags.member.2.Value", "sec"),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st, lt) = iam_rpc(
        &srv,
        "ListInstanceProfileTags",
        &[("InstanceProfileName", &ip)],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(lt.contains("<Key>env</Key>") && lt.contains("<Value>staging</Value>"));
    assert!(lt.contains("<Key>owner</Key>"));

    assert_eq!(
        iam_rpc(
            &srv,
            "UntagInstanceProfile",
            &[("InstanceProfileName", &ip), ("TagKeys.member.1", "owner"),]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, lt2) = iam_rpc(
        &srv,
        "ListInstanceProfileTags",
        &[("InstanceProfileName", &ip)],
    )
    .await;
    assert!(lt2.contains("<Key>env</Key>") && !lt2.contains("<Key>owner</Key>"));
}

#[tokio::test]
async fn e2e_1149_iam_access_key_max_two_per_user_limit_enforced() {
    let srv = TestServer::spawn().await;
    let user = uid("u-aklim");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );

    let (st1, ak1_xml) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    assert_eq!(st1, StatusCode::OK);
    let ak1 = xml_tag(&ak1_xml, "AccessKeyId").unwrap();
    assert!(ak1.starts_with("AKIA"));

    let (st2, ak2_xml) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    assert_eq!(st2, StatusCode::OK);
    let ak2 = xml_tag(&ak2_xml, "AccessKeyId").unwrap();
    assert_ne!(ak1, ak2);

    // Third key must fail with LimitExceeded.
    let (st3, body3) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    assert_eq!(st3, StatusCode::CONFLICT);
    assert!(body3.contains("LimitExceeded"));

    // Deleting one frees a slot for a new key.
    assert_eq!(
        iam_rpc(
            &srv,
            "DeleteAccessKey",
            &[("UserName", &user), ("AccessKeyId", &ak1)]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st4, _) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    assert_eq!(st4, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1150_iam_access_key_update_status_inactive_active_and_invalid_status_rejected() {
    let srv = TestServer::spawn().await;
    let user = uid("u-akst");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    let (_, ak_xml) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    let ak = xml_tag(&ak_xml, "AccessKeyId").unwrap();
    assert_eq!(xml_tag(&ak_xml, "Status").as_deref(), Some("Active"));

    assert_eq!(
        iam_rpc(
            &srv,
            "UpdateAccessKey",
            &[
                ("UserName", &user),
                ("AccessKeyId", &ak),
                ("Status", "Inactive"),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, listed) = iam_rpc(&srv, "ListAccessKeys", &[("UserName", &user)]).await;
    assert_eq!(xml_tag(&listed, "Status").as_deref(), Some("Inactive"));

    assert_eq!(
        iam_rpc(
            &srv,
            "UpdateAccessKey",
            &[
                ("UserName", &user),
                ("AccessKeyId", &ak),
                ("Status", "Active"),
            ]
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, listed2) = iam_rpc(&srv, "ListAccessKeys", &[("UserName", &user)]).await;
    assert_eq!(xml_tag(&listed2, "Status").as_deref(), Some("Active"));

    let (st_bad, _) = iam_rpc(
        &srv,
        "UpdateAccessKey",
        &[
            ("UserName", &user),
            ("AccessKeyId", &ak),
            ("Status", "Revoked"),
        ],
    )
    .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1151_iam_get_access_key_last_used_and_missing_key_error() {
    let srv = TestServer::spawn().await;
    let user = uid("u-last");
    assert_eq!(
        iam_rpc(&srv, "CreateUser", &[("UserName", &user)]).await.0,
        StatusCode::OK
    );
    let (_, ak_xml) = iam_rpc(&srv, "CreateAccessKey", &[("UserName", &user)]).await;
    let ak = xml_tag(&ak_xml, "AccessKeyId").unwrap();

    let (st, lu) = iam_rpc(&srv, "GetAccessKeyLastUsed", &[("AccessKeyId", &ak)]).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_tag(&lu, "UserName").as_deref(), Some(user.as_str()));
    assert!(lu.contains("<AccessKeyLastUsed>"));

    let (st_miss, _) = iam_rpc(
        &srv,
        "GetAccessKeyLastUsed",
        &[("AccessKeyId", "AKIANOTEXISTING00000")],
    )
    .await;
    assert_eq!(st_miss, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1152_iam_oidc_provider_create_get_list_delete_and_duplicate_conflict() {
    let srv = TestServer::spawn().await;
    let host = format!("oidc-{}.example.com", uid("p"));
    let url = format!("https://{host}");
    let thumb = "9e99a48a9960b14926bb7f3b02e22da2b0ab7280";

    let (st, c_xml) = iam_rpc(
        &srv,
        "CreateOpenIDConnectProvider",
        &[
            ("Url", &url),
            ("ClientIDList.member.1", "sts.amazonaws.com"),
            ("ThumbprintList.member.1", thumb),
            ("Tags.member.1.Key", "env"),
            ("Tags.member.1.Value", "ci"),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "CreateOIDC: {c_xml}");
    let arn = xml_tag(&c_xml, "OpenIDConnectProviderArn").unwrap();
    assert!(arn.contains(&format!("oidc-provider/{host}")));

    // Duplicate URL must fail with EntityAlreadyExists (409).
    let (st_dup, _) = iam_rpc(
        &srv,
        "CreateOpenIDConnectProvider",
        &[("Url", &url), ("ThumbprintList.member.1", thumb)],
    )
    .await;
    assert_eq!(st_dup, StatusCode::CONFLICT);

    let (st, got) = iam_rpc(
        &srv,
        "GetOpenIDConnectProvider",
        &[("OpenIDConnectProviderArn", &arn)],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(got.contains("sts.amazonaws.com") && got.contains(thumb));

    let (st, list_xml) = iam_rpc(&srv, "ListOpenIDConnectProviders", &[]).await;
    assert_eq!(st, StatusCode::OK);
    assert!(xml_all_tags(&list_xml, "Arn").contains(&arn));

    assert_eq!(
        iam_rpc(
            &srv,
            "DeleteOpenIDConnectProvider",
            &[("OpenIDConnectProviderArn", &arn)]
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        iam_rpc(
            &srv,
            "GetOpenIDConnectProvider",
            &[("OpenIDConnectProviderArn", &arn)]
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn e2e_1153_iam_oidc_provider_validation_requires_thumbprint_and_handles_missing() {
    let srv = TestServer::spawn().await;
    let (st, _) = iam_rpc(
        &srv,
        "CreateOpenIDConnectProvider",
        &[("Url", "https://no-thumb.example.com")],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st_del, _) = iam_rpc(
        &srv,
        "DeleteOpenIDConnectProvider",
        &[(
            "OpenIDConnectProviderArn",
            "arn:aws:iam::000000000000:oidc-provider/does-not-exist",
        )],
    )
    .await;
    assert_eq!(st_del, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn e2e_1154_iam_service_linked_role_create_delete_and_deletion_status() {
    let srv = TestServer::spawn().await;
    let (st, c_xml) = iam_rpc(
        &srv,
        "CreateServiceLinkedRole",
        &[
            ("AWSServiceName", "autoscaling.amazonaws.com"),
            ("Description", "SLR for ASG"),
        ],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "CreateSLR: {c_xml}");
    let role_name = xml_tag(&c_xml, "RoleName").unwrap();
    assert!(role_name.starts_with("AWSServiceRoleFor"));
    assert_eq!(
        xml_tag(&c_xml, "Path").as_deref(),
        Some("/aws-service-role/")
    );

    let (st, d_xml) = iam_rpc(&srv, "DeleteServiceLinkedRole", &[("RoleName", &role_name)]).await;
    assert_eq!(st, StatusCode::OK, "DeleteSLR: {d_xml}");
    let task_id = xml_tag(&d_xml, "DeletionTaskId").unwrap();

    let (st, s_xml) = iam_rpc(
        &srv,
        "GetServiceLinkedRoleDeletionStatus",
        &[("DeletionTaskId", &task_id)],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(xml_tag(&s_xml, "Status").as_deref(), Some("SUCCEEDED"));

    assert_eq!(
        iam_rpc(&srv, "GetRole", &[("RoleName", &role_name)])
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn e2e_1155_iam_delete_service_linked_role_rejects_regular_role() {
    let srv = TestServer::spawn().await;
    let role = uid("reg-role");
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

    let (st, _) = iam_rpc(&srv, "DeleteServiceLinkedRole", &[("RoleName", &role)]).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}
