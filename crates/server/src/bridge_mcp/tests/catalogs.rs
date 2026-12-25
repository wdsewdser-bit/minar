//! The catalogs of a session, and what its tools may do.

use super::*;
use crate::bridge_mcp::catalog::MAX_SESSION_CATALOGS;

#[tokio::test]
async fn pinned_catalog_includes_session_run_code_feature_notes() {
    let srv = BridgeMcpServer::new();
    srv.register_session("extras", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    let desc = |features: &harness_types::HarnessFeatures| {
        let pinned = srv.pin_tools("extras", &harness_types::features::tool_surface_for_features(features)).unwrap();
        pinned.tools.iter().find(|t| t["name"] == "run_code").unwrap()["description"].as_str().unwrap().to_owned()
    };
    let base = harness_types::HarnessFeatures::ultra_saver();
    assert_eq!(desc(&base), harness_types::features::RUN_CODE_DESCRIPTION.trim_end());
    // Feature notes reach the pinned bridge catalog too.
    let mut extras = base.clone();
    extras.receipt_facts = true;
    extras.targeted_verify = true;
    let with_notes = desc(&extras);
    assert!(with_notes.starts_with(&desc(&base)));
    assert!(with_notes.contains("receipt_facts") && with_notes.contains("h.verify_targets"));
}

#[tokio::test]
async fn ultra_team_fork_keeps_sealed_catalog_and_rejects_team_actions() {
    let srv = BridgeMcpServer::new();
    srv.register_session("root", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    let token = srv.register_session("fork", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    srv.update_access("fork", |access| access.disable_subagent = true);
    srv.update_access("fork", |access| access.is_subagent = true);
    let surface = harness_types::features::tool_surface_for_features(&harness_types::HarnessFeatures::ultra_saver());
    srv.update_access("root", |access| (access.team_root, access.team_child, access.team_lead) = (true, false, false));
    let team = srv
        .pin_catalog("root", &surface, CatalogOptions { jobs: true, claude_sdk: true, ..Default::default() })
        .unwrap();
    assert!(team.tools.iter().any(|tool| tool["name"] == "team"));
    assert!(team
        .tools
        .iter()
        .any(|tool| tool["name"] == "subagent" && tool["inputSchema"]["properties"]["team_card"].is_object()));

    srv.adopt_catalog("fork", &team).unwrap();
    let fork = srv.pinned_catalog("fork", &team.id).unwrap();
    assert_eq!(fork.id, team.id);
    assert!(Arc::ptr_eq(&fork.tools, &team.tools));
    let mut headers = HeaderMap::new();
    headers.insert("x-harness-mcp-token", token.parse().unwrap());
    headers.insert("x-harness-mcp-catalog", fork.id.parse().unwrap());
    let Json(catalog) = handle_mcp_catalog(State(srv.inner.clone()), headers.clone()).await.unwrap();
    assert_eq!(serde_json::to_vec(&catalog["tools"]).unwrap(), serde_json::to_vec(&team.tools.as_ref()).unwrap());

    for (tool, arguments) in [
        ("team", json!({"action":"read"})),
        ("subagent", json!({"context":"fresh","task":"synthetic nested dispatch","team_card":{}})),
    ] {
        let (status, Json(result)) = handle_mcp_tool(
            State(srv.inner.clone()),
            headers.clone(),
            Json(McpToolRequest { tool: tool.into(), arguments, call_id: None }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(result["output"].as_str().unwrap().contains("CAPABILITY_UNSUPPORTED"));
    }
}

#[tokio::test]
async fn subagents_feature_off_hides_and_rejects_subagent_tool() {
    let mut classic = harness_types::HarnessFeatures::ultra_saver();
    classic.tool_surface_mode = harness_types::features::ToolSurfaceMode::ClassicTools;
    let srv = BridgeMcpServer::new();
    let token = srv.register_session("s", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    let names = |pinned: &PinnedBridgeCatalog| {
        pinned.tools.iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>()
    };
    let on = srv.pin_tools("s", &harness_types::features::tool_surface_for_features(&classic)).unwrap();
    assert!(names(&on).contains(&"subagent".to_owned()));
    srv.update_access("s", |access| access.subagents_off = true);
    classic.enable_subagents = false;
    let off = srv.pin_tools("s", &harness_types::features::tool_surface_for_features(&classic)).unwrap();
    assert!(!names(&off).contains(&"subagent".to_owned()));
    assert!(names(&off).contains(&"run_code".to_owned()));
    let mut headers = HeaderMap::new();
    headers.insert("x-harness-mcp-token", token.parse().unwrap());
    let (status, _) = handle_mcp_tool(
        State(srv.inner.clone()),
        headers,
        Json(McpToolRequest {
            tool: "subagent".into(),
            arguments: json!({"task":"x","context":"fresh"}),
            call_id: None,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A long session changes its models often. The catalog that a bridge still uses must stay.
#[test]
fn a_catalog_in_use_outlives_the_ones_that_nobody_asks_for() {
    let mut catalogs = BoundedCatalogs::default();
    let catalog = |name: &str| -> Arc<[Value]> { Arc::from(vec![json!({"name": name})]) };
    catalogs.insert("a".into(), catalog("asked by its ID"));
    catalogs.insert("b".into(), catalog("built again"));
    for n in 0..3 * MAX_SESSION_CATALOGS {
        catalogs.insert(format!("other {n}"), catalog("other"));
        assert_eq!(catalogs.get("a").unwrap()[0]["name"], "asked by its ID");
        assert_eq!(catalogs.get_or_insert_with("b".into(), || catalog("lost"))[0]["name"], "built again");
    }
    assert_eq!(catalogs.iter().count(), MAX_SESSION_CATALOGS);
}

#[tokio::test]
async fn catalog_matches_shared_schema_and_applies_session_capabilities() {
    let srv = BridgeMcpServer::new();
    let token = srv.register_session("writable", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    let auth = |token: &str| {
        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-token", token.parse().unwrap());
        headers
    };
    let Json(unpinned) = handle_mcp_catalog(State(srv.inner.clone()), auth(&token)).await.unwrap();
    let fixture: Value = serde_json::from_str(
        &include_str!("../../../../../bridge/mcp/fixtures/tools-list-no-catalog.json")
            .replace("<<HOST_COMMANDS>>", harness_types::features::RUN_CODE_HOST_NOTE),
    )
    .unwrap();
    assert_eq!(unpinned, fixture["result"]);

    srv.update_access("writable", |access| access.browser_enabled = false);
    srv.update_access("writable", |access| access.disable_subagent = true);
    let required = harness_types::features::tool_surface_for_features(&harness_types::HarnessFeatures::ultra_saver());
    let pinned = srv.pin_tools("writable", &required).unwrap();
    let mut headers = auth(&token);
    headers.insert("x-harness-mcp-catalog", pinned.id.parse().unwrap());
    let Json(filtered) = handle_mcp_catalog(State(srv.inner.clone()), headers.clone()).await.unwrap();
    let tools = filtered["tools"].as_array().unwrap();
    // Compact mode does not expose legacy workspace tools.
    assert_eq!(
        tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect::<Vec<_>>(),
        ["report_blocker", "report_safety_block", "ask_parent", "run_code", "report"]
    );
    let mut classic_features = harness_types::HarnessFeatures::ultra_saver();
    classic_features.tool_surface_mode = harness_types::features::ToolSurfaceMode::ClassicTools;
    let classic =
        srv.pin_tools("writable", &harness_types::features::tool_surface_for_features(&classic_features)).unwrap();
    assert_eq!(
        classic.tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect::<Vec<_>>(),
        [
            "read",
            "edit",
            "write",
            "grep",
            "bash",
            "glob",
            "report_blocker",
            "report_safety_block",
            "ask_parent",
            "run_code",
            "report"
        ]
    );
    for tool in tools.iter().chain(classic.tools.iter()).filter(|t| {
        !matches!(t["name"].as_str(), Some("report" | "report_blocker" | "report_safety_block" | "ask_parent"))
    }) {
        assert!(tool["inputSchema"]["properties"]["rationale"]["minLength"].is_null());
        assert_eq!(tool["inputSchema"]["properties"]["rationale"]["type"], "string");
        assert!(!tool["inputSchema"]["required"].as_array().is_some_and(|fields| fields.contains(&json!("rationale"))));
    }
    let report_tool = tools.iter().find(|t| t["name"] == "report").unwrap();
    assert!(report_tool["inputSchema"]["properties"].get("rationale").is_none());
    let rc_tool = tools.iter().find(|t| t["name"] == "run_code").unwrap();
    assert_eq!(rc_tool["inputSchema"], required["tools"][0]["parameters"]);
    assert_eq!(rc_tool["description"], required["tools"][0]["description"]);

    let readonly = srv.register_session("readonly", PathBuf::from("."), Arc::new(EchoToolRunner(Some(false)))).unwrap();
    headers.insert("x-harness-mcp-token", readonly.parse().unwrap());
    assert_eq!(handle_mcp_catalog(State(srv.inner.clone()), headers).await.unwrap_err().0, StatusCode::NOT_FOUND);
    let Json(catalog) = handle_mcp_catalog(State(srv.inner.clone()), auth(&readonly)).await.unwrap();
    let tools = catalog["tools"].as_array().unwrap();
    assert_eq!(
        tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect::<Vec<_>>(),
        ["read", "grep", "glob", "report_blocker", "report_safety_block", "ask_parent", "run_code"]
    );
    assert!(!tools.last().unwrap()["description"].as_str().unwrap().contains("h.session_logs"));
}

#[tokio::test]
async fn retiring_subagent_revokes_tools_but_preserves_the_pinned_keeper_catalog() {
    let srv = BridgeMcpServer::new();
    let sid = "keep-child";
    let token = srv.register_session(sid, PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    srv.update_access(sid, |access| access.is_subagent = true);
    let catalog = srv.pin_tools(sid, &json!({})).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("x-harness-mcp-token", token.parse().unwrap());
    headers.insert("x-harness-mcp-catalog", catalog.id.parse().unwrap());
    let before = authorized_session(&srv.inner, &headers).unwrap();
    srv.retire_subagent_turn(sid);
    assert!(before.turn_cancel.lock().unwrap().is_cancelled());
    let Json(list) = handle_mcp_catalog(State(srv.inner.clone()), headers.clone()).await.unwrap();
    assert_eq!(list["tools"], json!(catalog.tools.as_ref()));
    let (_, Json(denied)) = handle_mcp_tool(
        State(srv.inner.clone()),
        headers.clone(),
        Json(McpToolRequest { tool: "read".into(), arguments: json!({"path":"not-needed"}), call_id: None }),
    )
    .await;
    assert_eq!(denied["output"], "Subagent cancelled");
    srv.unregister_session(sid);
    assert_eq!(handle_mcp_catalog(State(srv.inner.clone()), headers).await.unwrap_err().0, StatusCode::UNAUTHORIZED);
}
