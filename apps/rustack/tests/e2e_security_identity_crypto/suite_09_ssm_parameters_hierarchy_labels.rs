//! Suite 09: SSM Parameter Store Types, KMS Encryption, AllowedPattern, Selectors,
//! Hierarchy & Pagination, Labels, DescribeParameters Filters & Tags
//! (21 tests: e2e_1303..e2e_1323).

use http::StatusCode;
use serde_json::json;

use crate::harness::{TestServer, uid};

#[tokio::test]
async fn e2e_1303_ssm_put_and_get_string_stringlist_and_securestring_types() {
    let srv = TestServer::spawn().await;
    let p_str = format!("/{}/str", uid("app"));
    let p_list = format!("/{}/list", uid("app"));
    let p_sec = format!("/{}/sec", uid("app"));

    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p_str, "Type": "String", "Value": "hello" })
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p_list, "Type": "StringList", "Value": "a,b,c" })
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p_sec, "Type": "SecureString", "Value": "top-secret" })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (_, g_str) = srv
        .json_rpc("AmazonSSM.GetParameter", &json!({ "Name": p_str }))
        .await;
    assert_eq!(g_str["Parameter"]["Type"], "String");
    assert_eq!(g_str["Parameter"]["Value"], "hello");

    let (_, g_list) = srv
        .json_rpc("AmazonSSM.GetParameter", &json!({ "Name": p_list }))
        .await;
    assert_eq!(g_list["Parameter"]["Type"], "StringList");
    assert_eq!(g_list["Parameter"]["Value"], "a,b,c");

    let (_, g_sec) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": p_sec, "WithDecryption": true }),
        )
        .await;
    assert_eq!(g_sec["Parameter"]["Type"], "SecureString");
    assert_eq!(g_sec["Parameter"]["Value"], "top-secret");
}

#[tokio::test]
async fn e2e_1304_ssm_securestring_with_decryption_false_vs_true_default_and_custom_kms() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let p_def = format!("/{}/defsec", uid("app"));
    let p_cmk = format!("/{}/cmksec", uid("app"));

    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p_def, "Type": "SecureString", "Value": "plain-default" })
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": p_cmk,
                "Type": "SecureString",
                "Value": "plain-cmk",
                "KeyId": kid
            })
        )
        .await
        .0,
        StatusCode::OK
    );

    for (name, expected) in [(&p_def, "plain-default"), (&p_cmk, "plain-cmk")] {
        let (_, enc) = srv
            .json_rpc(
                "AmazonSSM.GetParameter",
                &json!({ "Name": name, "WithDecryption": false }),
            )
            .await;
        assert_ne!(enc["Parameter"]["Value"], expected);

        let (_, dec) = srv
            .json_rpc(
                "AmazonSSM.GetParameter",
                &json!({ "Name": name, "WithDecryption": true }),
            )
            .await;
        assert_eq!(dec["Parameter"]["Value"], expected);
    }
}

#[tokio::test]
async fn e2e_1305_ssm_allowed_pattern_regex_full_match_accepts_and_rejects_partial() {
    let srv = TestServer::spawn().await;
    let name = format!("/{}/semver", uid("app"));

    // Partial match must be rejected because SSM anchors AllowedPattern.
    let (st_bad, err) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": name,
                "Type": "String",
                "Value": "v1.2.3-extra",
                "AllowedPattern": r"[0-9]+\.[0-9]+\.[0-9]+"
            }),
        )
        .await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "ParameterPatternMismatchException");

    // Full match succeeds.
    let (st_ok, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": name,
                "Type": "String",
                "Value": "1.2.3",
                "AllowedPattern": r"[0-9]+\.[0-9]+\.[0-9]+"
            }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);
}

#[tokio::test]
async fn e2e_1306_ssm_allowed_pattern_invalid_regex_rejected() {
    let srv = TestServer::spawn().await;
    let (st, err) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": format!("/{}/badre", uid("app")),
                "Type": "String",
                "Value": "abc",
                "AllowedPattern": "[unclosed("
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "InvalidAllowedPatternException");
}

