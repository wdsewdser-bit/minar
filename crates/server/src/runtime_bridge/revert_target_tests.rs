use super::test_support::{command, Fixture};
use super::*;
pub(super) async fn send(f: &Fixture, sid: &str, id: &str) {
    let count = f.events(sid, "run.finished").len();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: format!("answer {id}") }]);
    f.service
        .turn_send(
            &f.admin,
            command(id, json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":id}]})),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(sid, "run.finished").len() == count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn decision_request_and_prefetch_history_exclude_reverted_reply() {
    use super::decision_settings_tests::{config, mock};
    let f = Fixture::new();
    let sid = f.create();
    send(&f, &sid, "keep-answer-alpha").await;
    send(&f, &sid, "discard-answer-beta").await;
    f.service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "discard-decision-history",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"mode":"context_only",
                }),
            ),
        )
        .await
        .unwrap();
    let ctx = f.service.ensure_session(&sid).unwrap().context_snapshot().await.unwrap();
    let recent = prefetch_context::prefetch_recent_turns(&ctx.window_messages).join(
        "
",
    );
    assert!(recent.contains("answer keep-answer-alpha"));
    assert!(!recent.contains("discard-answer-beta"));

    let (endpoint, calls, seen, task) = mock(200, 0, 0.8).await;
    let mut cfg = config(endpoint);
    cfg.auto_tier_shadow = true;
    f.service.registry.configure_decision(cfg);
    send(&f, &sid, "next-after-revert").await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let request = seen.lock().unwrap().to_string();
    assert!(request.contains("answer keep-answer-alpha"), "{request}");
    assert!(!request.contains("discard-answer-beta"), "{request}");
    task.abort();
    let _ = task.await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_revert_undoes_latest_turn_then_single_turn_to_empty() {
    let f = Fixture::new();
    let sid = f.create();
    send(&f, &sid, "first").await;
    send(&f, &sid, "second").await;
    for (id, remaining) in [("undo-second", 1), ("undo-first", 0)] {
        f.service
            .session_context_mutate(
                &f.admin,
                "session.revert",
                command(id, json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"context_only"})),
            )
            .await
            .unwrap();
        let timeline = f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
        assert_eq!(timeline["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user").count(), remaining);
    }
    let seq = f.seq(&sid);
    let error = f
        .service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command("empty", json!({"session_id":sid,"expected_seq":seq,"mode":"context_only"})),
        )
        .await
        .unwrap_err();
    assert_eq!(error.message, "NOTHING_TO_REVERT");
    assert_eq!(f.seq(&sid), seq);
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsent_context_revert_can_be_undone_once() {
    let f = Fixture::new();
    let sid = f.create();
    send(&f, &sid, "first").await;
    send(&f, &sid, "second").await;
    let users = |f: &Fixture| {
        f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .count()
    };
    let call = |id: &'static str, undo: bool| {
        f.service.session_context_mutate(
            &f.admin,
            "session.revert",
            command(id, json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"context_only","undo":undo})),
        )
    };
    assert_eq!(call("nothing", true).await.unwrap_err().message, "NOTHING_TO_UNDO");
    call("revert", false).await.unwrap();
    assert_eq!(users(&f), 1);
    assert!(pending_backend_context(&f.service.store, &sid, "claude").unwrap().is_some());
    call("undo", true).await.unwrap();
    assert_eq!(users(&f), 2);
    assert!(pending_backend_context(&f.service.store, &sid, "claude").unwrap().is_none());
    assert_eq!(call("twice", true).await.unwrap_err().message, "NOTHING_TO_UNDO");
    send(&f, &sid, "third").await;
    assert_eq!(users(&f), 3);
    call("revert-again", false).await.unwrap();
    send(&f, &sid, "replacement").await;
    assert_eq!(call("too-late", true).await.unwrap_err().message, "NOTHING_TO_UNDO");
    assert_eq!(users(&f), 3);
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn current_checkpoint_noop_emits_no_events_and_no_checkpoint() {
    let f = Fixture::new();
    let sid = f.create();
    send(&f, &sid, "one").await;
    let cp =
        f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap()["active_checkpoint_id"].clone();
    assert!(cp.is_string(), "{cp}");
    let seq = f.seq(&sid);
    let cps = f.events(&sid, "checkpoint.sealed").len();
    for mode in ["context_only", "files_only", "both"] {
        let error = f
            .service
            .session_context_mutate(
                &f.admin,
                "session.revert",
                command(mode, json!({"session_id":sid,"expected_seq":seq,"mode":mode,"target_checkpoint_id":cp})),
            )
            .await
            .unwrap_err();
        assert_eq!(error.message, "NOTHING_TO_REVERT");
        assert_eq!(f.seq(&sid), seq);
        assert_eq!(f.events(&sid, "checkpoint.sealed").len(), cps);
    }
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_user_boundary_applies_to_files_and_context_independently() {
    let f = Fixture::new();
    let sid = f.create();
    send(&f, &sid, "first").await;
    let root = f.service.resolve_workspace_path("isolated").unwrap();

    {
        let mut gateway = ToolGateway::new(&root, f.service.store.clone(), HarnessFeatures::vanilla_classic());
        gateway.attach_session(WorkspaceId::new("isolated"), SessionId::new(&sid));
        gateway.write("revert-target.txt", "before", harness_tools::WriteOptions::default()).unwrap();
    }
    send(&f, &sid, "second").await;
    let second = f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap()["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|m| m["role"] == "user")
        .unwrap()["message_id"]
        .clone();
    {
        let mut gateway = ToolGateway::new(&root, f.service.store.clone(), HarnessFeatures::vanilla_classic());
        gateway.attach_session(WorkspaceId::new("isolated"), SessionId::new(&sid));
        gateway
            .write("revert-target.txt", "after", harness_tools::WriteOptions { force: true, ..Default::default() })
            .unwrap();
    }
    f.service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "files-before-second",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"files_only","before_message_id":second}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(root.join("revert-target.txt")).unwrap(), "before");
    let timeline = f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
    assert_eq!(timeline["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user").count(), 2);
    f.service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "context-before-second",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"context_only","before_message_id":second}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap()["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .count(),
        1
    );
}

