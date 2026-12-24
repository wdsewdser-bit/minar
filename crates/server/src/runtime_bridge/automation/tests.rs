use super::*;

#[test]
fn cron_parser_handles_wildcards_steps_ranges_and_lists() {
    let c = parse_cron("*/15 9-17 * * 1,3,5").unwrap();
    assert!(c.minutes[0] && c.minutes[15] && c.minutes[30] && c.minutes[45] && !c.minutes[1]);
    assert!(c.hours[9] && c.hours[17] && !c.hours[8] && !c.hours[18]);
    assert!(c.dow[1] && c.dow[3] && c.dow[5] && !c.dow[0] && !c.dow[2]);
    assert!(parse_cron("bad cron").is_err());
    assert!(parse_cron("60 * * * *").is_err());
    assert!(parse_cron("*/0 * * * *").is_err());
}

#[test]
fn is_due_never_skips_after_5s_stall() {
    assert!(!is_due(999, 1000));
    assert!(is_due(1000, 1000));
    assert!(is_due(1000 + 6_500, 1000));
    assert!(is_due(1000 + 60_000, 1000));
    assert!(is_due(1000 + HOUR_MS - 1, 1000));
    assert!(!is_due(1000 + HOUR_MS, 1000));
    assert!(!is_due(1000 + HOUR_MS * 3, 1000));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn automation_rpc_crud_run_and_makefun_migration() {
    use super::super::test_support::{command as cmd, Fixture};
    let f = Fixture::new();
    let ws = tempfile::tempdir().unwrap();

    // Fresh DB does not synthesize any unsolicited legacy template entry.
    let initial = f.service.automation_list().unwrap();
    let autos = initial["automations"].as_array().unwrap();
    assert!(autos.is_empty(), "fresh DB should start with no unsolicited automations: {autos:?}");

    // Legacy machine `auto_makefun` config transparently migrates into `automation.list`
    // with neutral Chinese naming and can be edited/deleted cleanly without respawning.
    f.service
        .features_set(
            &f.admin,
            cmd(
                "legacy-mf",
                json!({
                    "scope": "machine",
                    "auto_makefun": {
                        "enabled": false,
                        "limit": 4,
                        "root": ws.path().to_string_lossy()
                    }
                }),
            ),
        )
        .await
        .unwrap();
    let migrated = f.service.automation_list().unwrap();
    let migrated_list = migrated["automations"].as_array().unwrap();
    let legacy_entry =
        migrated_list.iter().find(|a| a["id"] == AUTO_MAKEFUN_ID).expect("migrated legacy automation should appear");
    assert_eq!(legacy_entry["name"], "定时自动任务");
    assert_eq!(legacy_entry["concurrency_limit"], 4);
    assert!(legacy_entry["effective_root"].as_str().is_some());

    // Deleting the migrated entry permanently removes it (no resurrection on next list).
    let del_legacy =
        f.service.automation_delete(&f.admin, cmd("auto-del-legacy", json!({ "id": AUTO_MAKEFUN_ID }))).unwrap();
    assert_eq!(del_legacy["deleted"], true);
    let after_del_legacy = f.service.automation_list().unwrap();
    assert!(
        after_del_legacy["automations"].as_array().unwrap().iter().all(|a| a["id"] != AUTO_MAKEFUN_ID),
        "deleted migrated entry must not respawn"
    );

    // Save a new generic automation with cron schedule & custom completion markers.
    let saved = f
        .service
        .automation_save(
            &f.admin,
            cmd(
                "auto-save-1",
                json!({
                    "automation": {
                        "id": "nightly-audit",
                        "name": "Nightly Audit",
                        "template": "generic",
                        "enabled": false,
                        "schedule": { "kind": "cron", "expr": "0 2 * * *" },
                        "concurrency_limit": 2,
                        "workspace_root": ws.path().to_string_lossy(),
                        "prompt_template": "Run nightly audit and report [audit:done].",
                        "completion_markers": ["[audit:done]"],
                        "subagent_slots": 3,
                        "delivery_hook": "none"
                    }
                }),
            ),
        )
        .unwrap();
    assert_eq!(saved["automation"]["id"], "nightly-audit");
    assert_eq!(saved["automation"]["schedule"]["kind"], "cron");

    // Trigger automation.run manually and verify session + child_override created.
    let run = f
        .service
        .automation_run(
            &f.admin,
            cmd(
                "auto-run-1",
                json!({
                    "id": "nightly-audit",
                    "prompt_override": "Quick audit check [audit:done]"
                }),
            ),
        )
        .await
        .unwrap();
    let sid = run["session_id"].as_str().unwrap().to_owned();
    assert_eq!(run["status"], "started");
    f.finalized(&sid).await;

    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let ov = runner.child_override.as_ref().expect("generic automation sets child_override");
    assert_eq!(ov.slots, Some(3));

    // Delete generic automation cleanly.
    let del = f
        .service
        .automation_delete(
            &f.admin,
            cmd(
                "auto-del-1",
                json!({
                    "id": "nightly-audit"
                }),
            ),
        )
        .unwrap();
    assert_eq!(del["deleted"], true);
    let after = f.service.automation_list().unwrap();
    assert!(!after["automations"].as_array().unwrap().iter().any(|a| a["id"] == "nightly-audit"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_tick_still_runs_a_due_cron_exactly_once() {
    use super::super::test_support::{command as cmd, Fixture};
    let f = Fixture::new();
    let ws = tempfile::tempdir().unwrap();
    let now = auth::now_ms() / MINUTE_MS * MINUTE_MS + 20_000;
    let due = now / MINUTE_MS - 5;
    let (minute, hour, ..) = local_fields(&f.service.store, due * 60).unwrap();
    let body = json!({
        "id": "late", "name": "Late", "enabled": true, "prompt_template": "go",
        "schedule": { "kind": "cron", "expr": format!("{minute} {hour} * * *") },
        "workspace_root": ws.path().to_string_lossy(),
    });
    let automation: WorkflowAutomation = serde_json::from_value(body.clone()).unwrap();
    let checked_at = |minute: i64| {
        f.service
            .store
            .write_with(move |tx, _| {
                tx.execute(
                    "INSERT OR REPLACE INTO meta(key,value_json) VALUES('automation:slot:late',?1)",
                    [(minute * MINUTE_MS).to_string()],
                )?;
                Ok(())
            })
            .unwrap();
    };
    let claim = |at: i64| f.service.claim_generic_automation(&automation, at).unwrap();

    assert!(!claim(now), "without an earlier check nothing counts as missed");
    checked_at(due - 10);
    assert!(claim(now), "a tick five minutes late still runs the slot");
    assert!(!claim(now + 30_000), "but only once");
    checked_at(due - 10);
    assert!(!claim(now + 2 * HOUR_MS), "a slot from hours ago stays skipped");
    f.service.automation_save(&f.admin, cmd("late-save", json!({ "automation": body }))).unwrap();
    assert!(!claim(now), "saving a schedule does not run a slot that passed before the save");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_run_command_opens_one_session() {
    use super::super::test_support::{command as cmd, Fixture};
    let f = Fixture::new();
    let ws = tempfile::tempdir().unwrap();
    f.service
        .automation_save(
            &f.admin,
            cmd(
                "once-save",
                json!({ "automation": {
                    "id": "once", "name": "Once", "enabled": false, "prompt_template": "go",
                    "workspace_root": ws.path().to_string_lossy(),
                }}),
            ),
        )
        .unwrap();
    let run = cmd("once-run", json!({ "id": "once" }));
    let (first, second) =
        tokio::join!(f.service.automation_run(&f.admin, run.clone()), f.service.automation_run(&f.admin, run),);
    let first = first.unwrap();
    assert_eq!(first["session_id"], second.unwrap()["session_id"]);
    let opened: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM session WHERE json_extract(settings_json,'$.automation_id')='once'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(opened, 1);
    f.finalized(first["session_id"].as_str().unwrap()).await;
}

#[test]
fn workspace_prompt_file_is_loaded_in_public_json_and_synced_on_save() {
    let ws = tempfile::tempdir().unwrap();
    let auto_dir = ws.path().join(".auto");
    std::fs::create_dir_all(&auto_dir).unwrap();
    let real_prompt = "# Full Prompt\nLine 1\nLine 2\nReal 9KB workflow prompt.";
    std::fs::write(auto_dir.join("prompt.md"), real_prompt).unwrap();

    let cfg = auto_makefun::Settings::parse(&json!({
        "enabled": false,
        "limit": 3,
        "root": ws.path().to_string_lossy()
    }))
    .unwrap();
    let a = WorkflowAutomation::from_makefun_settings(&cfg, None);
    let public = a.to_public_json(json!({"running": 0}));
    assert_eq!(public["prompt_template"], real_prompt);
    assert!(public["prompt_file"].as_str().unwrap().ends_with("prompt.md"));
}