#[tokio::test]
async fn e2e_1307_ssm_put_parameter_overwrite_increments_version_and_preserves_history() {
    let srv = TestServer::spawn().await;
    let name = format!("/{}/ver", uid("app"));

    let (st1, p1) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "one", "Description": "d1" }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(p1["Version"], 1);

    let (st_dup, err) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "two", "Overwrite": false }),
        )
        .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "ParameterAlreadyExists");

    let (st2, p2) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": name,
                "Type": "String",
                "Value": "two",
                "Description": "d2",
                "Overwrite": true
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(p2["Version"], 2);

    let (_, h) = srv
        .json_rpc("AmazonSSM.GetParameterHistory", &json!({ "Name": name }))
        .await;
    let entries = h["Parameters"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["Value"], "one");
    assert_eq!(entries[1]["Value"], "two");
    assert_eq!(entries[1]["Description"], "d2");
}

#[tokio::test]
async fn e2e_1308_ssm_put_parameter_data_type_tier_description_and_reserved_prefix_rejected() {
    let srv = TestServer::spawn().await;
    let name = format!("/{}/meta", uid("app"));
    let (st, put) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": name,
                "Type": "String",
                "Value": "ami-0123456789abcdef0",
                "DataType": "aws:ec2:image",
                "Tier": "Advanced",
                "Description": "Golden AMI"
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(put["Tier"], "Advanced");

    let (_, got) = srv
        .json_rpc("AmazonSSM.GetParameter", &json!({ "Name": name }))
        .await;
    assert_eq!(got["Parameter"]["DataType"], "aws:ec2:image");

    // Reserved prefixes /aws/... and /ssm/... must be rejected.
    for reserved in ["/aws/my-param", "/ssm/my-param", "AWS-something"] {
        let (st_r, _) = srv
            .json_rpc(
                "AmazonSSM.PutParameter",
                &json!({ "Name": reserved, "Type": "String", "Value": "x" }),
            )
            .await;
        assert_eq!(st_r, StatusCode::BAD_REQUEST, "reserved {reserved}");
    }
}

#[tokio::test]
async fn e2e_1309_ssm_put_parameter_hierarchy_depth_15_accepted_and_16_rejected() {
    let srv = TestServer::spawn().await;
    let depth15 = "/a/b/c/d/e/f/g/h/i/j/k/l/m/n/o";
    let depth16 = "/a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p";

    let (st_ok, _) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": depth15, "Type": "String", "Value": "deep15" }),
        )
        .await;
    assert_eq!(st_ok, StatusCode::OK);

    let (st_err, err) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": depth16, "Type": "String", "Value": "deep16" }),
        )
        .await;
    assert_eq!(st_err, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "HierarchyLevelLimitExceeded");
}

