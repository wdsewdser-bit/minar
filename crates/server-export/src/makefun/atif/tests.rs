use super::*;

#[test]
fn message_id_time_is_read_from_minar_ids() {
    assert_eq!(id_time_ms("msg-18f1a7ab89b4f7e4-1670-1"), Some(0x18f1a7ab89b4f7e4_i64 / 1_000_000));
    assert_eq!(id_time_ms("msg_ses_abc-run-1"), None);
    assert_eq!(id_time_ms("msg-0000000000000001-1"), None);
    assert_eq!(id_time_ms("msg-zz"), None);
}

fn input() -> ExportInput {
    let row = |role: &str, at_ms: i64, body: Value| MsgRow { role: role.into(), at_ms, body };
    ExportInput {
        session_id: "s1".into(),
        parent_session_id: Some("root".into()),
        cwd: "D:/w".into(),
        call_ms: HashMap::from([("call_1".to_owned(), 1_000_500)]),
        call_end_ms: HashMap::from([("call_1".to_owned(), 1_000_800)]),
        system_prompts: vec![],
        usage: vec![
            UsageRow {
                at_ms: 1_000_400,
                provider: "chatgpt".into(),
                model: String::new(),
                prompt: 100,
                completion: 10,
                cached: 40,
            },
            UsageRow {
                at_ms: 1_004_100,
                provider: "ds".into(),
                model: String::new(),
                prompt: 7,
                completion: 3,
                cached: 0,
            },
        ],
        changes: vec![ChangeRow {
            at_ms: 1_000_600,
            change_id: "c1".into(),
            path: "D:/w/repo/a.js".into(),
            content: "console.log(1)\n".into(),
        }],
        rows: vec![
            row("user", 1_000_000, json!({"source":{"kind":"user"},"blocks":[{"type":"text","text":"hi"}]})),
            row(
                "assistant",
                1_000_900,
                json!({"id":"m1","source":{"kind":"model","provider_id":"chatgpt","model_id":"gpt-x","tier":"high"},"blocks":[
                {"type":"reasoning","text":"think it over"},
                {"type":"tool_use","call_id":"call_1","name":"run_code","input":{"code":"h.apply_patch('*** Begin Patch\n*** Add File: a.js\n+1\n*** End Patch')"}}]}),
            ),
            row("tool", 1_001_000, json!({"blocks":[{"type":"tool_result","call_id":"call_1","content":"ok"}]})),
            row(
                "assistant",
                1_002_000,
                json!({"source":{"kind":"model","provider_id":"claude-bridge","model_id":"opus"},"blocks":[{"type":"text","text":"skip me"}]}),
            ),
            row(
                "assistant",
                1_003_000,
                json!({"source":{"kind":"core_synthetic"},"blocks":[{"type":"text","text":"cancelled"}]}),
            ),
            row(
                "assistant",
                1_004_000,
                json!({"source":{"kind":"model","provider_id":"ds","model_id":"deepseek-flash"},"blocks":[{"type":"reasoning","text":"r2"},{"type":"text","text":"done"}]}),
            ),
        ],
    }
}

