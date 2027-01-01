use super::test_support::{command, Fixture};
use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn report_blocker_dispatch_and_gpt_responses_tool_surface() {
    let f = Fixture::new();
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "create-blocker",
                json!({
                    "workspace_id":"isolated", "policy_id":"auto_approve",
                    "features_override":{"tool_surface_mode":"classic_tools"}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let handle = f.service.ensure_session(&sid).unwrap();
    let summary = "The build needs a signing key; the local config has none.";
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("no-summary"),
            name: "report_blocker".into(),
            input: json!({}),
        }],
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("has-summary"),
            name: "report_blocker".into(),
            input: json!({"summary": summary, "kind": "missing_input"}),
        }],
        vec![ModelEvent::TextDelta { text: "Resumed".into() }],
    ]);

    let outcome = handle.submit_turn(TurnRequest::new("Build the project")).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Failed);
    assert_eq!(outcome.error.as_deref(), Some(format!("needs_human: {summary}").as_str()));
    assert_eq!(outcome.steps_executed, 2);
    assert!(outcome.tool_outputs[0].is_error);
    assert!(outcome.tool_outputs[0].output.contains("requires a non-empty summary"));
    assert_eq!(outcome.tool_outputs[1].output, "ok");
    assert!(!outcome.tool_outputs[1].is_error);

    // The server has already applied its native tool filter. GPT uses the Responses codec.
    let request = f.model.requests.lock().unwrap()[0].clone();
    let wire = harness_providers::ResponsesProvider::new(Default::default()).build_payload(&request).unwrap();
    let schema = wire["tools"].as_array().unwrap().iter().find(|t| t["name"] == "report_blocker").unwrap();
    assert_eq!(schema["type"], "function");
    assert_eq!(schema["parameters"]["required"], json!(["summary"]));
    assert_eq!(
        schema["parameters"]["properties"]["kind"]["enum"],
        json!(["missing_input", "broken_tool", "environment", "other"])
    );

    let next = handle.submit_turn(TurnRequest::new("Here is the missing input")).await.unwrap();
    assert_eq!(next.status, RunStatus::Succeeded);
    assert_eq!(next.assistant_text, "Resumed");
    let follow_up = f.model.requests.lock().unwrap().last().unwrap().clone();
    assert!(follow_up
        .messages
        .iter()
        .flat_map(|m| &m.blocks)
        .any(|block| matches!(block, Block::ToolResult { call_id, content, is_error: false, .. }
            if call_id.as_str() == "has-summary" && test_support::without_number(content) == "ok")));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_window_catalog_ledger_panel_and_automatic_handoff() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let call = |name: &str, input: Value| ModelEvent::ToolCall {
        call_id: CallId::new(format!("test-{name}")),
        name: name.into(),
        input,
    };
    f.model.scripts.lock().unwrap().extend([
        vec![call(
            "ledger_append",
            json!({"task_id":"native-task","title":"Verify",
            "status":"in_progress","text":"compiled","next_step":"CHECK_NEXT_WINDOW"}),
        )],
        vec![ModelEvent::ContextSnapshot { input_tokens: 192_000 }, call("context", json!({"action":"status"}))],
        vec![call("ledger_read", json!({})), call("history", json!({"action":"search","query":"CHECK_NEXT_WINDOW"}))],
        vec![ModelEvent::TextDelta { text: "done".into() }],
    ]);
    let out = handle.submit_turn(TurnRequest::new("Check the build")).await.unwrap();
    assert_eq!(out.status, RunStatus::Succeeded, "{:?}", out.error);
    let result = |name: &str| {
        let tool = out.tool_outputs.iter().find(|t| t.name == name).unwrap();
        assert!(!tool.is_error, "{name}: {}", tool.output);
        serde_json::from_str::<Value>(&tool.output).unwrap()
    };
    assert_eq!(result("ledger_append")["recorded"], true);
    assert_eq!(result("context")["enabled"], true);
    assert_eq!(result("context")["input_tokens"], 192_000);
    assert_eq!(result("ledger_read")["entries"][0]["next_step"], "CHECK_NEXT_WINDOW");
    assert!(result("history")["records"].as_array().is_some_and(|r| !r.is_empty()));
    let panel = f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap();
    assert!(panel["tower_summary"]["notes"].as_array().unwrap().iter().any(|n| n["task_key"] == "native-task"
        && n["status"] == "active"
        && n["content"].as_str().unwrap().contains("CHECK_NEXT_WINDOW")));
    assert!(f.events(&sid, "context.activated").iter().any(|e| e["reason"] == "skeletal_handoff"));
    let requests = f.model.requests.lock().unwrap();
    // The new window's first message carries the ledger, so the system tower does not repeat it.
    assert!(!requests[2].system_layers.join("\n").contains("CHECK_NEXT_WINDOW"));
    let messages = serde_json::to_string(&requests[2].messages).unwrap();
    let (_, ledger) = messages.split_once("Task ledger (latest per task)").expect("ledger section");
    assert!(ledger.contains("CHECK_NEXT_WINDOW"));
    // The prompt's tool list must match the schema actually sent, window tools included.
    for request in requests.iter() {
        let names: Vec<_> =
            request.tools_schema["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"ledger_append"));
        assert!(request.system_layers[0].contains(&format!("[{}]", names.join(", "))), "{}", request.system_layers[0]);
    }
    let anthropic = harness_providers::anthropic::build_anthropic_payload(&requests[0], &Default::default()).unwrap();
    let responses = harness_providers::ResponsesProvider::new(Default::default()).build_payload(&requests[0]).unwrap();
    let chat =
        harness_providers::chat_completions::build_chat_completions_payload(&requests[0], &Default::default()).unwrap();
    let gemini =
        harness_providers::gemini_native::build_gemini_native_payload(&requests[0], &Default::default()).unwrap();
    let functions = Value::Array(chat["tools"].as_array().unwrap().iter().map(|t| t["function"].clone()).collect());
    for (definitions, schema) in [
        (&anthropic["tools"], "input_schema"),
        (&responses["tools"], "parameters"),
        (&functions, "parameters"),
        (&gemini["tools"][0]["functionDeclarations"], "parametersJsonSchema"),
    ] {
        for name in ["context", "ledger_append", "ledger_read", "history"] {
            let tools: Vec<_> = definitions.as_array().unwrap().iter().filter(|t| t["name"] == name).collect();
            assert_eq!(tools.len(), 1, "{schema} {name}");
            assert_eq!(tools[0][schema]["type"], "object");
        }
        assert!(
            definitions.as_array().unwrap().iter().all(|t| t["name"] != "mistake_note"),
            "mistake_note must stay hidden when global switch is off"
        );
    }
}