#[tokio::test]
async fn e2e_1310_ssm_get_parameter_version_and_label_selectors_and_errors() {
    let srv = TestServer::spawn().await;
    let name = format!("/{}/sel", uid("app"));
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "v1" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "v2", "Overwrite": true }),
        )
        .await;
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.LabelParameterVersion",
            &json!({ "Name": name, "ParameterVersion": 1, "Labels": ["stable"] })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st_v1, gv1) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": format!("{name}:1") }),
        )
        .await;
    assert_eq!(st_v1, StatusCode::OK);
    assert_eq!(gv1["Parameter"]["Value"], "v1");

    let (st_lbl, glbl) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": format!("{name}:stable") }),
        )
        .await;
    assert_eq!(st_lbl, StatusCode::OK);
    assert_eq!(glbl["Parameter"]["Value"], "v1");

    // Version 0 and trailing colon rejected.
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": format!("{name}:0") })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": format!("{name}:") })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1311_ssm_get_parameters_mixed_valid_invalid_and_over_10_batch_rejected() {
    let srv = TestServer::spawn().await;
    let p1 = format!("/{}/gp1", uid("app"));
    let p2 = format!("/{}/gp2", uid("app"));
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p1, "Type": "String", "Value": "v1" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p2, "Type": "String", "Value": "v2" }),
        )
        .await;

    let (st, res) = srv
        .json_rpc(
            "AmazonSSM.GetParameters",
            &json!({ "Names": [p1, "/missing/a", p2, "/missing/b"] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["Parameters"].as_array().unwrap().len(), 2);
    let inv = res["InvalidParameters"].as_array().unwrap();
    assert_eq!(inv.len(), 2);
    assert!(inv.contains(&json!("/missing/a")) && inv.contains(&json!("/missing/b")));

    // 11 names exceeds MAX_BATCH_SIZE (10).
    let eleven: Vec<String> = (0..11).map(|i| format!("/p/{i}")).collect();
    let (st_11, _) = srv
        .json_rpc("AmazonSSM.GetParameters", &json!({ "Names": eleven }))
        .await;
    assert_eq!(st_11, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn e2e_1312_ssm_get_parameters_by_path_recursive_false_vs_true() {
    let srv = TestServer::spawn().await;
    let root = format!("/{}", uid("tree"));
    for (suffix, val) in [
        ("direct1", "d1"),
        ("direct2", "d2"),
        ("nested/child1", "c1"),
        ("nested/deep/leaf", "l1"),
    ] {
        assert_eq!(
            srv.json_rpc(
                "AmazonSSM.PutParameter",
                &json!({
                    "Name": format!("{root}/{suffix}"),
                    "Type": "String",
                    "Value": val
                })
            )
            .await
            .0,
            StatusCode::OK
        );
    }

    let (st1, shallow) = srv
        .json_rpc(
            "AmazonSSM.GetParametersByPath",
            &json!({ "Path": root, "Recursive": false }),
        )
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(shallow["Parameters"].as_array().unwrap().len(), 2);

    let (st2, deep) = srv
        .json_rpc(
            "AmazonSSM.GetParametersByPath",
            &json!({ "Path": root, "Recursive": true }),
        )
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(deep["Parameters"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn e2e_1313_ssm_get_parameters_by_path_filters_by_type_key_id_and_with_decryption() {
    let srv = TestServer::spawn().await;
    let (_, k) = srv.json_rpc("TrentService.CreateKey", &json!({})).await;
    let kid = k["KeyMetadata"]["KeyId"].as_str().unwrap().to_owned();
    let root = format!("/{}", uid("flt"));

    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": format!("{root}/plain"), "Type": "String", "Value": "hello" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": format!("{root}/secret"),
                "Type": "SecureString",
                "Value": "my-secret",
                "KeyId": kid
            }),
        )
        .await;

    let (st, filtered) = srv
        .json_rpc(
            "AmazonSSM.GetParametersByPath",
            &json!({
                "Path": root,
                "Recursive": true,
                "WithDecryption": true,
                "ParameterFilters": [
                    { "Key": "Type", "Option": "Equals", "Values": ["SecureString"] },
                    { "Key": "KeyId", "Option": "Equals", "Values": [kid] }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "GetParametersByPath: {filtered}");
    let params = filtered["Parameters"].as_array().unwrap();
    assert_eq!(params.len(), 1);
    assert_eq!(params[0]["Value"], "my-secret");
}

#[tokio::test]
async fn e2e_1314_ssm_get_parameters_by_path_pagination_max_results_next_token() {
    let srv = TestServer::spawn().await;
    let root = format!("/{}", uid("pg"));
    for i in 0..5 {
        let _ = srv
            .json_rpc(
                "AmazonSSM.PutParameter",
                &json!({
                    "Name": format!("{root}/k{i}"),
                    "Type": "String",
                    "Value": format!("v{i}")
                }),
            )
            .await;
    }

    let mut seen = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0;
    loop {
        let req = match &token {
            Some(t) => json!({ "Path": root, "MaxResults": 2, "NextToken": t }),
            None => json!({ "Path": root, "MaxResults": 2 }),
        };
        let (st, resp) = srv.json_rpc("AmazonSSM.GetParametersByPath", &req).await;
        assert_eq!(st, StatusCode::OK);
        pages += 1;
        for p in resp["Parameters"].as_array().unwrap() {
            seen.push(p["Name"].as_str().unwrap().to_owned());
        }
        token = resp["NextToken"].as_str().map(str::to_owned);
        if token.is_none() {
            break;
        }
    }
    assert_eq!(seen.len(), 5);
    assert!(pages >= 3);
}

#[tokio::test]
async fn e2e_1315_ssm_get_parameter_history_pagination_and_version_metadata() {
    let srv = TestServer::spawn().await;
    let name = format!("/{}/hist", uid("app"));
    for i in 1..=5 {
        assert_eq!(
            srv.json_rpc(
                "AmazonSSM.PutParameter",
                &json!({
                    "Name": name,
                    "Type": "String",
                    "Value": format!("val-{i}"),
                    "Description": format!("desc-{i}"),
                    "Overwrite": i > 1
                })
            )
            .await
            .0,
            StatusCode::OK
        );
    }

    let mut versions = Vec::new();
    let mut token: Option<String> = None;
    loop {
        let req = match &token {
            Some(t) => json!({ "Name": name, "MaxResults": 2, "NextToken": t }),
            None => json!({ "Name": name, "MaxResults": 2 }),
        };
        let (st, resp) = srv.json_rpc("AmazonSSM.GetParameterHistory", &req).await;
        assert_eq!(st, StatusCode::OK);
        for p in resp["Parameters"].as_array().unwrap() {
            versions.push(p["Version"].as_i64().unwrap());
        }
        token = resp["NextToken"].as_str().map(str::to_owned);
        if token.is_none() {
            break;
        }
    }
    assert_eq!(versions, vec![1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn e2e_1316_ssm_label_parameter_version_move_between_versions_and_unlabel() {
    let srv = TestServer::spawn().await;
    let name = format!("/{}/lbl", uid("app"));
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "first" }),
        )
        .await;
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "second", "Overwrite": true }),
        )
        .await;

    // Label v1 as "live", then move "live" to v2.
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.LabelParameterVersion",
            &json!({ "Name": name, "ParameterVersion": 1, "Labels": ["live"] })
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.LabelParameterVersion",
            &json!({ "Name": name, "ParameterVersion": 2, "Labels": ["live"] })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (_, got) = srv
        .json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": format!("{name}:live") }),
        )
        .await;
    assert_eq!(got["Parameter"]["Value"], "second");
    assert_eq!(got["Parameter"]["Version"], 2);

    // Unlabel removes "live" so lookup fails.
    let (st_u, unl) = srv
        .json_rpc(
            "AmazonSSM.UnlabelParameterVersion",
            &json!({ "Name": name, "ParameterVersion": 2, "Labels": ["live"] }),
        )
        .await;
    assert_eq!(st_u, StatusCode::OK);
    assert_eq!(unl["RemovedLabels"], json!(["live"]));

    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.GetParameter",
            &json!({ "Name": format!("{name}:live") })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1317_ssm_label_parameter_version_max_10_labels_and_invalid_label_rejected() {
    let srv = TestServer::spawn().await;
    let name = format!("/{}/maxlbl", uid("app"));
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "v" }),
        )
        .await;

    let ten: Vec<String> = (0..10).map(|i| format!("lbl-{i}")).collect();
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.LabelParameterVersion",
            &json!({ "Name": name, "ParameterVersion": 1, "Labels": ten })
        )
        .await
        .0,
        StatusCode::OK
    );

    // 11th label exceeds MAX_LABELS_PER_VERSION (10).
    let (st_11, err_11) = srv
        .json_rpc(
            "AmazonSSM.LabelParameterVersion",
            &json!({ "Name": name, "ParameterVersion": 1, "Labels": ["lbl-extra"] }),
        )
        .await;
    assert_eq!(st_11, StatusCode::BAD_REQUEST);
    assert_eq!(err_11["__type"], "ParameterVersionLabelLimitExceeded");

    // Invalid labels (digit prefix or aws prefix) reported in InvalidLabels.
    let name2 = format!("/{}/invlbl", uid("app"));
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name2, "Type": "String", "Value": "v" }),
        )
        .await;
    let (st_inv, res_inv) = srv
        .json_rpc(
            "AmazonSSM.LabelParameterVersion",
            &json!({
                "Name": name2,
                "ParameterVersion": 1,
                "Labels": ["1digit", "aws-bad", "good-lbl"]
            }),
        )
        .await;
    assert_eq!(st_inv, StatusCode::OK);
    let invalid = res_inv["InvalidLabels"].as_array().unwrap();
    assert!(invalid.contains(&json!("1digit")) && invalid.contains(&json!("aws-bad")));
}

