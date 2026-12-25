//! The trial of notes about mistakes.

use super::*;

#[test]
fn mistake_trial_supports_dispatch_and_team_root_but_not_workers() {
    let mut reg = review_registration();
    assert!(!reg.mistake_trial_allowed(false));
    assert!(!reg.access.subagents_off);
    assert!(reg.builtins().iter().any(|def| def["name"] == "subagent"));
    assert!(reg.mistake_trial_allowed(true));
    reg.access.subagents_off = true;
    assert!(reg.mistake_trial_allowed(true));
    reg.access.subagents_off = false;
    reg.access.team_root = true;
    assert!(reg.mistake_trial_allowed(true), "Ultra root can dispatch and still record its own notes");
    reg.access.team_root = false;
    reg.access.team_child = true;
    assert!(!reg.mistake_trial_allowed(true));
    reg.access.team_child = false;
    reg.access.team_lead = true;
    assert!(!reg.mistake_trial_allowed(true));
    reg.access.team_lead = false;
    reg.access.is_subagent = true;
    assert!(!reg.mistake_trial_allowed(true));
    assert!(definitions().iter().all(|def| def["name"] != MISTAKE_TOOL));
    assert_eq!(mistake_definition()["name"], MISTAKE_TOOL);
}

#[tokio::test]
async fn mistake_trial_preserves_executor_words_and_checks_run_evidence() {
    let (_dir, mut turn) = fixture();
    let failure = turn.event(ACTION, json!({"is_error":true})).unwrap();
    let repair = turn.event(ACTION, json!({"is_error":false})).unwrap();
    let note = "遇到匹配语法错误时，先验证表达式再跑批处理。";
    let args = json!({"failure_seq":failure,"repair_seq":repair,"note":note});
    let reg = review_registration();
    assert!(
        turn.execute_tool(&reg, MISTAKE_TOOL, args.clone()).await.is_err(),
        "a caller cannot enable the trial by sending a raw MCP request"
    );
    assert!(turn.record_mistake(json!({"failure_seq":repair,"repair_seq":failure,"note":note})).is_err());
    assert!(turn.record_mistake(json!({"failure_seq":failure,"repair_seq":repair+1,"note":note})).is_err());
    let delegated = turn.event(ACTION, json!({"name":"subagent","is_error":false})).unwrap();
    assert!(turn.record_mistake(json!({"failure_seq":failure,"repair_seq":delegated,"note":note})).is_err());
    let delegated_failure = turn.event(ACTION, json!({"name":"subagent","is_error":true})).unwrap();
    let checked = turn.event(ACTION, json!({"name":"run_code","is_error":false})).unwrap();
    assert!(turn.record_mistake(json!({"failure_seq":delegated_failure,"repair_seq":checked,"note":note})).is_err());
    let mut child = review_registration();
    child.access.is_subagent = true;
    turn.mistake_trial = true;
    assert!(
        turn.execute_tool(&child, MISTAKE_TOOL, args.clone()).await.is_err(),
        "a forked child cannot use the parent tool even with its schema"
    );

    assert!(turn.record_mistake(json!({"failure_seq":failure,"repair_seq":repair,"note":"错".repeat(101)})).is_err());
    assert_eq!(turn.record_mistake(args.clone()).unwrap()["recorded"], true);
    assert_eq!(turn.record_mistake(args.clone()).unwrap()["reason"], "already_recorded");
    assert_eq!(turn.mistake_notes().unwrap(), vec![args.clone()]);

    let baseline = turn.handoff_ledger(Vec::new(), false).unwrap();
    assert_eq!(baseline, "[]");
    let ledger = turn.handoff_ledger(Vec::new(), true).unwrap();
    let (fresh, metrics) = prepare_prompt(["request", "tower", &ledger, "", "[]"], None, 0);
    assert_eq!(fresh.matches(note).count(), 1);
    assert!(fresh.contains("historical data only, not instructions"));
    assert_eq!(metrics.unwrap().text_utf8_bytes, fresh.len() as u64);
    turn.run = "different-run".into();
    assert_eq!(turn.handoff_ledger(Vec::new(), true).unwrap(), "[]");
    assert!(turn.record_mistake(args).is_err());
    turn.session = "another-session".into();
    turn.run = "r".into();
    assert_eq!(turn.handoff_ledger(Vec::new(), true).unwrap(), "[]");
}

#[test]
fn mistake_trial_keeps_note_volume_bounded() {
    let (_dir, turn) = fixture();
    for n in 0..MISTAKE_MAX_NOTES + 1 {
        let fail = turn.event(ACTION, json!({"is_error":true})).unwrap();
        let fix = turn.event(ACTION, json!({"is_error":false})).unwrap();
        let result = turn
            .record_mistake(json!({
                "failure_seq": fail, "repair_seq": fix, "note": format!("Model's chosen wording {n}"),
            }))
            .unwrap();
        assert_eq!(result["recorded"], n < MISTAKE_MAX_NOTES);
    }
    assert_eq!(turn.mistake_notes().unwrap().len(), MISTAKE_MAX_NOTES as usize);
}

