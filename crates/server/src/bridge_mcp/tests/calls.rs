//! The listener, the token of a call, and the reply.

use super::*;
use crate::bridge_mcp::http::{bind_fetch_listener, handle_input_boundary};

#[test]
fn mcp_listener_rebinds_when_fetch_would_reject_the_allocated_port() {
    use std::net::{Ipv4Addr, SocketAddr};
    let mut candidates = [1719, 5060, 10080, 5062, 30000].into_iter();
    let (chosen, addr) = bind_fetch_listener(|| {
        let port = candidates.next().expect("expected an allowed candidate");
        Ok((port, SocketAddr::from((Ipv4Addr::LOCALHOST, port))))
    })
    .unwrap();
    assert_eq!(chosen, 5062);
    assert_eq!(addr.port(), 5062);
    assert_eq!(candidates.next(), Some(30000));
}

#[tokio::test]
async fn report_blocker_stops_native_step_after_recording_the_ok_result() {
    let srv = BridgeMcpServer::new();
    let base_token = srv.register_session("blocked", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    for sdk in [false, true] {
        let actor_cancel = CancellationToken::new();
        let provider_cancel = actor_cancel.child_token();
        let control = Arc::new(harness_runtime::TurnInputControl::default());
        let token = if sdk { "scoped-blocker" } else { &base_token };
        srv.bind_bridge_turn(
            "blocked",
            "run".into(),
            &provider_cancel,
            CancellationToken::new(),
            sdk.then(|| (token.to_owned(), control.clone())),
        );
        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-token", token.parse().unwrap());
        let (status, Json(result)) = handle_mcp_tool(
            State(srv.inner.clone()),
            headers.clone(),
            Json(McpToolRequest {
                tool: "report_blocker".into(),
                arguments: json!({"summary": "No input"}),
                call_id: None,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(result["ok"], true);
        assert_eq!(result["output"], "ok");
        assert!(!actor_cancel.is_cancelled());
        assert_eq!(provider_cancel.is_cancelled(), !sdk);
        if sdk {
            let Json(boundary) = handle_input_boundary(State(srv.inner.clone()), headers).await.unwrap();
            assert_eq!(boundary["waiting"], true);
        }
        let completed = srv.take_completed("blocked");
        assert_eq!(completed[0].2.reported_blocker(), Some("No input"));
    }
}

#[tokio::test]
async fn loopback_rejects_bad_token_and_forwards_allowed_tool() {
    let srv = BridgeMcpServer::new();
    let tok = srv.register_session("s1", PathBuf::from("."), Arc::new(EchoToolRunner::default())).unwrap();
    let (ep, tok2, _) = srv.session_env("s1").unwrap();
    assert_eq!(tok, tok2);
    let addr = ep.strip_prefix("http://").unwrap().strip_suffix("/mcp/tool").unwrap();

    let (st1, _) = raw_post(addr, "wrong-token", r#"{"tool":"read","arguments":{"path":"a.txt"}}"#).await;
    assert_eq!(st1, 401);

    let (st2, body2) = raw_post(addr, &tok, r#"{"tool":"read","arguments":{"path":"Cargo.toml"}}"#).await;
    assert_eq!(st2, 200);
    let body: Value = serde_json::from_str(body2.trim()).unwrap();
    assert_eq!(body["ok"], true);
    assert!(body["output"].as_str().unwrap().contains("Cargo.toml"));
    let (_, a) = raw_post(addr, &tok, r#"{"tool":"read","call_id":"2","arguments":{"path":"a"}}"#).await;
    let (_, b) = raw_post(addr, &tok, r#"{"tool":"read","call_id":"2","arguments":{"path":"b"}}"#).await;
    let parse = |s: &str| {
        let v: Value = serde_json::from_str(s.trim()).unwrap();
        serde_json::from_str::<Value>(v["output"].as_str().unwrap()).unwrap()["call_id"].clone()
    };
    assert_ne!(parse(&a), parse(&b), "MCP-local request ids must not merge persistent cards across turns");
}