#[tokio::test]
async fn e2e_1318_ssm_describe_parameters_filters_name_type_path_tier_label_and_tag() {
    let srv = TestServer::spawn().await;
    let root = format!("/{}", uid("desc"));
    let p_target = format!("{root}/sub/target");
    let p_other = format!("{root}/other");

    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": p_target,
                "Type": "String",
                "Value": "v",
                "Tier": "Advanced",
                "Tags": [{ "Key": "role", "Value": "primary" }]
            })
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.LabelParameterVersion",
            &json!({ "Name": p_target, "ParameterVersion": 1, "Labels": ["canary"] })
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": p_other, "Type": "StringList", "Value": "a,b" })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st, res) = srv
        .json_rpc(
            "AmazonSSM.DescribeParameters",
            &json!({
                "ParameterFilters": [
                    { "Key": "Path", "Option": "Recursive", "Values": [root] },
                    { "Key": "Type", "Option": "Equals", "Values": ["String"] },
                    { "Key": "Tier", "Option": "Equals", "Values": ["Advanced"] },
                    { "Key": "Label", "Option": "Equals", "Values": ["canary"] },
                    { "Key": "tag:role", "Option": "Equals", "Values": ["primary"] }
                ]
            }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "DescribeParameters: {res}");
    let params = res["Parameters"].as_array().unwrap();
    assert_eq!(params.len(), 1);
    assert_eq!(params[0]["Name"], p_target);
}