fn create_rewind_ultra_root(f: &Fixture, command_id: &str) -> String {
    f.service
        .session_create(
            &f.admin,
            command(
                command_id,
                json!({
                    "workspace_id":"isolated", "ultra":true, "baseline_tier":"med",
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn admit_rewind_team_child(f: &Fixture, parent: &str, child: &str, kind: harness_store::team::TeamKind) {
    use harness_store::{job_notifications::BackgroundSubagentJob, team::TeamCardSpec};

    // Use the real team/session admission, but leave workers idle. The rewind
    // must use their durable ancestry even without a live agent to enumerate.
    sessions::insert_api_child_session(
        &f.service.dispatcher,
        parent,
        child,
        "test",
        "one",
        Tier::Med,
        ThinkingLevel::Off,
        &HarnessFeatures::default(),
        subagent::api::ChildSettings { readonly: false, max_rollovers: 0, native_claude: false },
        sessions::ChildSessionMeta {
            name_base: child,
            task_summary: "write fixture files",
            call_id: child,
            trigger: "explicit",
            trigger_reason: None,
            brief: "write fixture files",
            readonly: false,
            automatic: false,
        },
        Some(BackgroundSubagentJob {
            id: format!("job-{child}"),
            parent: parent.into(),
            origin_run: format!("run-{parent}"),
            child: child.into(),
            call: child.into(),
            team: Some(TeamCardSpec { task: "write fixture files".into(), needs: None, acceptance: None }),
        }),
        Some(kind),
    )
    .unwrap();
}

fn rewind_checkpoint(f: &Fixture, sid: &str) -> Value {
    let cp =
        f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap()["active_checkpoint_id"].clone();
    assert!(cp.is_string(), "{cp}");
    cp
}

fn rewind_fixture_write(f: &Fixture, sid: &str, path: &str, contents: &str) {
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let mut gateway = ToolGateway::new(&root, f.service.store.clone(), HarnessFeatures::vanilla_classic());
    gateway.attach_session(WorkspaceId::new("isolated"), SessionId::new(sid));
    gateway.write(path, contents, harness_tools::WriteOptions { force: true, ..Default::default() }).unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_rewind_tracks_ultra_members_and_isolates_same_workspace_roots() {
    use harness_store::team::TeamKind::{Lead, OneShot};

    let f = Fixture::new();
    let sid = create_rewind_ultra_root(&f, "own-root");
    let other = create_rewind_ultra_root(&f, "other-root");
    admit_rewind_team_child(&f, &sid, "own-lead", Lead);
    admit_rewind_team_child(&f, "own-lead", "own-member", OneShot);
    admit_rewind_team_child(&f, &other, "other-lead", Lead);
    admit_rewind_team_child(&f, "other-lead", "other-member", OneShot);
    let revert = |who: &str, id: &str, mode: &str, cp: &Value| {
        f.service.session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                id,
                json!({
                    "session_id":who, "expected_seq":f.seq(who), "target_checkpoint_id":cp, "mode":mode,
                }),
            ),
        )
    };
    let disk = f.service.resolve_workspace_path("isolated").unwrap();

    send(&f, &other, "other anchor").await;
    let other_cp = rewind_checkpoint(&f, &other);
    rewind_fixture_write(&f, "other-member", "other-undone.txt", "not ours");
    send(&f, &sid, "root anchor").await;
    let before = rewind_checkpoint(&f, &sid);
    // An unrelated change was present at the root's checkpoint, then restored
    // by its own root. It must not render our root's checkpoint unreachable.
    revert(&other, "other rollback", "files_only", &other_cp).await.unwrap();
    assert!(!disk.join("other-undone.txt").exists());

    rewind_fixture_write(&f, "own-member", "overlap.txt", "ours");
    rewind_fixture_write(&f, "other-member", "overlap.txt", "other edit");
    send(&f, &sid, "after the conflicted file").await;
    let conflicted = rewind_checkpoint(&f, &sid);
    rewind_fixture_write(&f, "own-member", "member-only.txt", "member result");
    rewind_fixture_write(&f, "other-member", "other-kept.txt", "not ours");
    send(&f, &sid, "after the clean file").await;
    let after = rewind_checkpoint(&f, &sid);

    revert(&sid, "context-back", "context_only", &before).await.unwrap();
    assert_eq!(std::fs::read(disk.join("member-only.txt")).unwrap(), b"member result");
    assert_eq!(
        revert(&sid, "files-still-intact", "files_only", &after).await.unwrap_err().message,
        "NOTHING_TO_REVERT"
    );

    let out = revert(&sid, "root file rollback", "files_only", &before).await.unwrap();
    assert_eq!(out["file_report"]["restored_paths"], json!(["member-only.txt"]), "{out}");
    assert_eq!(out["file_report"]["conflicts"][0]["path_display"], "overlap.txt", "{out}");
    assert_eq!(out["file_report"]["conflicts"].as_array().unwrap().len(), 1, "{out}");
    assert!(!disk.join("member-only.txt").exists());
    assert_eq!(std::fs::read(disk.join("overlap.txt")).unwrap(), b"other edit");
    assert_eq!(std::fs::read(disk.join("other-kept.txt")).unwrap(), b"not ours");

    // Only the checkpoint containing the actually restored change is blocked.
    let seq = f.seq(&sid);
    assert_eq!(
        revert(&sid, "conflict-not-restored", "files_only", &conflicted).await.unwrap_err().message,
        "NOTHING_TO_REVERT"
    );
    for mode in ["both", "files_only"] {
        let err = revert(&sid, mode, mode, &after).await.unwrap_err();
        assert_eq!(err.message, "UNREACHABLE_FILE_CHECKPOINT");
        assert_eq!(f.seq(&sid), seq);
        assert!(!disk.join("member-only.txt").exists());
    }
    revert(&sid, "context-forward", "context_only", &after).await.unwrap();
    assert!(!disk.join("member-only.txt").exists());
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewind_squash_summarizes_ultra_member_writes_without_restoring_them() {
    use harness_store::team::TeamKind::{Lead, Resident};

    let f = Fixture::new();
    *f.model.caps.lock().unwrap() = Some(RequestCapabilities::native_api(300));
    let sid = create_rewind_ultra_root(&f, "summary-own-root");
    let other = create_rewind_ultra_root(&f, "summary-other-root");
    admit_rewind_team_child(&f, &sid, "summary-lead", Lead);
    admit_rewind_team_child(&f, "summary-lead", "summary-resident", Resident);
    send(&f, &sid, "before writing").await;
    let before = rewind_checkpoint(&f, &sid);
    rewind_fixture_write(&f, "summary-resident", "member-evidence.txt", "member's actual change");
    rewind_fixture_write(&f, &other, "other-evidence.txt", "outside change");
    send(&f, &sid, "summarize what changed").await;

    let out = f
        .service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command(
                "summarize-branch",
                json!({
                    "session_id":sid, "expected_seq":f.seq(&sid), "target_checkpoint_id":before, "mode":"rewind_squash",
                }),
            ),
        )
        .await
        .unwrap();
    let summary = out["squash_outcome"]["summary"].as_str().unwrap_or_default();
    assert!(summary.contains("member-evidence.txt"), "{out}");
    assert!(!summary.contains("other-evidence.txt"), "{out}");
    let disk = f.service.resolve_workspace_path("isolated").unwrap();
    assert_eq!(std::fs::read(disk.join("member-evidence.txt")).unwrap(), b"member's actual change");
    assert_eq!(std::fs::read(disk.join("other-evidence.txt")).unwrap(), b"outside change");

    let out = f
        .service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "rewind-branch",
                json!({
                    "session_id":sid, "expected_seq":f.seq(&sid), "target_checkpoint_id":before, "mode":"both",
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(out["file_report"]["restored_paths"], json!(["member-evidence.txt"]), "{out}");
    assert!(!disk.join("member-evidence.txt").exists());
    assert_eq!(std::fs::read(disk.join("other-evidence.txt")).unwrap(), b"outside change");
    f.shutdown().await;
}

async fn send_failing(f: &Fixture, sid: &str, id: &str) {
    let count = f.events(sid, "run.finished").len();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: format!("partial {id}") }]);
    *f.model.failure_after_script.lock().unwrap() =
        Some(ProviderError::Transport { message: "connection reset by peer".into(), retryable: false });
    f.service
        .turn_send(
            &f.admin,
            command(id, json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":id}]})),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(sid, "run.finished").len() == count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
fn user_ids(f: &Fixture, sid: &str) -> Vec<String> {
    f.service
        .store
        .read_with(|c| {
            let mut q = c.prepare(
                "SELECT id FROM message WHERE session_id=?1 AND role='user' AND is_squashed=0 ORDER BY finalized_seq",
            )?;
            let r = q.query_map([sid], |r| r.get::<_, String>(0))?;
            Ok(r.map(|x| x.unwrap()).collect())
        })
        .unwrap()
}
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_model_unavailable_never_uses_tier_backup() {
    let f = Fixture::new();
    let sid = f.create();
    f.service
        .session_update(
            &f.admin,
            command(
                "pin-primary",
                json!({
                    "session_id":sid,"expected_seq":f.seq(&sid),"patch":{"explicit_model":"test/one"}
                }),
            ),
        )
        .await
        .unwrap();
    f.service.registry.register(ProviderEntry {
        id: "backup".into(),
        kind: "responses".into(),
        base_url: String::new(),
        models: vec!["two".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    f.service
        .store
        .write_with(|tx, _| {
            tx.execute(
                "UPDATE tier_binding SET fallback_provider_id='backup',fallback_model_id='two',fallback_thinking='low'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    f.service.registry.set_test_availability("test", false);
    f.service.registry.set_test_availability("backup", true);
    send(&f, &sid, "no-fallback").await;
    let finished = f.events(&sid, "run.finished");
    assert_eq!(finished[0]["status"], "failed");
    assert!(finished[0]["reason"].as_str().unwrap().contains("test/one"), "{finished:?}");
    assert!(f.model.requests.lock().unwrap().is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_model_survives_failed_turn_catalog_refresh_revert_and_window_change() {
    let f = Fixture::new();
    let sid = f.create();
    for (id, patch) in [("pin", json!({"explicit_model":"test/two"})), ("effort", json!({"thinking":"high"}))] {
        f.service
            .session_update(
                &f.admin,
                command(
                    id,
                    json!({
                        "session_id":sid, "expected_seq":f.seq(&sid), "patch":patch
                    }),
                ),
            )
            .await
            .unwrap();
    }
    send_failing(&f, &sid, "failed-explicit").await;
    assert_eq!(f.events(&sid, "run.finished")[0]["status"], "failed");
    f.service.refresh_catalog_sessions().await.unwrap();
    f.service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "undo-explicit",
                json!({
                    "session_id":sid, "expected_seq":f.seq(&sid), "mode":"context_only",
                    "before_message_id":user_ids(&f,&sid)[0]
                }),
            ),
        )
        .await
        .unwrap();
    send(&f, &sid, "retry-explicit").await;
    f.service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command(
                "change-window",
                json!({
                    "session_id":sid, "expected_seq":f.seq(&sid), "mode":"skeletal_handoff"
                }),
            ),
        )
        .await
        .unwrap();
    send(&f, &sid, "after-window").await;
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests.iter() {
        assert_eq!(request.provider_id.as_str(), "test");
        assert_eq!(request.model_id, "two");
        assert_eq!(request.thinking, ThinkingLevel::High);
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_api_run_finalizes_once_and_retry_discards_abandoned_text() {
    let f = Fixture::new();
    let sid = f.create();
    send_failing(&f, &sid, "failed-input").await;
    assert_eq!(f.events(&sid, "run.finished")[0]["status"], "failed");
    assert_eq!(f.events(&sid, "checkpoint.sealed").len(), 1);
    let finalized = f.events(&sid, "message.finalized");
    assert_eq!(finalized.iter().filter(|e| e["role"] == "assistant").count(), 1);

    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "abandoned 文本".into() }]);
    *f.model.failure_after_script.lock().unwrap() =
        Some(ProviderError::Transport { message: "error decoding response body".into(), retryable: true });
    // Hold each stream after its first delta so the assertion sees the live
    // retry frame, not just the canonical answer after finalization.
    let first = Arc::new(tokio::sync::Notify::new());
    let retry = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(first.clone());
    let preview = async {
        while f.service.dispatcher.live_message_ids(&sid).is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        *f.model.pause_after_first.lock().unwrap() = Some(retry.clone());
        first.notify_one();
        while !f.events(&sid, "message.part").iter().any(|p| p["text"] == "answer continue") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let replay = f
            .service
            .dispatcher
            .begin(
                &f.admin,
                crate::replay::Subscribe {
                    session_ids: vec![sid.clone()],
                    include_global: false,
                    mode: "baseline".into(),
                    cursor: None,
                },
            )
            .unwrap();
        assert!(replay
            .notifications
            .iter()
            .flat_map(|n| n["params"]["live_blocks"].as_array().into_iter().flatten())
            .any(|b| b["text"] == "answer continue"));
        retry.notify_one();
    };
    let (_, observed) = tokio::join!(send(&f, &sid, "continue"), tokio::time::timeout(Duration::from_secs(5), preview));
    observed.unwrap();
    assert_eq!(f.events(&sid, "run.finished")[1]["status"], "succeeded");
    send(&f, &sid, "check").await;
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[1].messages, requests[2].messages);
    let history = serde_json::to_string(&requests[3].messages).unwrap();
    assert!(history.contains("partial failed-input") && history.contains("answer continue"));
    assert!(!history.contains("abandoned"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn revert_before_user_message_of_failed_run_after_window_change_succeeds() {
    let f = Fixture::new();
    let sid = f.create();
    send(&f, &sid, "first").await;
    f.service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command("new-window", json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"skeletal_handoff"})),
        )
        .await
        .unwrap();
    send_failing(&f, &sid, "failed-turn").await;
    let ids = user_ids(&f, &sid);
    assert_eq!(ids.len(), 2, "{ids:?}");
    let target = ids[1].clone();
    let preview = f
        .service
        .session_revert_preview(&f.admin, json!({"session_id":sid,"mode":"context_only","before_message_id":target}))
        .unwrap();
    assert_eq!(preview["expected_seq"], f.seq(&sid));
    f.service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "revert-failed",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"context_only","before_message_id":target}),
            ),
        )
        .await
        .unwrap();
    assert_eq!(user_ids(&f, &sid), vec![ids[0].clone()]);
    let unknown = f
        .service
        .session_revert_preview(
            &f.admin,
            json!({"session_id":sid,"mode":"context_only","before_message_id":"umsg_missing"}),
        )
        .unwrap_err();
    assert_ne!(unknown.message, "NOTHING_TO_REVERT");
}

// 配对设备确实没有 exec；仅文件/双回退拒绝不是供应商问题，不能放宽安全边界。
// Paired phone scopes lack exec; file revert denial is real authorization, not provider health.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_file_revert_requires_exec_but_context_revert_does_not() {
    let f = Fixture::new();
    let sid = f.create();
    f.service
        .turn_send(
            &f.admin,
            command(
                "r2-revert-seed",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let mut paired = f.admin.clone();
    paired.scopes =
        vec![harness_types::DeviceScope::Read, harness_types::DeviceScope::Send, harness_types::DeviceScope::Approve];
    let cp = f.service.session_get(json!({"session_id":sid})).unwrap()["active_checkpoint_id"].clone();
    for mode in ["files_only", "both"] {
        let error = f
            .service
            .session_context_mutate(
                &paired,
                "session.revert",
                command(
                    mode,
                    json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":cp,"mode":mode}),
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(error.message, "FORBIDDEN");
    }
    f.service
        .session_context_mutate(
            &paired,
            "session.revert",
            command(
                "r2-context",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":cp,"mode":"context_only"}),
            ),
        )
        .await
        .unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_paired_single_user_device_can_revert_files_and_both() {
    let f = Fixture::new();
    let sid = f.create();
    let now = auth::now_ms();
    let (code, _) = auth::Auth::new(f.service.store.clone())
        .create_pair_short(
            &f.admin,
            vec![
                harness_types::DeviceScope::Read,
                harness_types::DeviceScope::Send,
                harness_types::DeviceScope::Approve,
                harness_types::DeviceScope::Exec,
            ],
            120,
            now,
        )
        .unwrap();
    let auth = auth::Auth::new(f.service.store.clone());
    let (_, token) = auth.consume(&code, "own phone", "web", false, now).unwrap();
    let phone = auth.by_token(&token, now).unwrap();
    assert!(phone.scopes.contains(&harness_types::DeviceScope::Exec));
    f.service
        .turn_send(
            &f.admin,
            command(
                "exec-seed",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let cp = f.service.session_get(json!({"session_id":sid})).unwrap()["active_checkpoint_id"].clone();
    for mode in ["files_only", "both"] {
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        let mut gateway = ToolGateway::new(&root, f.service.store.clone(), HarnessFeatures::vanilla_classic());
        gateway.attach_session(WorkspaceId::new("isolated"), SessionId::new(&sid));
        gateway.write("paired-revert.txt", "own file", harness_tools::WriteOptions::default()).unwrap();
        assert!(root.join("paired-revert.txt").exists());
        f.service
            .session_context_mutate(
                &phone,
                "session.revert",
                command(
                    mode,
                    json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":cp,"mode":mode}),
                ),
            )
            .await
            .unwrap();
        assert!(!root.join("paired-revert.txt").exists());
    }
}