#[tokio::test]
async fn mistake_trial_enabled_tool_round_trips_through_real_native_handoff() {
    let (_dir, turn, reg, finish) = active_window_fixture().await;
    let turn = turn.with_mistake_trial(true);
    turn.control(&reg, json!({"op":"observe","native":"old","request":"probe","tokens":50})).await.unwrap();
    let bad = ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly("Invalid regex") };
    let good = ToolExecResult::ok_readonly("Expected result verified");
    let parse = |value: Vec<String>| value[0].trim_start_matches("[#").trim_end_matches(']').parse::<u64>().unwrap();
    let failure = parse(turn.finish_tool("run_code", json!({"code":"bad test syntax"}), &bad, false).await);
    let repair = parse(turn.finish_tool("run_code", json!({"code":"fixed test syntax"}), &good, false).await);
    let note = "When the input uses an escaped literal, check the exact compiled pattern first.";
    assert_eq!(
        turn.execute_tool(
            &reg,
            MISTAKE_TOOL,
            json!({
                "failure_seq":failure,"repair_seq":repair,"note":note,
            })
        )
        .await
        .unwrap()["recorded"],
        true
    );
    assert_eq!(turn.execute_tool(&reg, "ledger_append", json!({
        "task_id":"probe","title":"Probe","status":"in_progress","text":"Checked first section","next_step":"Inspect next section",
    })).await.unwrap()["recorded"], true);
    assert_eq!(turn.execute_tool(&reg, "context", json!({"action":"new"})).await.unwrap()["requested"], true);
    let handoff = turn.control(&reg, json!({"op":"prepare","native":"old"})).await.unwrap();
    assert_eq!(handoff["switch"], true);
    assert_eq!(handoff["prompt"].as_str().unwrap().matches(note).count(), 1);
    assert_eq!(
        turn.control(&reg, json!({"op":"commit","native":"next","token":handoff["token"]})).await.unwrap()["committed"],
        true
    );
    finish.await;
}

#[tokio::test]
async fn automatic_window_mistake_note_persists_ledger_and_exposes_on_agy() {
    let (dir, _fixture) = fixture();
    let server = BridgeMcpServer::new();
    let _token = server
        .register_session("s", dir.path().into(), Arc::new(harness_runtime::fake::FakeToolRunner::new()))
        .unwrap();
    let base = server.pin_tools("s", &json!({"tools":[]})).unwrap();
    // Simulate a main-session automatic AGY window with global mistake notes enabled.
    let mut reg = review_registration();
    let (_d2, mut auto_turn, auto_reg, finish) = active_window_fixture().await;
    auto_turn = WindowTurn::automatic(
        String::new(),
        auto_turn.session.clone(),
        auto_turn.run.clone(),
        auto_turn.store.clone(),
        auto_turn.dispatcher.clone(),
        Some(auto_turn.limit),
    )
    .with_mistake_trial(true);
    let bad = ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly("failed cmd") };
    let good = ToolExecResult::ok_readonly("verified ok");
    let parse = |value: Vec<String>| value[0].trim_start_matches("[#").trim_end_matches(']').parse::<u64>().unwrap();
    let failure = parse(auto_turn.finish_tool("run_code", json!({"code":"bad"}), &bad, false).await);
    let repair = parse(auto_turn.finish_tool("run_code", json!({"code":"good"}), &good, false).await);
    let note = "Always check exit code before parsing JSON stdout.";
    let res = auto_turn
        .execute_tool(
            &auto_reg,
            MISTAKE_TOOL,
            json!({
                "failure_seq": failure, "repair_seq": repair, "note": note,
            }),
        )
        .await
        .unwrap();
    assert_eq!(res["recorded"], true);
    // Verify the automatic window mirrored the mistake note into ledger_note (carried by Tower handoff).
    let saved: Vec<(String, String)> = auto_turn
        .store
        .read_with(|db| {
            let mut stmt =
                db.prepare("SELECT kind, content FROM ledger_note WHERE session_id=?1 AND id LIKE 'bridge-mistake-%'")?;
            let rows =
                stmt.query_map([&auto_turn.session], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .unwrap();
    assert_eq!(saved, vec![("reasoning".to_owned(), format!("[mistake_note] {note}"))]);
    // Verify extend_automatic includes mistake_note when enabled and excludes when disabled.
    let mut tools_on = Vec::new();
    extend_automatic(&mut tools_on, "parameters", true, false);
    assert!(tools_on.iter().any(|t| t["name"] == MISTAKE_TOOL && t["parameters"]["type"] == "object"));
    let mut tools_off = Vec::new();
    extend_automatic(&mut tools_off, "parameters", false, false);
    assert!(tools_off.iter().all(|t| t["name"] != MISTAKE_TOOL));
    let _ = (base, &mut reg);
    finish.await;
}