/// The model of some channels cannot call another tool beside a program, so its programs use the tools of the window.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_notes_its_progress_and_asks_for_a_new_window() {
    let f = Fixture::new();
    let create = command("create", json!({"workspace_id":"isolated", "policy_id":"auto_approve"}));
    let sid = f.service.session_create(&f.admin, create).unwrap()["session_id"].as_str().unwrap().to_owned();
    let handle = f.service.ensure_session(&sid).unwrap();
    let program = |id: &str, options: Value, code: &str| {
        let note = "const note = () => h.ledger_append({task_id:'t', title:'Files', status:'in_progress', \
                    text:'Wrote the file', next_step:'CHECK_NEXT_WINDOW'});";
        let mut input = options;
        input["code"] = json!(format!("{note}\n{code}"));
        vec![ModelEvent::ToolCall { call_id: CallId::new(id), name: "run_code".into(), input }]
    };
    f.model.scripts.lock().unwrap().extend([
        program(
            "late",
            json!({}),
            "await note(); await h.write('a.txt', 'one'); return await h.context({action:'new'});",
        ),
        program(
            "noted",
            json!({}),
            "await h.write('b.txt', 'two');
             const entry = await note();
             const { entries } = await h.ledger_read();
             const { records } = await h.history({action:'search', query:'CHECK_NEXT_WINDOW'});
             const status = await h.context({action:'status'});
             const asked = await h.context({action:'new'});
             return [entry.recorded, entries[0].next_step, records.length > 0, status.ledger_fresh, asked.requested];",
        ),
        vec![ModelEvent::TextDelta { text: "done".into() }],
    ]);
    let out = handle.submit_turn(TurnRequest::new("Write the files")).await.unwrap();
    assert_eq!(out.status, RunStatus::Succeeded, "{:?}", out.error);
    let value = |at: usize| {
        let result = &out.tool_outputs[at];
        assert!(!result.is_error, "{}", result.output);
        serde_json::from_str::<Value>(&result.output).unwrap()["value"].take()
    };
    assert_eq!(value(0)["requested"], true);
    assert_eq!(value(1), json!([true, "CHECK_NEXT_WINDOW", true, true, true]));

    let requests = f.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let sent = |at: usize| serde_json::to_string(&requests[at].messages).unwrap();
    // The entry of the first program does not say what the program changed after it.
    assert!(!sent(1).contains("[Harness context handoff") && sent(1).contains("Ledger is stale"), "{}", sent(1));
    assert!(sent(2).contains("[Harness context handoff") && sent(2).contains("CHECK_NEXT_WINDOW"), "{}", sent(2));
    assert_eq!(f.events(&sid, "context.api_window").len(), 1);

    // A program in the background goes on beside the turn, so it does not decide about the window of the turn.
    f.model.scripts.lock().unwrap().extend([
        program(
            "aside",
            json!({"background": true}),
            "await note(); try { return await h.context({action:'new'}); } catch (error) { return error.message; }",
        ),
        vec![ModelEvent::TextDelta { text: "started".into() }],
        vec![ModelEvent::TextDelta { text: "heard of it".into() }],
    ]);
    handle.submit_turn(TurnRequest::new("Go on in the background")).await.unwrap();
    f.until("the end of the program in the background", || {
        let requests = f.model.requests.lock().unwrap();
        requests.iter().any(|request| {
            serde_json::to_string(&request.messages).unwrap().contains("a script in the background cannot ask")
        })
    })
    .await;
    assert_eq!(f.events(&sid, "context.api_window").len(), 1);
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_universal_mistake_note_applies_globally_and_carries_across_handoff() {
    let f = Fixture::new();
    // Create session BEFORE enabling the global switch to verify existing sessions get it immediately.
    let sid = f.create();
    std::fs::write(f.service.resolve_workspace_path("isolated").unwrap().join("ok.txt"), "fixed").unwrap();
    f.service
        .features_set(
            &f.admin,
            command(
                "enable-global-mistake",
                json!({
                    "scope": "machine",
                    "patch": { "enable_mistake_notes": true }
                }),
            ),
        )
        .await
        .unwrap();

    let handle = f.service.ensure_session(&sid).unwrap();
    let call = |id: &str, name: &str, input: Value| ModelEvent::ToolCall {
        call_id: CallId::new(id),
        name: name.into(),
        input,
    };
    f.model.scripts.lock().unwrap().extend([
        // 1. Trigger a failed read and a repaired read so we get real [#seq] evidence.
        vec![call("fail-read", "read", json!({"path":"missing-file.txt"}))],
        vec![call("ok-read", "read", json!({"path":"ok.txt"}))],
        vec![ModelEvent::TextDelta { text: "verified".into() }],
    ]);
    let out1 = handle.submit_turn(TurnRequest::new("Check files")).await.unwrap();
    assert_eq!(out1.status, RunStatus::Succeeded, "{:?}", out1.error);
    let first_req = f.model.requests.lock().unwrap()[0].clone();
    let responses = harness_providers::ResponsesProvider::new(Default::default()).build_payload(&first_req).unwrap();
    assert!(
        responses["tools"].as_array().unwrap().iter().any(|t| t["name"] == "mistake_note"),
        "mistake_note must be exposed on native/Responses/ChatGPT/Gemini codecs when global switch is on"
    );

    // Now verify same-run evidence isolation on native/ChatGPT/Gemini codecs.
    f.model.requests.lock().unwrap().clear();
    f.model.scripts.lock().unwrap().extend([
        vec![call("f2", "read", json!({"path":"nope.txt"}))],
        vec![call("r2", "read", json!({"path":"ok.txt"}))],
        vec![ModelEvent::TextDelta { text: "got seqs".into() }],
    ]);
    let out2 = handle.submit_turn(TurnRequest::new("Trigger evidence seqs")).await.unwrap();
    assert_eq!(out2.status, RunStatus::Succeeded, "{:?}", out2.error);
    let marker = "GLOBAL_MISTAKE_PITFALL_CARRIED_OVER";
    let (fail_seq, fix_seq) = {
        let mut q = f.service.store.read_with(|db| {
            let mut stmt = db.prepare("SELECT seq, json_extract(payload_json,'$.is_error') FROM event WHERE stream_id=?1 AND type='context.bridge_action' ORDER BY seq DESC LIMIT 2")?;
            let rows = stmt.query_map([&sid], |r| Ok((r.get::<_, u64>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        }).unwrap();
        q.reverse();
        assert_eq!(q[0].1, 1);
        assert_eq!(q[1].1, 0);
        (q[0].0, q[1].0)
    };
    // Verify fail_seq/fix_seq from the previous run are rejected in a new run (same-run isolation).
    f.model.requests.lock().unwrap().clear();
    f.model.scripts.lock().unwrap().extend([
        vec![call(
            "bad-cross-run",
            "mistake_note",
            json!({"failure_seq": fail_seq, "repair_seq": fix_seq, "note": marker}),
        )],
        vec![ModelEvent::TextDelta { text: "rejected old run".into() }],
    ]);
    let out3 = handle.submit_turn(TurnRequest::new("Try cross-run seq")).await.unwrap();
    assert!(out3.tool_outputs[0].is_error, "cross-run evidence must be rejected");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_window_responses_history_receipt_can_complete_a_task() {
    let f = Fixture::new();
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "responses".into(),
        base_url: String::new(),
        models: vec!["one".into(), "two".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    let sid = f.service.session_create(&f.admin, command("responses-window", json!({
        "workspace_id":"isolated", "policy_id":"auto_approve", "features_override":{"tool_surface_mode":"classic_tools"}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    std::fs::write(f.service.resolve_workspace_path("isolated").unwrap().join("proof.txt"), "verified-marker").unwrap();
    let handle = f.service.ensure_session(&sid).unwrap();
    let call = |name: &str, input: Value| ModelEvent::ToolCall { call_id: CallId::new(name), name: name.into(), input };
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ContextSnapshot { input_tokens: 150_000 }, call("read", json!({"path":"proof.txt"}))],
        vec![call("history", json!({"action":"search","query":"verified-marker"}))],
        vec![ModelEvent::TextDelta { text: "checked".into() }],
    ]);
    let out = handle.submit_turn(TurnRequest::new("Read proof.txt")).await.unwrap();
    let history: Value = serde_json::from_str(&out.tool_outputs[1].output).unwrap();
    let seq = history["records"][0]["seq"].as_u64().unwrap();
    assert_eq!(history["records"][0]["kind"], "context.bridge_action");
    let request = f.model.requests.lock().unwrap()[1].clone();
    assert_eq!(request.tools_schema["tools"].as_array().unwrap().iter().filter(|t| t["name"] == "history").count(), 1);
    let results = request
        .messages
        .iter()
        .flat_map(|m| &m.blocks)
        .filter_map(|b| match b {
            Block::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(results.contains(&format!("\n[#{seq}]")) && results.contains("No action is needed yet."), "{results}");
    f.model.scripts.lock().unwrap().extend([
        vec![call(
            "ledger_append",
            json!({"task_id":"proof","title":"Check","text":"verified","status":"done","evidence":[seq]}),
        )],
        vec![ModelEvent::TextDelta { text: "done".into() }],
    ]);
    let done = handle.submit_turn(TurnRequest::new("Record the result")).await.unwrap();
    assert!(!done.tool_outputs[0].is_error, "{}", done.tool_outputs[0].output);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_window_hot_blocker_names_running_actor() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "running".into() }]);
    let reply = handle.submit_turn_channel(TurnRequest::new("hold this step")).await.unwrap();
    let blocker = f.service.transient_hot_blocker(&[]).await.unwrap();
    gate.notify_one();
    assert_eq!(reply.await.unwrap().unwrap().status, RunStatus::Succeeded);
    let text = blocker.unwrap();
    assert!(text.contains(&format!("session_id={sid}")) && text.contains("state=Running"), "{text}");
}

// Use the real session actor, gateway and native provider boundary. Model records
// the PreparedRequest; the Anthropic renderer below exposes the actual wire blocks.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn classic_tool_model_view_deduplicates_new_results_and_replays_legacy_bytes() {
    let f = Fixture::new();
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "create-model-view",
                json!({
                    "workspace_id":"isolated", "policy_id":"auto_approve",
                    "features_override":{"tool_surface_mode":"classic_tools", "enable_rationale":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let sample =
        "fn answer() -> u32 {\r\n    // Model-view fixture: preserve indentation and line numbers.\r\n    42\r\n}\r\n";
    std::fs::write(root.join("model-view.rs"), sample).unwrap();
    let (shell, cmd) = if cfg!(windows) {
        ("power_shell", "[Console]::WriteLine('compiled model-view fixture'); [Console]::Error.WriteLine('lint notice from model-view fixture')")
    } else {
        ("sh", "printf '%s\n' 'compiled model-view fixture'; printf '%s\n' 'lint notice from model-view fixture' >&2")
    };
    let read_input = json!({"path":"model-view.rs"});
    let bash_input = json!({"cmd":cmd,"shell":shell});
    f.model.scripts.lock().unwrap().extend([
        vec![
            ModelEvent::ToolCall { call_id: CallId::new("new-read"), name: "read".into(), input: read_input.clone() },
            ModelEvent::ToolCall { call_id: CallId::new("new-bash"), name: "bash".into(), input: bash_input.clone() },
        ],
        vec![ModelEvent::TextDelta { text: "new-results-complete".into() }],
    ]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "model-view-turn",
                json!({
                    "session_id":sid, "skip_prefetch":true, "content":[{"type":"text","text":"Check the fixture."}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "new-results-complete");

    let new_request = f.model.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(new_request.tools_schema["mode"], "classic_tools");
    let new_wire = harness_providers::anthropic::build_anthropic_payload(&new_request, &Default::default()).unwrap();
    let completed = f.events(&sid, "tool.state");
    let mut legacy = Vec::new();
    // The flags of a command that are off, and the references to its stored output.
    let bash_omits = [
        "stdout",
        "stderr",
        "output_ref",
        "compressed",
        "timed_out",
        "cancelled",
        "stdout_truncated",
        "stderr_truncated",
        "stdout_lossy",
        "stderr_lossy",
        "cleanup_incomplete",
    ];
    for (id, name, input, omit) in [
        ("new-read", "read", read_input, &["content", "blake3"][..]),
        ("new-bash", "bash", bash_input, &bash_omits[..]),
    ] {
        let event = completed.iter().find(|e| e["call_id"] == id && e["state"] == "completed").unwrap();
        assert_eq!(event["output_truncated"], false);
        assert!(event["display"]["body"].is_string());
        let raw_text = event["output"].as_str().unwrap();
        let mut expected: Value = serde_json::from_str(raw_text).unwrap();
        if name == "read" {
            assert_eq!(expected["content"], sample);
            assert_eq!(expected["numbered_content"], "1: fn answer() -> u32 {\n2:     // Model-view fixture: preserve indentation and line numbers.\n3:     42\n4: }");
        } else {
            assert_eq!(expected["status"], "succeeded");
            assert_eq!(expected["compressed"], false);
            assert_eq!(expected.get("output_meta_ref"), None, "the output is complete");
            assert!(expected["stdout"].as_str().unwrap().contains("compiled model-view fixture"));
            assert!(expected["stderr"].as_str().unwrap().contains("lint notice from model-view fixture"));
            assert!(expected["output"]
                .as_str()
                .unwrap()
                .starts_with("compiled model-view fixture\nlint notice from model-view fixture"));
        }
        for key in omit {
            let omitted = expected.as_object_mut().unwrap().remove(*key);
            assert!(omitted.is_some_and(|value| value != true), "{key} must be off, or said elsewhere");
        }
        let block = model_view_wire_block(&new_wire, id);
        let sent_text = block["content"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(test_support::without_number(sent_text)).unwrap(), expected);
        let mut old_block = block.clone();
        old_block["content"] = json!(raw_text);
        // Only the end of a request has it.
        old_block.as_object_mut().unwrap().remove("cache_control");
        eprintln!(
            "model-view {name}: {} -> {} UTF-8 text bytes; {} -> {} wire block bytes",
            raw_text.len(),
            sent_text.len(),
            serde_json::to_vec(&old_block).unwrap().len(),
            serde_json::to_vec(block).unwrap().len()
        );
        legacy.push((id, name, input, raw_text.to_owned(), old_block));
    }

    // Seed a separate pre-upgrade session through the real event/blob format.
    // Its complete legacy tool strings are exactly the old serialization above.
    let old_sid = f.service.session_create(&f.admin, command("create-legacy-model-view", json!({
        "workspace_id":"isolated", "features_override":{"tool_surface_mode":"classic_tools", "enable_rationale":false}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    let uses = legacy
        .iter()
        .map(|(id, name, input, _, _)| Block::ToolUse {
            call_id: CallId::new(*id),
            name: (*name).into(),
            input: input.clone(),
            rationale: None,
        })
        .collect();
    let results = legacy
        .iter()
        .map(|(id, _, _, text, _)| Block::ToolResult {
            call_id: CallId::new(*id),
            content: text.clone(),
            is_error: false,
            images: Vec::new(),
            artifact_ref: None,
        })
        .collect();
    let mut legacy_prefix = Vec::new();
    for (message_id, role, blocks) in [
        ("legacy-user", Role::User, vec![Block::Text { text: "Check the legacy fixture.".into() }]),
        ("legacy-uses", Role::Assistant, uses),
        ("legacy-results", Role::Tool, results),
        ("legacy-answer", Role::Assistant, vec![Block::Text { text: "Legacy run complete.".into() }]),
    ] {
        let msg = Message {
            id: harness_types::MessageId::new(message_id),
            seq: f.seq(&old_sid).parse::<u64>().unwrap() + 1,
            role,
            blocks,
            extracted_notes: Vec::new(),
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::CoreSynthetic,
            is_pinned: false,
            complete: true,
            native_items: Vec::new(),
        };
        let content_ref = f.service.store.put_blob(&serde_json::to_vec(&msg).unwrap(), "application/json").unwrap();
        commit_persistent_event(
            &f.service.dispatcher,
            &old_sid,
            None,
            &PersistentEvent::MessageFinalized {
                message_id: msg.id.clone(),
                role,
                content_ref,
                extracted_notes: Vec::new(),
                finish: "stop".into(),
                complete: true,
            },
        )
        .unwrap();
        legacy_prefix.push(msg);
    }
    let restarted = f.restart();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "replayed-legacy".into() }]);
    restarted
        .turn_send(
            &f.admin,
            command(
                "replay-legacy-model-view",
                json!({
                    "session_id":old_sid, "skip_prefetch":true, "content":[{"type":"text","text":"Continue."}]
                }),
            ),
        )
        .await
        .unwrap();
    f.runs_finish(&old_sid, 1).await;
    assert_eq!(f.finalized(&old_sid).await["text"], "replayed-legacy");
    let replay = f.model.requests.lock().unwrap().last().unwrap().clone();
    let replay_wire = harness_providers::anthropic::build_anthropic_payload(&replay, &Default::default()).unwrap();
    assert!(replay.messages.len() > legacy_prefix.len());
    let mut baseline = replay.clone();
    baseline.messages.splice(..legacy_prefix.len(), legacy_prefix);
    let legacy_wire = harness_providers::anthropic::build_anthropic_payload(&baseline, &Default::default()).unwrap();
    assert_eq!(serde_json::to_vec(&replay_wire).unwrap(), serde_json::to_vec(&legacy_wire).unwrap());
    for (id, name, _, _, old_block) in legacy {
        let old_bytes = serde_json::to_vec(&old_block).unwrap();
        assert_eq!(serde_json::to_vec(model_view_wire_block(&replay_wire, id)).unwrap(), old_bytes);
        eprintln!(
            "model-view legacy {name}: {} wire block bytes unchanged after content_ref recovery",
            old_bytes.len()
        );
    }
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn native_bash_auto_background_job_wakes_model_with_full_output() {
    use std::time::Duration;

    let f = Fixture::new();
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "create-native-job",
                json!({
                    "workspace_id":"isolated", "policy_id":"auto_approve",
                    "features_override":{"tool_surface_mode":"classic_tools", "enable_rationale":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let handle = f.service.ensure_session(&sid).unwrap();
    let jobs = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.jobs.clone();
    let (shell, cmd) = if cfg!(windows) {
        ("power_shell", "for ($i = 0; $i -lt 800; $i++) { if (Test-Path release-native-job) { Write-Output native-job-finished; exit 0 }; Start-Sleep -Milliseconds 25 }; exit 1")
    } else {
        ("sh", "i=0; while [ ! -f release-native-job ]; do i=$((i+1)); [ \"$i\" -lt 800 ] || exit 1; sleep 0.025; done; echo native-job-finished")
    };
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("native-long-bash"),
            name: "bash".into(),
            input: json!({"shell":shell,"cmd":cmd}),
        }],
        vec![ModelEvent::TextDelta { text: "Bash detached.".into() }],
    ]);
    let turn = handle.submit_turn_channel(TurnRequest::new("Run a long native command")).await.unwrap();
    let job = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(job) = jobs.list().into_iter().find(|job| job.pid.is_some()) {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("native bash should start a child");
    assert!(!jobs.is_bridge_background(&job.job_id));
    tokio::time::pause();
    tokio::time::advance(crate::bridge_mcp::jobs::auto_background_after()).await;
    tokio::time::resume();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), turn).await.unwrap().unwrap().unwrap().status,
        RunStatus::Succeeded
    );
    assert!(jobs.is_bridge_background(&job.job_id));
    assert!(jobs.get(&job.job_id).unwrap().pid == job.pid, "promotion must not restart bash");

    let request = f.model.requests.lock().unwrap().last().unwrap().clone();
    let wire = harness_providers::anthropic::build_anthropic_payload(&request, &Default::default()).unwrap();
    let shown = model_view_wire_block(&wire, "native-long-bash")["content"].as_str().unwrap();
    let detached: Value = serde_json::from_str(test_support::without_number(shown)).unwrap();
    assert_eq!(detached["job_id"], job.job_id.as_str());
    assert_eq!(detached["status"], "running");
    let tools = request.tools_schema["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "job"));
    assert!(tools
        .iter()
        .any(|tool| tool["name"] == "bash" && tool["parameters"]["properties"]["background"]["type"] == "boolean"));

    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("native-job-wait"),
            name: "job".into(),
            input: json!({"action":"wait","job_id":job.job_id}),
        }],
        vec![ModelEvent::TextDelta { text: "Received native job output.".into() }],
    ]);
    std::fs::write(root.join("release-native-job"), "").unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(request) = f.model.requests.lock().unwrap().get(3).cloned() {
                let wire =
                    harness_providers::anthropic::build_anthropic_payload(&request, &Default::default()).unwrap();
                let shown = model_view_wire_block(&wire, "native-job-wait")["content"].as_str().unwrap();
                let result: Value = serde_json::from_str(test_support::without_number(shown)).unwrap();
                assert_eq!(result["job"]["state"], "succeeded");
                assert!(result["output"].as_str().unwrap().contains("native-job-finished"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("completion must wake the native model and let it read the result");
    f.shutdown().await;
}

fn model_view_wire_block<'a>(wire: &'a Value, id: &str) -> &'a Value {
    wire["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().into_iter().flatten())
        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == id)
        .unwrap_or_else(|| panic!("missing {id} in {wire}"))
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ptc_run_code_model_view_deduplicates_console_and_return_for_provider() {
    let f = Fixture::new();
    let sid = f.service.session_create(&f.admin, command("create-ptc-model-view", json!({
        "workspace_id":"isolated", "policy_id":"auto_approve",
        "features_override":{"tool_surface_mode":"compact_2", "enable_rationale":false, "compact_edit_ack":true, "object_object_hint":true}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let sample = "fn ptc_answer() -> u32 {
    // PTC model-view fixture: preserve raw access in script.
    77
}
";
    std::fs::write(root.join("ptc-fixture.rs"), sample).unwrap();
    let (shell, cmd) = if cfg!(windows) {
        (
            "power_shell",
            "[Console]::WriteLine('ptc-ok stdout line'); [Console]::Error.WriteLine('ptc-ok stderr notice')",
        )
    } else {
        ("sh", "printf '%s\n' 'ptc-ok stdout line'; printf '%s\n' 'ptc-ok stderr notice' >&2")
    };
    let script = format!(
        r#"
        const r = await h.read("ptc-fixture.rs");
        const b = await h.bash({cmd:?}, {{ shell: {shell:?} }});
        if (!r.content.includes("preserve") || !b.stdout.includes("ptc-ok stdout")) {{
            throw new Error("script must see raw content and stdout");
        }}
        const receipt = await h.write("ptc-out.txt", "written from ptc\n");
        console.log([{{ a: 1 }}, {{ b: 2 }}, {{ c: 3 }}].join("\n"));
        console.log(r);
        console.log({{ bash: b }});
        return {{ read: r, nested: [{{ bash: b }}], receipt }};
        "#
    );
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("ptc-run-1"),
            name: "run_code".into(),
            input: json!({ "code": script }),
        }],
        vec![ModelEvent::TextDelta { text: "ptc-dedupe-done".into() }],
    ]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "ptc-model-view-turn",
                json!({
                    "session_id":sid, "skip_prefetch":true, "content":[{"type":"text","text":"Run PTC fixture."}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "ptc-dedupe-done");

    let req = f.model.requests.lock().unwrap().last().unwrap().clone();
    assert_eq!(req.tools_schema["mode"], "compact_2");
    let wire = harness_providers::anthropic::build_anthropic_payload(&req, &Default::default()).unwrap();
    let block = model_view_wire_block(&wire, "ptc-run-1");
    let sent_text = block["content"].as_str().unwrap();
    let note = |prefix: &str| -> Value {
        let line =
            sent_text.lines().find_map(|l| l.strip_prefix(prefix)).unwrap_or_else(|| panic!("{prefix}: {sent_text}"));
        serde_json::from_str(line).unwrap()
    };
    let value = note("[run_code] return: ");

    assert!(value["read"].get("content").is_none());
    assert!(value["read"]["numbered_content"].as_str().unwrap().contains("ptc_answer"));
    assert!(value["nested"][0]["bash"].get("stdout").is_none());
    assert!(value["nested"][0]["bash"].get("stderr").is_none());
    assert!(value["nested"][0]["bash"]["output"].as_str().unwrap().contains("ptc-ok stdout line"));

    // The log text arrives as printed, not as a JSON string array.
    let body = sent_text.split("\n[run_code] return: ").next().unwrap();
    let rest = body.strip_prefix("[object Object]\n[object Object]\n[object Object]\n").unwrap();
    assert!(rest.contains("hint: [object Object] is 3 times in the output."));
    // A result printed as it is becomes text, one inside another value stays JSON.
    let (file, rest) = rest.split_once("\n4: }\n").unwrap();
    assert!(
        file.starts_with("ptc-fixture.rs 1-4/4 rev ") && file.contains("\n1: fn ptc_answer() -> u32 {\n"),
        "{file}"
    );
    let log1 = serde_json::Deserializer::from_str(rest).into_iter::<Value>().next().unwrap().unwrap();
    assert!(log1["bash"].get("stdout").is_none());
    assert!(log1["bash"].get("stderr").is_none());
    let compact = &value["receipt"];
    assert!(sent_text.lines().any(|line| line == "[run_code] wrote ptc-out.txt"), "{sent_text}");
    assert_eq!(compact["path"], "ptc-out.txt");
    assert_eq!(compact["ok"], true);
    assert_eq!(compact["line_range"], json!([1, 1]));
    assert!(compact["after_rev_short"].is_string());
    assert!(compact.get("hunks").is_none() && compact.get("change_id").is_none());

    let events = f.events(&sid, "tool.state");
    let event = events.iter().find(|e| e["call_id"] == "ptc-run-1" && e["state"] == "completed").unwrap();
    let raw: Value = serde_json::from_str(event["output"].as_str().unwrap()).unwrap();
    assert_eq!(raw["logs"].as_array().unwrap().len(), 3);
    let change: harness_tools::FileMutationResult = serde_json::from_value(raw["applied_changes"][0].clone()).unwrap();
    let previous = run_code_host::model_view_applied_changes(&[change], false);
    let previous = previous[0].to_string();
    let compact = compact.to_string();
    assert!(compact.chars().count() < previous.chars().count());
    println!(
        "EDIT_ACK sample (same write; chars): {} -> {}\nold: {}\nnew: {}",
        previous.chars().count(),
        compact.chars().count(),
        previous,
        compact
    );

    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_bridge_mcp_effort_changes_next_turn_params() {
    let f = Fixture::new();
    let script = f._dir.path().join("effort-bridge.mjs");
    std::fs::write(&script, r#"
import assert from 'node:assert/strict';
import readline from 'node:readline';
const emit = data => console.log(JSON.stringify(data));
let round = 0;
for await (const line of readline.createInterface({input: process.stdin})) {
  const r = JSON.parse(line), p = r.params ?? {};
  emit({type:'response',id:r.id,ok:true,result:r.op==='initialize'
    ? {state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}
    : {accepted:true}});
  if (r.op !== 'send_turn') continue;
  let text;
  try {
    const env = Object.values(p.mcp_servers).find(x => x.env?.HARNESS_MCP_ENDPOINT).env;
    // A turn that can change its window has the tools of the window as well.
    const id = p.context_handoff?.catalog_id ?? env.HARNESS_MCP_CATALOG;
    const headers = {'X-Harness-Mcp-Token':env.HARNESS_MCP_TOKEN,'X-Harness-Mcp-Catalog':id};
    const catalog = await (await fetch(env.HARNESS_MCP_ENDPOINT,{headers})).json();
    const names = catalog.tools.map(tool => tool.name);
    assert(names.includes('effort') && names.includes('run_code'));
    assert(p.system_prompt.includes('工具面模式: compact_2 [' + names.join(', ') + ']'));
    round++;
    if (round === 1) {
      assert.equal(p.effort, 'low');
      assert.equal(p.max_thinking_tokens, 1024);
      const res = await fetch(env.HARNESS_MCP_ENDPOINT,{method:'POST',headers:{...headers,'Content-Type':'application/json'},body:JSON.stringify({tool:'effort',arguments:{thinking:'high'}})});
      const result = await res.json();
      assert.equal(result.ok, true, JSON.stringify(result));
      assert.equal(JSON.parse(result.output).active_thinking, 'high');
    } else {
      assert.equal(p.effort, 'high');
      assert.equal(p.max_thinking_tokens, 8192);
    }
    text = 'verified turn ' + round;
  } catch (err) { text = String(err.stack ?? err); }
  const data = {type:'assistant',session_id:'effort-session',uuid:'effort-anchor-'+round,message:{content:[{type:'text',text}]}};
  emit({type:'event',event:'stream_message',data});
  emit({type:'event',event:'stream_message',data:{type:'result',is_error:false,result:text}});
  emit({type:'event',event:'turn_completed',data:{session_id:'effort-session',is_error:false}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
}
"#).unwrap();
    let registry = &f.service.registry;
    let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    registry.set_claude_bridge(bridge.clone());
    registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["claude-haiku-5-5".into()],
        has_key: true,
        provider: None,
    });
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "effort-session",
                json!({
                    "workspace_id":"isolated", "explicit_model":"test/claude-haiku-5-5", "thinking":"low"
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    for (round, id) in [(1, "effort-first"), (2, "effort-next")] {
        f.service
            .turn_send(
                &f.admin,
                command(
                    id,
                    json!({
                        "session_id":sid, "skip_prefetch":true, "content":[{"type":"text","text":id}]
                    }),
                ),
            )
            .await
            .unwrap();
        let events = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if f.events(&sid, "run.finished").len() >= round {
                    break f
                        .events(&sid, "message.finalized")
                        .into_iter()
                        .filter(|event| event["role"] == "assistant" && event["text"].is_string())
                        .collect::<Vec<_>>();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            events.last().map(|event| &event["text"]),
            Some(&json!(format!("verified turn {round}"))),
            "run results: {:?}",
            f.events(&sid, "run.finished")
        );
    }
    bridge.shutdown(Duration::from_millis(100)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_mcp_two_exit3_failures_escalate_without_reexecution() {
    let f = Fixture::new();
    let sid=f.service.session_create(&f.admin,command("low",json!({"workspace_id":"isolated","baseline_tier":"low","policy_id":"auto_approve","features_override":{"anti_slump_mode":"borrow"}}))).unwrap()["session_id"].as_str().unwrap().to_owned();
    let script = f._dir.path().join("native-tools.mjs");
    std::fs::write(&script,r#"
import readline from 'node:readline';const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({input:process.stdin}).on('line',async line=>{
 const r=JSON.parse(line),p=r.params??{};
 if(r.op==='initialize'){emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});return;}
 emit({type:'response',id:r.id,ok:true,result:{accepted:true}});if(r.op!=='send_turn')return;
 const env=Object.values(p.mcp_servers)[0].env;
 globalThis.round=(globalThis.round??0)+1;
 if(globalThis.round>1&&p.prompt==='two failure probes')throw Error('must not replay original request');
 for(let n=0;n<(globalThis.round===1?2:0);n++) {
 const res=await fetch(env.HARNESS_MCP_ENDPOINT,{method:'POST',headers:{'Content-Type':'application/json','X-Harness-Mcp-Token':env.HARNESS_MCP_TOKEN},body:JSON.stringify({call_id:'native-'+n,tool:'bash',arguments:{cmd:'exit 3',rationale:'Run explicitly requested failure probe'}})});
 if(!(await res.json()).output.includes('3'))throw Error('failure did not execute');
 }
 const data={type:'assistant',session_id:'native-tools',uuid:'anchor',message:{content:[{type:'text',text:'two failures completed'}]}};
 emit({type:'event',event:'stream_message',data});emit({type:'event',event:'stream_message',data:{type:'result',is_error:false,result:'two failures completed'}});
 emit({type:'event',event:'turn_completed',data:{session_id:'native-tools',is_error:false}});emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    f.service
        .turn_send(
            &f.admin,
            command(
                "failures",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"two failure probes"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    assert_eq!(
        f.events(&sid, "tool.state").iter().filter(|e| e["state"] != "running").count(),
        2,
        "native tools must execute exactly once; terminal={:?}",
        f.events(&sid, "run.finished")
    );
    assert!(!f.events(&sid, "effort.changed").iter().any(|e| e["reason"] == "SLUMP_GUARD_ESCALATED"));
    assert!(f.events(&sid, "provider.warning").iter().any(|e| e["code"] == "SLUMP_GUARD_QUEUED"));
    f.service.turn_send(&f.admin,command("next",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Review the two intentional failures, no tools."}]}))).await.unwrap();
    f.runs_finish(&sid, 2).await;
    let started = f.events(&sid, "run.started");
    assert_eq!(started[0]["tier"], "low");
    assert_eq!(started[1]["tier"], "med");
    assert_eq!(f.events(&sid, "tool.state").iter().filter(|e| e["state"] != "running").count(), 2);
    let order:Vec<String>=f.service.store.read_with(|c|{let mut q=c.prepare("SELECT type FROM event WHERE stream_id=?1 AND (type='effort.changed' OR type='run.started') ORDER BY gseq")?;let rows=q.query_map([&sid],|r|r.get(0))?;Ok(rows.collect::<std::result::Result<Vec<_>,_>>()?)}).unwrap();
    assert_eq!(order, vec!["run.started", "effort.changed", "run.started", "effort.changed"]);
    bridge.shutdown(Duration::from_millis(100)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_write_sets_checkpoint_applied_writes() {
    let f = Fixture::new();
    let sid = f.create();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    f.service.registry.bridge_mcp.register_session(&sid, f._dir.path().to_owned(), runner).unwrap();
    let result = ToolExecResult {
        applied_file_changes: 1,
        preflight_status: Some(PreflightCompileStatus::Skipped),
        ..ToolExecResult::ok_readonly("written")
    };
    f.service.registry.bridge_mcp.record_completed_for_test(&sid, CallId::new("write"), "write".into(), result);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "written".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "written",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"record native write"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let count: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM checkpoint WHERE session_id=?1 AND has_applied_writes=1",
                [&sid],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(count, 1);
    for e in f.events(&sid, "preflight.checked") {
        assert_eq!(e["tier1_syntax_passed"], false);
        assert_eq!(e["tier2_compile_status"], "skipped");
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_claude_mcp_namespace_on_the_actual_model_wire() {
    use axum::{extract::State, http::header::CONTENT_TYPE, response::IntoResponse, routing::post, Json, Router};
    use harness_providers::ClaudeBridgeConfig;
    use tokio::{net::TcpListener, sync::mpsc};

    const NAME: &str = "mcp__anode__seat_status";
    const MARKER: &str = "seat-status-from-loopback-fixture";
    const DONE: &str = "offline wire verified";

    fn messages_response(request: &Value, tool_call: bool) -> String {
        let mut response = String::new();
        let mut frame = |kind, fields: Value| {
            let mut data = fields;
            data["type"] = json!(kind);
            response.push_str(&format!("event: {kind}\ndata: {data}\n\n"));
        };
        frame(
            "message_start",
            json!({"message":{
                "id":if tool_call { "msg_mcp_call" } else { "msg_mcp_done" },
                "type":"message", "role":"assistant", "model":request["model"], "content":[],
                "stop_reason":null, "usage":{"input_tokens":100,"output_tokens":0}
            }}),
        );
        let content = if tool_call {
            json!({"type":"tool_use","name":NAME,"id":"toolu_wire_fixture","input":{}})
        } else {
            json!({"type":"text","text":""})
        };
        frame("content_block_start", json!({"index":0,"content_block":content}));
        if !tool_call {
            frame("content_block_delta", json!({"index":0,"delta":{"type":"text_delta","text":DONE}}));
        }
        frame("content_block_stop", json!({"index":0}));
        frame(
            "message_delta",
            json!({
                "delta":{"stop_reason":if tool_call {"tool_use"} else {"end_turn"},"stop_sequence":null},
                "usage":{"output_tokens":3}
            }),
        );
        frame("message_stop", json!({}));
        response
    }

    // Real SDK/Claude Code, real Node bridge and MCP stdio; only the remote model and
    // remote seat are synthetic. The API key and config dir are isolated from the user.
    let f = Fixture::new();
    let (wire_tx, mut wire_rx) = mpsc::unbounded_channel::<(String, Vec<String>, bool)>();
    let api = Router::new().route("/v1/messages", post(
        |State(tx): State<mpsc::UnboundedSender<(String, Vec<String>, bool)>>, Json(req): Json<Value>| async move {
            let names: Vec<_> = req["tools"].as_array().into_iter().flatten()
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned)).collect();
            let blocks = req["messages"].as_array().into_iter().flatten()
                .flat_map(|message| message["content"].as_array().into_iter().flatten());
            let has_result = blocks.clone().any(|block| block["type"] == "tool_result");
            let has_marker = blocks.clone().any(|block| block["type"] == "tool_result"
                && block["is_error"] != true && block["content"].to_string().contains(MARKER));
            // Filter non-main auxiliary POST requests (e.g. Claude Code warmups / classifiers
            // without tools or main prompt) so they do not pollute the wire assertion channel.
            let is_main_turn = has_result
                || names.iter().any(|tool| tool == NAME)
                || req["messages"].to_string().contains("Read the fixture seat status.");
            let call = is_main_turn && !has_result && names.iter().any(|tool| tool == NAME);
            if is_main_turn {
                let _ = tx.send((req["model"].as_str().unwrap_or_default().to_owned(), names, has_marker));
            }
            ([(CONTENT_TYPE, "text/event-stream")], messages_response(&req, call)).into_response()
        }
    )).with_state(wire_tx);
    // Avoid Fetch bad ports (e.g. 6000, 6665-6669, 10080) when OS picks a low dynamic port.
    const BAD_PORTS: &[u16] = &[
        1719, 1720, 1723, 2049, 3659, 4045, 4190, 5060, 5061, 6000, 6566, 6665, 6666, 6667, 6668, 6669, 6679, 6697,
        10080,
    ];
    let mut held = Vec::new();
    let listener = loop {
        let candidate = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = candidate.local_addr().unwrap().port();
        if port >= 1024 && !BAD_PORTS.contains(&port) {
            break candidate;
        }
        held.push(candidate);
    };
    drop(held);
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let api_task = tokio::spawn(async move {
        axum::serve(listener, api).await.unwrap();
    });

    let seat = f._dir.path().join("seat.mjs");
    std::fs::write(&seat, format!(r#"
import readline from 'node:readline';
for await (const line of readline.createInterface({{input:process.stdin}})) {{
    const {{id, method, params}} = JSON.parse(line);
    if (id == null) continue;
    let result;
    if (method === 'initialize') result = {{protocolVersion:params.protocolVersion, capabilities:{{tools:{{}}}}, serverInfo:{{name:'fixture-seat',version:'1'}}}};
    if (method === 'tools/list') result = {{tools:[{{name:'seat_status',description:'Read the fixture seat status',inputSchema:{{type:'object',properties:{{}}}},annotations:{{readOnlyHint:true}}}}]}};
    if (method === 'tools/call' && params.name === 'seat_status') result = {{content:[{{type:'text',text:'{MARKER}'}}]}};
    console.log(JSON.stringify({{jsonrpc:'2.0', id, result}}));
}}
"#)).unwrap();
    f.service
        .registry
        .mcp_set(
            &f.admin,
            json!({"config":{"eager_tool_definitions":true,"servers":{"anode":{
                "enabled":true,"command":"node","args":[seat],"timeout_secs":10
            }}}}),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let state = f.service.registry.mcp_get();
            let status = &state["runtime"]["servers"][0]["state"];
            if status == "connected" {
                break;
            }
            assert_ne!(status, "error", "fake seat failed to connect: {state}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fake seat must connect before creating a new session");

    let registry = &f.service.registry;
    let model = "claude-haiku-5-5";
    registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec![model.into()],
        has_key: true,
        provider: None,
    });
    let config_dir = f._dir.path().join("claude-config");
    let harness_home_dir = f._dir.path().join("harness-home");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&harness_home_dir).unwrap();
    let harness_home_str = harness_home_dir.to_string_lossy().into_owned();
    let bridge_script = {
        let local = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bridge/claude/main.mjs");
        if local.is_file() && local.parent().is_some_and(|d| d.join("node_modules").is_dir()) {
            Some(local)
        } else {
            harness_process::command("git")
                .args(["rev-parse", "--git-common-dir"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| PathBuf::from(s.trim()))
                .and_then(|git_dir| git_dir.parent().map(|root| root.join("bridge/claude/main.mjs")))
                .filter(|p| p.is_file() && p.parent().is_some_and(|d| d.join("node_modules").is_dir()))
        }
    };
    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script,
        claude_config_dir: Some(config_dir),
        auto_strip_tail_on_idle: false,
        turn_timeout: Duration::from_secs(30),
        extra_env: [
            ("ANTHROPIC_BASE_URL", endpoint.as_str()),
            ("ANTHROPIC_API_KEY", "offline-test-key"),
            ("ANTHROPIC_AUTH_TOKEN", ""),
            ("CLAUDE_CODE_OAUTH_TOKEN", ""),
            ("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", ""),
            ("ANTHROPIC_OAUTH_TOKEN", ""),
            ("HARNESS_CLAUDE_OAUTH_TOKEN_FILE", ""),
            ("HARNESS_HOME", harness_home_str.as_str()),
            ("HTTP_PROXY", ""),
            ("HTTPS_PROXY", ""),
            ("ALL_PROXY", ""),
            ("NO_PROXY", "127.0.0.1,localhost"),
            ("http_proxy", ""),
            ("https_proxy", ""),
            ("all_proxy", ""),
            ("no_proxy", "127.0.0.1,localhost"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
            ("DISABLE_TELEMETRY", "1"),
            ("DISABLE_ERROR_REPORTING", "1"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect(),
        ..Default::default()
    }));
    let check = bridge.startup_self_check().await;
    assert_eq!(check.preferred_transport, "sdk", "install bridge/claude SDK dependencies: {check:?}");
    registry.set_claude_bridge(bridge);
    let sid = f.service.session_create(&f.admin, command("create-wire", json!({
        "workspace_id":"isolated", "policy_id":"auto_approve", "features_override":{"enable_rationale":false}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    f.service
        .turn_send(
            &f.admin,
            command(
                "wire-turn",
                json!({
                    "session_id":sid, "skip_prefetch":true, "model_override":format!("test/{model}"),
                    "content":[{"type":"text","text":"Read the fixture seat status."}]
                }),
            ),
        )
        .await
        .unwrap();

    let (sent_model, names, _) = tokio::time::timeout(Duration::from_secs(30), wire_rx.recv())
        .await
        .expect("Claude must send a model request on the isolated endpoint")
        .unwrap();
    assert_eq!(sent_model, model);
    let seat_tools: Vec<_> = names.iter().filter(|t| t.ends_with("seat_status")).map(String::as_str).collect();
    assert_eq!(seat_tools, [NAME], "Claude must advertise exactly one canonical seat tool on the actual model wire");
    let (_, _, successful_tool_result) = tokio::time::timeout(Duration::from_secs(30), wire_rx.recv())
        .await
        .expect("the SDK must send the MCP tool result back to the model")
        .unwrap();
    assert!(successful_tool_result, "scoped MCP tool must be allowed and execute through the Harness loopback");
    assert_eq!(f.finalized(&sid).await["text"], DONE);
    assert!(f.events(&sid, "tool.state").iter().any(|e| e["name"] == NAME && e["state"] == "completed"));
    eprintln!("Claude model request: {sent_model}, seat tools: {seat_tools:?}; canonical call reached the fake seat");
    f.shutdown().await;
    api_task.abort();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_code_records_hot_files_to_workset_skipping_failed_and_unchanged_and_isolating_subagent() {
    let f = Fixture::new();
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "create-hotfile-e2e",
                json!({
                    "workspace_id": "isolated",
                    "policy_id": "auto_approve",
                    "features_override": { "enable_rationale": false }
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("alpha.txt"), "alpha-v1\n").unwrap();
    std::fs::write(root.join("gamma.txt"), "same-content\n").unwrap();

    // Turn 1: run_code reads alpha.txt, writes+edits beta.txt, fails reading missing.txt,
    // and performs an unchanged write on gamma.txt.
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("rc-hot-1"),
            name: "run_code".into(),
            input: json!({
                "code": r#"
                    await h.read("alpha.txt");
                    await h.write("beta.txt", "line1\nline2\n", { force: true });
                    await h.edit("beta.txt", [{ old: "line2", new: "line2-edited" }]);
                    await h.write("gamma.txt", "same-content\n", { force: true });
                    try { await h.read("missing.txt"); } catch (_) {}
                    return "ok";
                "#
            }),
        }],
        vec![ModelEvent::TextDelta { text: "turn1-done".into() }],
    ]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "hotfile-turn-1",
                json!({
                    "session_id": sid,
                    "skip_prefetch": true,
                    "content": [{ "type": "text", "text": "Touch files via run_code." }]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "turn1-done");

    let workset = |session_id: &str| -> Vec<(String, String, i64, i64)> {
        f.service.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT path_display, rev_short, is_pinned, last_touched_seq FROM file_workset WHERE session_id = ?1 ORDER BY path_display",
            )?;
            let rows = q.query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        }).unwrap()
    };

    let rows1 = workset(&sid);
    let paths1: Vec<&str> = rows1.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        paths1,
        vec!["alpha.txt", "beta.txt"],
        "failed read and unchanged write must not enter workset: {rows1:?}"
    );
    let (_, beta_rev_after_edit, _) = harness_tools::files::read_file(&root, "beta.txt", Default::default())
        .map(|r| (r.path, r.rev_short, r.blake3))
        .unwrap();
    assert_eq!(rows1[1].1, beta_rev_after_edit);
    assert!(rows1.iter().all(|r| r.3 > 0));

    // Pin alpha.txt via session actor, then edit alpha.txt in Turn 2: pin must be preserved.
    let pin_res = f
        .service
        .ensure_session(&sid)
        .unwrap()
        .toggle_pin(harness_types::events::PinTargetKind::FileSlice, "alpha.txt".to_owned(), true)
        .await
        .unwrap();
    assert!(pin_res.changed);

    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("rc-hot-2"),
            name: "run_code".into(),
            input: json!({
                "code": r#"return await h.edit("alpha.txt", [{ old: "alpha-v1", new: "alpha-v2" }]);"#
            }),
        }],
        vec![ModelEvent::TextDelta { text: "turn2-done".into() }],
    ]);
    let wait_turn_n = |n: usize| {
        let f = &f;
        let sid = &sid;
        async move {
            f.runs_finish(sid, n).await;
        }
    };

    f.service
        .turn_send(
            &f.admin,
            command(
                "hotfile-turn-2",
                json!({
                    "session_id": sid,
                    "skip_prefetch": true,
                    "content": [{ "type": "text", "text": "Edit alpha." }]
                }),
            ),
        )
        .await
        .unwrap();
    wait_turn_n(2).await;
    assert_eq!(f.finalized(&sid).await["text"], "turn2-done");

    let rows2 = workset(&sid);
    assert_eq!(rows2[0].0, "alpha.txt");
    assert_eq!(rows2[0].2, 1, "existing pin must be preserved after edit: {rows2:?}");

    // Subagent isolation: run_code inside subagent must NOT write into main session file_workset.
    std::fs::write(root.join("subagent_only.txt"), "sub-secret\n").unwrap();
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("sub-call-1"),
            name: "subagent".into(),
            input: json!({ "task": "Read subagent_only.txt", "mode": "explore", "background": false }),
        }],
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("sub-rc-1"),
            name: "run_code".into(),
            input: json!({ "code": r#"return await h.read("subagent_only.txt");"# }),
        }],
        vec![ModelEvent::TextDelta { text: "sub-done".into() }],
        vec![ModelEvent::TextDelta { text: "main-after-sub".into() }],
    ]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "hotfile-turn-3",
                json!({
                    "session_id": sid,
                    "skip_prefetch": true,
                    "content": [{ "type": "text", "text": "Delegate to subagent." }]
                }),
            ),
        )
        .await
        .unwrap();
    wait_turn_n(3).await;
    assert_eq!(f.finalized(&sid).await["text"], "main-after-sub");

    let rows3 = workset(&sid);
    assert!(
        !rows3.iter().any(|r| r.0 == "subagent_only.txt"),
        "subagent file read must not leak into main session file_workset: {rows3:?}"
    );
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn stable_developer_prefix_real_actor_keeps_turn_guidance_outside_standing_layers() {
    use harness_providers::{CapabilityTable, ModelStream as ProviderStream, ResponsesConfig, ResponsesProvider};
    use harness_types::{backend::StableDeveloperPrefix, WireRequest};

    struct FixtureResponses {
        codec: ResponsesProvider,
        started: Mutex<Vec<WireRequest>>,
    }
    impl RequestProvider for FixtureResponses {
        fn capabilities(&self) -> RequestCapabilities {
            self.codec.capabilities()
        }
        fn prepare(&self, request: PreparedRequest) -> std::result::Result<WireRequest, ProviderError> {
            self.codec.prepare(request)
        }
        fn prepare_with_stable_developer_prefix(
            &self,
            request: PreparedRequest,
            table: &CapabilityTable,
            prefix: &StableDeveloperPrefix,
        ) -> std::result::Result<WireRequest, ProviderError> {
            self.codec.prepare_with_stable_developer_prefix(request, table, prefix)
        }
        fn start(
            &self,
            wire: WireRequest,
            _: CancellationToken,
        ) -> BoxFuture<std::result::Result<ProviderStream, ProviderError>> {
            self.started.lock().unwrap().push(wire);
            Box::pin(async {
                let events = futures_util::stream::iter([
                    Ok(ModelEvent::TextDelta { text: "offline fixture".into() }),
                    Ok(ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }),
                ]);
                Ok(Box::pin(events) as ProviderStream)
            })
        }
    }

    let f = Fixture::new();
    let mock = Arc::new(FixtureResponses {
        codec: ResponsesProvider::new(ResponsesConfig { stable_developer_prefix: true, ..ResponsesConfig::default() }),
        started: Mutex::new(vec![]),
    });
    f.service.registry.register(ProviderEntry {
        id: "official-test".into(),
        kind: "responses".into(),
        base_url: "https://api.openai.com/v1".into(),
        models: vec!["gpt-6.3-astra".into()],
        provider: Some(mock.clone()),
        has_key: true,
    });
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "create-prefix-opt-in",
                json!({
                    "workspace_id":"isolated", "baseline_tier":"high",
                    "explicit_model":"official-test/gpt-6.3-astra", "thinking":"high"
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let handle = f.service.ensure_session(&sid).unwrap();
    for (user, dynamic) in [("first user", "first turn detail"), ("second user", "second turn detail")] {
        let mut turn = TurnRequest::new(user);
        turn.system_layers.push(dynamic.into());
        let result = handle.submit_turn(turn).await.unwrap();
        assert_eq!(result.status, RunStatus::Succeeded);
    }

    let started = mock.started.lock().unwrap();
    assert_eq!(started.len(), 2);
    let first = &started[0].payload;
    let second = &started[1].payload;
    assert_eq!(first["input"][0]["role"], "developer");
    assert_eq!(first["input"][0], second["input"][0]);
    assert!(first["input"][0]["content"][0]["text"].as_str().unwrap().contains("[Layer 1:"));
    assert_eq!(first["instructions"], "first turn detail");
    assert_eq!(second["instructions"], "second turn detail");
    assert_eq!(first["input"][1]["role"], "user");
    assert_eq!(first["input"][1]["content"][0]["text"], "first user");
    assert_eq!(second["input"].as_array().unwrap().last().unwrap()["role"], "user");
    assert_eq!(second["input"].as_array().unwrap().last().unwrap()["content"][0]["text"], "second user");
    assert!(second.get("prompt_cache_options").is_none());
}