#[test]
fn atif_structure_matches_what_the_kit_reads() {
    let v = build_atif(&input()).unwrap();
    assert_eq!(v["schema_version"], "ATIF-v1.8");
    assert_eq!(v["agent"]["name"], "minar");
    assert!(!v["agent"]["version"].as_str().unwrap().is_empty());
    assert_eq!(v["agent"]["extra"]["model_providers"], "chatgpt,ds");
    let steps = v["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 3); // user, chatgpt agent, ds agent: the turn of Claude and the synthetic message add no step
    for (i, s) in steps.iter().enumerate() {
        assert_eq!(s["step_id"], i + 1);
        assert!(["user", "agent"].contains(&s["source"].as_str().unwrap()));
        assert!(s["timestamp"].as_str().unwrap().ends_with('Z'));
    }
    let a = &steps[1];
    assert_eq!(a["model_name"], "gpt-x");
    assert_eq!(a["extra"]["model_provider"], "chatgpt");
    assert_eq!(a["reasoning_content"], "think it over");
    assert_eq!(a["timestamp"], "1970-01-01T00:16:40.400Z"); // when the request completed
    assert_eq!(a["metrics"]["prompt_tokens"], 100);
    assert_eq!(a["metrics"]["completion_tokens"], 10);
    assert_eq!(steps[2]["metrics"]["completion_tokens"], 3);
    assert_eq!(a["observation"]["results"][0]["extra"]["timestamp"], "1970-01-01T00:16:40.800Z");
    let w = a["tool_calls"].as_array().unwrap().iter().find(|c| c["function_name"] == "write").unwrap();
    assert_eq!(w["arguments"]["file_path"], "D:/w/repo/a.js");
    assert_eq!(w["arguments"]["content"], "console.log(1)\n");
    let call = &a["tool_calls"][0];
    assert_eq!(call["tool_call_id"], "call_1");
    assert_eq!(call["function_name"], "run_code");
    assert!(call["arguments"]["code"].as_str().unwrap().contains("*** Begin Patch\n*** Add File: a.js"));
    assert_eq!(a["observation"]["results"][0]["source_call_id"], "call_1");
    assert_eq!(steps[2]["model_name"], "deepseek-flash");
    assert_eq!(v["extra"]["makefun"]["parent_session_id"], "root");
    // Timestamps never go back.
    let ts: Vec<&str> = steps.iter().map(|s| s["timestamp"].as_str().unwrap()).collect();
    assert!(ts.windows(2).all(|w| w[0] <= w[1]));
}

#[test]
fn every_step_maps_to_a_real_request_or_user_input() {
    let i = input();
    let v = build_atif(&i).unwrap();
    let model_ids: Vec<&str> =
        i.rows.iter().filter(|r| eligible_provider(r).is_some()).map(|r| r.body["id"].as_str().unwrap_or("")).collect();
    let user_texts: Vec<String> = i
        .rows
        .iter()
        .filter(|r| r.role == "user" && r.body["source"]["kind"] == "user")
        .map(|r| join_text(&blocks_of(&r.body), &["text"]))
        .collect();
    let steps = v["steps"].as_array().unwrap();
    assert_eq!(steps.iter().filter(|s| s["source"] == "agent").count(), model_ids.len());
    for s in steps {
        match s["source"].as_str().unwrap() {
            "agent" => {
                assert!(
                    model_ids.contains(&s["extra"]["message_id"].as_str().unwrap()),
                    "agent step without a real model message"
                );
                assert!(s["model_name"].as_str().is_some_and(|m| !m.is_empty()));
            }
            "user" => assert!(user_texts.iter().any(|t| t == s["message"].as_str().unwrap())),
            other => panic!("unexpected step source {other}"),
        }
    }
    // A derived write appears only in the step of the run_code call that made it, and names its source.
    for s in steps {
        for c in s["tool_calls"].as_array().into_iter().flatten().filter(|c| c["function_name"] == "write") {
            assert_eq!(c["extra"]["derived_from"], "minar file.change event");
            let parent = c["extra"]["parent_call_id"].as_str().unwrap();
            assert!(s["tool_calls"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["tool_call_id"] == parent && p["function_name"] == "run_code"));
        }
    }
}

#[test]
fn derived_write_is_dropped_when_no_single_call_owns_it() {
    let mut i = input();
    i.changes[0].at_ms = 5_000_000; // while no call ran
    let v = build_atif(&i).unwrap();
    assert!(v["steps"].as_array().unwrap().iter().all(|s| s["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .all(|c| c["function_name"] != "write")));
    let mut i = input();
    i.call_ms.insert("call_2".into(), 1_000_450);
    i.call_end_ms.insert("call_2".into(), 1_000_900);
    i.rows.push(MsgRow { role: "assistant".into(), at_ms: 1_000_950, body: json!({"id":"m9","source":{"kind":"model","provider_id":"chatgpt","model_id":"gpt-x"},"blocks":[{"type":"tool_use","call_id":"call_2","name":"run_code","input":{}}]}) });
    i.usage.insert(
        1,
        UsageRow {
            at_ms: 1_000_950,
            provider: "chatgpt".into(),
            model: String::new(),
            prompt: 5,
            completion: 2,
            cached: 0,
        },
    );
    let v = build_atif(&i).unwrap();
    // Two run_code calls ran at that time: the owner is not certain, so the change is left out.
    assert!(v["steps"].as_array().unwrap().iter().all(|s| s["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .all(|c| c["function_name"] != "write")));
}

#[test]
fn usage_is_not_guessed_when_counts_differ() {
    let mut i = input();
    i.usage.push(UsageRow {
        at_ms: 1_000_450,
        provider: "chatgpt".into(),
        model: String::new(),
        prompt: 1,
        completion: 1,
        cached: 0,
    });
    let v = build_atif(&i).unwrap();
    assert!(v["steps"][1].get("metrics").is_none());
    assert!(v["steps"][2].get("metrics").is_some());
}

#[test]
fn claude_only_session_exports_nothing() {
    let mut i = input();
    i.rows.retain(|r| r.body["source"]["provider_id"] == "claude-bridge");
    assert!(build_atif(&i).is_none());
}

// Exercise the same wire prompt capture and per-request meter against a migrated,
// temporary SQLite store, not hand-built ATIF inputs.
fn export_fixture() -> (tempfile::TempDir, harness_store::Store, crate::replay::Dispatcher) {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = harness_store::StoreConfig::new(tmp.path().join("data"));
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = harness_store::Store::open(cfg).unwrap();
    let dispatcher = crate::replay::Dispatcher::new(store.clone()).unwrap();
    store.write_with(|tx, _| {
        tx.execute("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('w','D:/work','d:/work',1)", [])?;
        for (id, parent) in [("parent", None), ("parent-subagent-abc", Some("parent"))] {
            tx.execute("INSERT INTO stream(id,kind) VALUES (?1,'session')", [id])?;
            tx.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms) VALUES (?1,'w',?2,'test','test','one','{}','{}','{}','idle',1,1)", rusqlite::params![id,parent])?;
        }
        Ok(())
    }).unwrap();
    (tmp, store, dispatcher)
}

fn export_reply(store: &harness_store::Store, sid: &str, run: &str, key: &str, at_ms: i64, text: &str) {
    let body = json!({"id":format!("msg-{:016x}-1", (at_ms as u64) * 1_000_000),
        "source":{"kind":"model","provider_id":"test","model_id":"one"},
        "blocks":[{"type":"text","text":text}]})
    .to_string();
    let hash = store.put_blob(body.as_bytes(), "application/json").unwrap().blake3;
    let sid = sid.to_owned();
    let run = run.to_owned();
    let key = key.to_owned();
    store.write_with(move |tx, _| {
        let seq: i64 = tx.query_row("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1 RETURNING last_seq", [&sid], |r| r.get(0))?;
        let event = format!("event-{sid}-{key}");
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES (?1,?2,?3,'message.finalized',1,?4,?5,'{}')", rusqlite::params![event,sid,seq,at_ms,run])?;
        tx.execute("INSERT INTO message(id,session_id,run_id,role,finalized_seq,body_hash,skeletal_summary,complete,source_event_id) VALUES (?1,?2,?3,'assistant',?4,?5,'',1,?6)", rusqlite::params![format!("message-{sid}-{key}"),sid,run,seq,hash,event])?;
        Ok(())
    }).unwrap();
}

fn metered_reply(store: &harness_store::Store, sid: &str, run: &str, key: &str, tokens: u64, text: &str) {
    use harness_types::backend::PreparedRequest;
    let req = PreparedRequest {
        session_id: sid.into(),
        run_id: run.into(),
        step_id: key.into(),
        provider_id: "test".into(),
        model_id: "one".into(),
        tier: harness_types::Tier::Low,
        thinking: harness_types::ThinkingLevel::Low,
        quota_bucket_id: "test".into(),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!([]),
        max_output_tokens: 20,
    };
    let mut meter = harness_store::metering::RequestMeter::new(Some(std::sync::Arc::new(store.clone())), &req, 1);
    meter.usage =
        Some(harness_types::TokenUsage { input_tokens: tokens * 2, output_tokens: tokens, ..Default::default() });
    meter.checkpoint();
    drop(meter);
    let at_ms = store
        .read_with(|db| {
            Ok(db.query_row(
                "SELECT finalized_at_ms FROM usage WHERE run_id=?1 AND request_key=?2",
                (run, key),
                |r| r.get::<_, i64>(0),
            )?)
        })
        .unwrap();
    export_reply(store, sid, run, key, at_ms, text);
}

fn append_test_event(store: &harness_store::Store, sid: &str, kind: &str, run: &str, payload: Value, at_ms: i64) {
    let sid = sid.to_owned();
    let kind = kind.to_owned();
    let run = run.to_owned();
    let body = payload.to_string();
    store
        .write_with(move |tx, _| {
            let seq: i64 = tx.query_row(
                "UPDATE stream SET last_seq=last_seq+1 WHERE id=?1 RETURNING last_seq",
                [&sid],
                |r| r.get(0),
            )?;
            let evt = format!("evt-{sid}-{kind}-{seq}");
            tx.execute(
                "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES (?1,?2,?3,?4,1,?5,?6,?7)",
                rusqlite::params![evt, sid, seq, kind, at_ms, run, body],
            )?;
            Ok(())
        })
        .unwrap();
}

fn record_test_system_prompt(store: &harness_store::Store, sid: &str, run: &str, step: &str, prompt: &str) {
    let hash = harness_types::BlobRef::from_bytes(prompt.as_bytes(), "text/plain").blake3;
    let previous: Option<String> = store
        .read_with(|db| {
            use rusqlite::OptionalExtension;
            Ok(db
                .query_row(
                    "SELECT json_extract(payload_json,'$.prompt_hash') FROM event WHERE stream_id=?1 AND type='system.prompt' ORDER BY seq DESC LIMIT 1",
                    [sid],
                    |r| r.get(0),
                )
                .optional()?)
        })
        .unwrap();
    if previous.as_deref() == Some(hash.as_str()) {
        return;
    }
    let blob = store.put_blob(prompt.as_bytes(), "text/plain").unwrap();
    append_test_event(
        store,
        sid,
        "system.prompt",
        run,
        json!({"prompt_hash": blob.blake3, "output_ref": blob, "step_id": step}),
        harness_server_core::auth::now_ms(),
    );
}

#[test]
fn makefun_system_prompt_persists_wire_text_and_exports_changes() {
    let (_tmp, store, _dispatcher) = export_fixture();
    let sid = "parent";
    let run = "parent-run";
    let prompt = "follow real rules";
    append_test_event(
        &store,
        sid,
        "run.started",
        run,
        json!({"backend":"test","model":"one","tier":"low"}),
        1_600_000_000_000,
    );
    record_test_system_prompt(&store, sid, run, "step-1", prompt);
    metered_reply(&store, sid, run, "step-1", 7, "first");
    record_test_system_prompt(&store, sid, run, "step-2", prompt);
    record_test_system_prompt(&store, sid, run, "step-3", "new instructions");
    metered_reply(&store, sid, run, "step-2", 8, "second");
    let doc = store
        .read_with(|db| {
            let i = fetch_input(db, store.root_dir(), sid)?.unwrap();
            assert_eq!(i.system_prompts.len(), 2);
            Ok(build_atif(&i).unwrap())
        })
        .unwrap();
    let steps = doc["steps"].as_array().unwrap();
    assert_eq!(steps[0]["source"], "system");
    assert_eq!(steps[0]["message"], "follow real rules");
    assert_eq!(steps[0]["extra"]["system_prompt"], true);
    let system: Vec<_> = steps.iter().filter(|s| s["source"] == "system").collect();
    assert_eq!(system.len(), 2);
    assert_eq!(system[1]["message"], "new instructions");
    assert_eq!(
        steps.iter().map(|s| s["source"].as_str().unwrap()).collect::<Vec<_>>(),
        ["system", "agent", "system", "agent"]
    );
    assert!(crate::makefun::deliver::carries_system_prompt(doc.to_string().as_bytes()));
    let old = input();
    assert!(!crate::makefun::deliver::carries_system_prompt(build_atif(&old).unwrap().to_string().as_bytes()));
}

#[test]
fn makefun_subagent_per_request_usage_isolated_from_parent() {
    let (_tmp, store, _dispatcher) = export_fixture();
    let child = "parent-subagent-abc";
    for n in 1..=3 {
        metered_reply(&store, child, "child-run", &format!("step-{n}"), n, &format!("reply {n}"));
    }
    metered_reply(&store, "parent", "parent-run", "main-1", 17, "parent reply");
    // Keep the legacy billable aggregate on the parent, alongside child evidence rows.
    store
        .write_with(|tx, _| {
            harness_store::metering::record_usage_in_tx(
                tx,
                "parent-run",
                "legacy-child",
                "subagent",
                "test",
                "one",
                "subagent",
                Some(&harness_types::TokenUsage { input_tokens: 50, output_tokens: 50, ..Default::default() }),
                1_800_000_000_000,
            )
        })
        .unwrap();
    store.read_with(|db| {
        let i = fetch_input(db, store.root_dir(), child)?.unwrap();
        assert_eq!(i.usage.len(), 3);
        assert_eq!(i.usage.iter().map(|u| u.completion).collect::<Vec<_>>(), [1,2,3]);
        let doc = build_atif(&i).unwrap();
        let agents: Vec<_> = doc["steps"].as_array().unwrap().iter().filter(|s| s["source"] == "agent").collect();
        assert_eq!(agents.len(), 3);
        assert_eq!(agents.iter().map(|s| s["metrics"]["completion_tokens"].as_i64().unwrap()).collect::<Vec<_>>(), [1,2,3]);
        let parent = fetch_input(db, store.root_dir(), "parent")?.unwrap();
        assert_eq!(parent.usage.len(), 1);
        assert_eq!(parent.usage[0].completion, 17);
        assert_eq!(build_atif(&parent).unwrap()["steps"][0]["metrics"]["completion_tokens"], 17);
        let marked: i64 = db.query_row("SELECT count(*) FROM usage WHERE run_id='child-run' AND purpose='subagent' AND json_extract(cost_policy_json,'$.billable')=0", [], |r| r.get(0))?;
        assert_eq!(marked, 3);
        Ok(())
    }).unwrap();
}

#[test]
fn makefun_old_child_with_parent_aggregate_still_skipped() {
    let (_tmp, store, _dispatcher) = export_fixture();
    let child = "parent-subagent-abc";
    store.write_with(move |tx, _| {
        tx.execute("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms,ended_at_ms) VALUES (?1,?2,1,'low','test','one','low','succeeded','{}','{}',1600000000000,1900000000000)", ("child-run", child))?;
        tx.execute("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms,ended_at_ms) VALUES (?1,?2,1,'low','test','one','low','succeeded','{}','{}',1600000000000,1900000000000)", ("parent-run", "parent"))?;
        harness_store::metering::record_usage_in_tx(tx, "parent-run", child, "subagent", "test", "one", "subagent", Some(&harness_types::TokenUsage { input_tokens: 2, output_tokens: 2, ..Default::default() }), 1_800_000_000_000)
    }).unwrap();
    export_reply(&store, child, "child-run", "old-reply", 1_800_000_000_001, "legacy");
    store
        .read_with(|db| {
            let i = fetch_input(db, store.root_dir(), child)?.unwrap();
            assert!(i.usage.is_empty());
            assert!(build_atif(&i).is_none());
            let parent = fetch_input(db, store.root_dir(), "parent")?.unwrap();
            assert!(parent.usage.is_empty());
            Ok(())
        })
        .unwrap();
}

#[test]
fn iso_formats_milliseconds() {
    assert_eq!(iso(1_797_327_990_442), "2026-12-15T09:46:30.442Z");
}

#[test]
fn unfinalized_turn_calls_are_rebuilt_from_events_and_carry_derived_writes() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE event(seq INTEGER PRIMARY KEY, stream_id TEXT, run_id TEXT, type TEXT, at_ms INTEGER, payload_json TEXT); CREATE TABLE run(id TEXT, session_id TEXT, backend_id TEXT, started_at_ms INTEGER, ended_at_ms INTEGER);").unwrap();
    db.execute("INSERT INTO run VALUES('r1','s','chatgpt',900000,NULL)", []).unwrap();
    let ins = |at: i64, ty: &str, p: Value| {
        db.execute(
            "INSERT INTO event(stream_id,run_id,type,at_ms,payload_json) VALUES('s','r1',?1,?2,?3)",
            rusqlite::params![ty, at, p.to_string()],
        )
        .unwrap();
    };
    ins(1_000_000, "message.part", json!({"kind":"reasoning","text":"plan the patch"}));
    ins(1_000_100, "tool.state", json!({"call_id":"call_x","name":"run_code","state":"running"}));
    ins(1_000_500, "tool.state", json!({"call_id":"call_x","name":"run_code","state":"completed","output":"ok"}));
    ins(
        1_000_505,
        "context.bridge_action",
        json!({"name":"run_code","input":{"code":"await h.apply_patch(`*** Begin Patch\n*** End Patch`)"},"output":"ok"}),
    );
    let (mut rows, mut cm, mut ce) = (Vec::new(), HashMap::new(), HashMap::new());
    let mut usage = vec![
        UsageRow {
            at_ms: 1_000_090,
            provider: "chatgpt".into(),
            model: "gpt-x".into(),
            prompt: 700,
            completion: 40,
            cached: 500,
        },
        UsageRow {
            at_ms: 900_000,
            provider: "chatgpt".into(),
            model: String::new(),
            prompt: 1,
            completion: 1,
            cached: 0,
        },
    ];
    synthesize_inflight(&db, "s", &[(0, i64::MAX)], &Default::default(), &mut rows, &mut cm, &mut ce, &mut usage)
        .unwrap();
    assert!(rows.iter().any(|row| row.body["source"]["model_id"] == "gpt-x"));
    assert_eq!(usage.len(), 1, "claimed usage row is removed so finalized rows cannot reuse it");
    assert_eq!(rows.len(), 2);
    assert_eq!((cm["call_x"], ce["call_x"]), (1_000_100, 1_000_500));
    let input = ExportInput {
        session_id: "s".into(),
        parent_session_id: None,
        cwd: "D:/w".into(),
        rows,
        call_ms: cm,
        call_end_ms: ce,
        usage,
        system_prompts: vec![],
        changes: vec![ChangeRow {
            at_ms: 1_000_300,
            change_id: "c1".into(),
            path: "D:/w/repo/a.js".into(),
            content: "x\n".into(),
        }],
    };
    let doc = build_atif(&input).expect("atif");
    let calls = doc["steps"][0]["tool_calls"].as_array().unwrap();
    assert!(calls.iter().any(|c| c["function_name"] == "write" && c["arguments"]["file_path"] == "D:/w/repo/a.js"));
    assert!(calls[0]["arguments"]["code"].as_str().unwrap().contains("apply_patch"));
    assert_eq!(doc["steps"][0]["reasoning_content"], "plan the patch");
    assert_eq!(doc["steps"][0]["metrics"]["prompt_tokens"], 700);
}