#[tokio::test]
async fn e2e_1319_ssm_describe_parameters_invalid_filter_key_option_value_rejected() {
    let srv = TestServer::spawn().await;
    // Unknown filter key.
    let (st1, e1) = srv
        .json_rpc(
            "AmazonSSM.DescribeParameters",
            &json!({
                "ParameterFilters": [{ "Key": "UnknownKey", "Values": ["x"] }]
            }),
        )
        .await;
    assert_eq!(st1, StatusCode::BAD_REQUEST);
    assert_eq!(e1["__type"], "InvalidFilterKey");

    // Unsupported option for Type.
    let (st2, e2) = srv
        .json_rpc(
            "AmazonSSM.DescribeParameters",
            &json!({
                "ParameterFilters": [{ "Key": "Type", "Option": "BeginsWith", "Values": ["Str"] }]
            }),
        )
        .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
    assert_eq!(e2["__type"], "InvalidFilterOption");

    // Empty values list.
    let (st3, e3) = srv
        .json_rpc(
            "AmazonSSM.DescribeParameters",
            &json!({
                "ParameterFilters": [{ "Key": "Name", "Option": "Equals", "Values": [] }]
            }),
        )
        .await;
    assert_eq!(st3, StatusCode::BAD_REQUEST);
    assert_eq!(e3["__type"], "InvalidFilterValue");
}

