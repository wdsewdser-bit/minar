use super::w11_review_tests::{command, Fixture};
use super::*;

async fn reply(f: &Fixture, sid: &str, id: &str, n: usize) {
    f.model
        .scripts
        .lock()
        .unwrap()
        .push_back(vec![ModelEvent::TextDelta {
            text: format!("answer {id}"),
        }]);
    f.service.turn_send(&f.admin, command(id, json!({
        "session_id": sid, "skip_prefetch": true, "content": [{"type":"text","text":id}],
    }))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.events(sid, "run.finished").len() < n
            || f.service
                .ensure_session(sid)
                .unwrap()
                .snapshot()
                .await
                .unwrap()
                .state
                != harness_runtime::SessionActorState::Idle
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

fn write(f: &Fixture, root: &Path, sid: &str, path: &str) {
    let mut gateway = ToolGateway::new(
        root,
        f.service.store.clone(),
        HarnessFeatures::vanilla_classic(),
    );
    gateway.attach_session(WorkspaceId::new("isolated"), SessionId::new(sid));
    gateway
        .write(
            path,
            "fixture agent write",
            harness_tools::WriteOptions::default(),
        )
        .unwrap();
}

fn state(f: &Fixture) -> (u64, u64, u64, String) {
    f.service
        .store
        .read_with(|db| {
            let journal =
                db.query_row("SELECT COALESCE(MAX(gseq),0) FROM event", [], |r| r.get(0))?;
            let commands = db.query_row("SELECT COUNT(*) FROM command_dedupe", [], |r| r.get(0))?;
            let checkpoints = db.query_row("SELECT COUNT(*) FROM checkpoint", [], |r| r.get(0))?;
            let job = db.query_row(
                "SELECT state FROM job WHERE id='preview-fixture-job'",
                [],
                |r| r.get(0),
            )?;
            Ok((journal, commands, checkpoints, job))
        })
        .unwrap()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn flashback_preview_is_readonly_and_checks_disk_and_child_drift_at_same_root_seq() {
    let f = Fixture::new();
    let sid = f.create();
    reply(&f, &sid, "preview-before", 1).await;
    let cp =
        f.service.session_get(json!({"session_id":sid})).unwrap()["active_checkpoint_id"].clone();
    reply(&f, &sid, "preview-after", 2).await;
    let child = f
        .service
        .session_create(
            &f.admin,
            command(
                "preview-child-create",
                json!({
                    "workspace_id": "isolated",
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let seed = (sid.clone(), child.clone());
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET parent_session_id=?1 WHERE id=?2",
                (&seed.0, &seed.1),
            )?;
            tx.execute(
                "INSERT INTO job(id,session_id,kind,state,spec_json,created_at_ms,updated_at_ms)
             VALUES('preview-fixture-job',?1,'exec','queued','{}',0,0)",
                [&seed.0],
            )?;
            Ok(())
        })
        .unwrap();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    write(&f, &root, &sid, "clean.txt");
    write(&f, &root, &sid, "conflict.txt");
    let rev = f.seq(&sid);
    let params = |mode: &str| json!({ "session_id":sid, "target_checkpoint_id":cp, "mode":mode });
    let review = |mode: &str| {
        f.service
            .session_revert_preview(&f.admin, params(mode))
            .unwrap()
    };
    let confirm = |id: &str, review: &Value| {
        let mut body = params(review["mode"].as_str().unwrap());
        body["expected_seq"] = review["expected_seq"].clone();
        body["reviewed_fingerprint"] = review["fingerprint"].clone();
        f.service
            .session_context_mutate(&f.admin, "session.revert", command(id, body))
    };
    let calls = f.model.started_requests.lock().unwrap().len();
    let restarted = f.restart();
    let before = state(&f);
    assert!(!restarted.sessions.lock().unwrap().contains_key(&sid));

    let both = restarted
        .session_revert_preview(&f.admin, params("both"))
        .unwrap();
    assert_eq!(both["expected_seq"], rev);
    assert_eq!(both["target_checkpoint_id"], cp);
    assert_eq!(both["path_count"], 2);
    assert_eq!(both["conflict_count"], 0);
    assert_eq!(both["context_messages_removed"], 2);
    assert!(
        !restarted.sessions.lock().unwrap().contains_key(&sid),
        "preview must not create an actor"
    );
    assert_eq!(
        state(&f),
        before,
        "preview must not write events, checkpoints, dedupe, or jobs"
    );
    assert_eq!(f.model.started_requests.lock().unwrap().len(), calls);

    let mut viewer = f.admin.clone();
    viewer.scopes = vec![harness_types::DeviceScope::Read];
    assert_eq!(
        f.service
            .session_revert_preview(&viewer, params("files_only"))
            .unwrap_err()
            .message,
        "FORBIDDEN"
    );
    let context = f
        .service
        .session_revert_preview(&viewer, params("context_only"))
        .unwrap();
    assert_eq!(context["paths"], json!([]));
    assert_eq!(context["context_messages_removed"], 2);
    assert_eq!(state(&f), before);

    let clean = review("files_only");
    assert_eq!(
        clean["paths"],
        json!([{"path":"clean.txt","action":"remove"},{"path":"conflict.txt","action":"remove"}])
    );
    std::fs::write(root.join("conflict.txt"), "external edit").unwrap();
    let conflicted = review("files_only");
    assert_eq!(conflicted["path_count"], 1);
    assert_eq!(conflicted["conflicts"][0]["path"], "conflict.txt");
    assert_eq!(
        conflicted["conflicts"][0]["code"],
        "RESTORE_EXTERNAL_MODIFIED"
    );
    assert_ne!(clean["fingerprint"], conflicted["fingerprint"]);
    assert_eq!(
        confirm("preview-external-stale", &clean)
            .await
            .unwrap_err()
            .message,
        "REVERT_PREVIEW_STALE"
    );
    assert_eq!(
        confirm("preview-external-blocked", &conflicted)
            .await
            .unwrap_err()
            .message,
        "REVERT_PREVIEW_BLOCKED"
    );
    assert_eq!(state(&f), before);
    assert_eq!(
        std::fs::read_to_string(root.join("clean.txt")).unwrap(),
        "fixture agent write"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("conflict.txt")).unwrap(),
        "external edit"
    );

    std::fs::write(root.join("conflict.txt"), "fixture agent write").unwrap();
    assert_eq!(review("files_only")["fingerprint"], clean["fingerprint"]);
    write(&f, &root, &child, "new-child.txt");
    assert_eq!(
        f.seq(&sid),
        rev,
        "the child updates only its journal stream"
    );
    let drift = state(&f);
    assert_eq!(
        confirm("preview-child-stale", &clean)
            .await
            .unwrap_err()
            .message,
        "REVERT_PREVIEW_STALE"
    );
    let reviewed = review("files_only");
    assert_eq!(reviewed["path_count"], 3);
    assert_ne!(reviewed["fingerprint"], clean["fingerprint"]);
    assert_eq!(state(&f), drift);
    assert!(root.join("new-child.txt").is_file());
    let done = confirm("preview-confirmed", &reviewed).await.unwrap();
    assert_eq!(
        done["file_report"]["restored_paths"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    for path in ["clean.txt", "conflict.txt", "new-child.txt"] {
        assert!(!root.join(path).exists());
    }
}