#[tokio::test]
async fn e2e_1320_ssm_delete_parameter_and_missing_parameter_not_found() {
    let srv = TestServer::spawn().await;
    let name = format!("/{}/del", uid("app"));
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "bye" }),
        )
        .await;

    assert_eq!(
        srv.json_rpc("AmazonSSM.DeleteParameter", &json!({ "Name": name }))
            .await
            .0,
        StatusCode::OK
    );

    let (st_g, err_g) = srv
        .json_rpc("AmazonSSM.GetParameter", &json!({ "Name": name }))
        .await;
    assert_eq!(st_g, StatusCode::BAD_REQUEST);
    assert_eq!(err_g["__type"], "ParameterNotFound");

    let (st_d, err_d) = srv
        .json_rpc("AmazonSSM.DeleteParameter", &json!({ "Name": name }))
        .await;
    assert_eq!(st_d, StatusCode::BAD_REQUEST);
    assert_eq!(err_d["__type"], "ParameterNotFound");
}

#[tokio::test]
async fn e2e_1321_ssm_delete_parameters_batch_partial_invalid_and_over_10_rejected() {
    let srv = TestServer::spawn().await;
    let p1 = format!("/{}/bd1", uid("app"));
    let p2 = format!("/{}/bd2", uid("app"));
    for p in [&p1, &p2] {
        let _ = srv
            .json_rpc(
                "AmazonSSM.PutParameter",
                &json!({ "Name": p, "Type": "String", "Value": "v" }),
            )
            .await;
    }

    let (st, resp) = srv
        .json_rpc(
            "AmazonSSM.DeleteParameters",
            &json!({ "Names": [p1, "/nope/x", p2] }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(resp["DeletedParameters"].as_array().unwrap().len(), 2);
    assert_eq!(resp["InvalidParameters"], json!(["/nope/x"]));

    let eleven: Vec<String> = (0..11).map(|i| format!("/d/{i}")).collect();
    assert_eq!(
        srv.json_rpc("AmazonSSM.DeleteParameters", &json!({ "Names": eleven }))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn e2e_1322_ssm_add_list_overwrite_and_remove_tags_on_parameter() {
    let srv = TestServer::spawn().await;
    let name = format!("/{}/tags", uid("app"));
    let _ = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "v" }),
        )
        .await;

    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.AddTagsToResource",
            &json!({
                "ResourceType": "Parameter",
                "ResourceId": name,
                "Tags": [
                    { "Key": "env", "Value": "dev" },
                    { "Key": "app", "Value": "api" }
                ]
            })
        )
        .await
        .0,
        StatusCode::OK
    );
    // Overwrite env tag.
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.AddTagsToResource",
            &json!({
                "ResourceType": "Parameter",
                "ResourceId": name,
                "Tags": [{ "Key": "env", "Value": "prod" }]
            })
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.RemoveTagsFromResource",
            &json!({
                "ResourceType": "Parameter",
                "ResourceId": name,
                "TagKeys": ["app"]
            })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st, list) = srv
        .json_rpc(
            "AmazonSSM.ListTagsForResource",
            &json!({ "ResourceType": "Parameter", "ResourceId": name }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let tags = list["TagList"].as_array().unwrap();
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0]["Key"], "env");
    assert_eq!(tags[0]["Value"], "prod");
}

#[tokio::test]
async fn e2e_1323_ssm_put_parameter_cannot_change_type_on_overwrite() {
    let srv = TestServer::spawn().await;
    let name = format!("/{}/notypechg", uid("app"));
    assert_eq!(
        srv.json_rpc(
            "AmazonSSM.PutParameter",
            &json!({ "Name": name, "Type": "String", "Value": "plain" })
        )
        .await
        .0,
        StatusCode::OK
    );

    let (st, err) = srv
        .json_rpc(
            "AmazonSSM.PutParameter",
            &json!({
                "Name": name,
                "Type": "SecureString",
                "Value": "secret",
                "Overwrite": true
            }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["__type"], "HierarchyTypeMismatch");
}
