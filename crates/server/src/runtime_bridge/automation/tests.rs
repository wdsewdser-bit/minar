use super::super::test_support::{command as cmd, Fixture};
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

/// The local date and time of the first `count` runs after noon (UTC) on Tuesday, 20 January 2026.
fn next_runs(expr: &str, count: usize) -> Vec<String> {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let schedule = ScheduleSpec::Cron { expr: expr.to_owned() };
    let mut now = 1_768_910_400_000;
    (0..count)
        .map(|_| {
            now = schedule.next_run(&db, now).unwrap().expect("a next run");
            let local = "SELECT strftime('%Y-%m-%d %H:%M', ?1, 'unixepoch', 'localtime')";
            db.query_row(local, [now / 1000], |r| r.get(0)).unwrap()
        })
        .collect()
}

#[test]
fn the_next_run_of_a_cron_schedule_can_be_months_away() {
    assert_eq!(next_runs("0 9 1 * *", 2), ["2026-02-01 09:00", "2026-03-01 09:00"]);
    assert_eq!(
        next_runs("*/40 8,21 15 6 *", 5)[..],
        ["2026-06-15 08:00", "2026-06-15 08:40", "2026-06-15 21:00", "2026-06-15 21:40", "2027-06-15 08:00",]
    );
    assert_eq!(next_runs("59 23 29 2 *", 1), ["2028-02-29 23:59"]);
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let never = ScheduleSpec::Cron { expr: "0 0 30 2 *".to_owned() };
    assert_eq!(never.next_run(&db, 1_768_910_400_000).unwrap(), None);
}

#[test]
fn a_cron_schedule_with_both_day_fields_runs_on_the_days_of_either() {
    let monday_or_first = ["2026-01-26 09:00", "2026-02-01 09:00", "2026-02-02 09:00"];
    assert_eq!(next_runs("0 9 1 * 1", 3), monday_or_first);
    // A star leaves the choice to the other field, also with a step: the first of the month, if it is a Sunday.
    assert_eq!(next_runs("0 9 1 * */7", 2), ["2026-02-01 09:00", "2026-03-01 09:00"]);

    let db = rusqlite::Connection::open_in_memory().unwrap();
    let minutes = "SELECT CAST(strftime('%s', ?1, 'utc') AS INTEGER) / 60";
    let at = |local: &str| db.query_row(minutes, [local], |r| r.get::<_, i64>(0)).unwrap();
    let cron = parse_cron("0 9 1 * 1").unwrap();
    for day in monday_or_first {
        let slot = at(day);
        assert_eq!(cron.last_due(&db, slot - 100, slot + 7).unwrap(), Some(slot), "{day}");
        assert_eq!(cron.last_due(&db, slot, slot + 7).unwrap(), None, "the slot of {day} is claimed");
    }
    let tuesday = at("2026-01-27 09:00");
    assert_eq!(cron.last_due(&db, tuesday - 100, tuesday + 7).unwrap(), None);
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
    assert_eq!(legacy_entry["name"], "Scheduled task");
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
    let f = Fixture::new();
    let ws = tempfile::tempdir().unwrap();
    let now = auth::now_ms() / MINUTE_MS * MINUTE_MS + 20_000;
    let due = now / MINUTE_MS - 5;
    let (hour, minute) = f
        .service
        .store
        .read_with(|db| {
            let clock =
                "SELECT strftime('%H', ?1, 'unixepoch', 'localtime'), strftime('%M', ?1, 'unixepoch', 'localtime')";
            Ok(db.query_row(clock, [due * 60], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?)
        })
        .unwrap();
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

#[test]
fn an_interval_of_whole_days_starts_at_local_midnight() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let now = 1_768_910_400_000;
    let day = 24 * HOUR_MS;
    for days in [1, 2, 7] {
        let schedule = ScheduleSpec::Interval { minutes: days * 24 * 60 };
        let first = schedule.next_run(&db, now).unwrap().unwrap();
        assert!(now < first && first <= now + i64::from(days) * day);
        assert_eq!(schedule.current_slot(&db, first).unwrap(), Some(first));
        for run in [first, schedule.next_run(&db, first).unwrap().unwrap()] {
            let local = "SELECT strftime('%H:%M', ?1, 'unixepoch', 'localtime')";
            let local: String = db.query_row(local, [run / 1000], |r| r.get(0)).unwrap();
            assert_eq!(local, "00:00", "every {days} days");
        }
    }
}

fn automation(id: &str, enabled: bool, schedule: Value, root: &Path) -> Value {
    json!({
        "id": id, "name": id, "enabled": enabled, "schedule": schedule,
        "prompt_template": "go", "workspace_root": root.to_string_lossy(),
    })
}

/// The web UI shows the next run when a schedule is saved. The first run is that one and none before it.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_schedule_waits_for_the_run_that_is_shown() {
    let f = Fixture::new();
    let ws = tempfile::tempdir().unwrap();
    for (id, schedule) in [
        ("hourly", json!({ "kind": "hourly" })),
        ("interval", json!({ "kind": "interval", "minutes": 90 })),
        ("daily", json!({ "kind": "interval", "minutes": 1440 })),
        ("cron", json!({ "kind": "cron", "expr": "* * * * *" })),
    ] {
        let saved: WorkflowAutomation =
            serde_json::from_value(automation(id, true, schedule.clone(), ws.path())).unwrap();
        let claim = |at: i64| f.service.claim_generic_automation(&saved, at).unwrap();
        let save = |command: &str| {
            let body = automation(id, true, schedule.clone(), ws.path());
            let saved = f.service.automation_save(&f.admin, cmd(command, json!({ "automation": body }))).unwrap();
            saved["automation"]["status"]["next_run_at_ms"].as_i64().unwrap()
        };
        let shown = save(&format!("{id}-new"));
        assert!(!claim(shown - 1), "{id} runs before its time");
        assert!(claim(shown), "{id}");

        // Saving it again does not swallow a run that is due.
        let slot = format!("automation:slot:{id}");
        f.service.store.write_with(move |tx, _| harness_store::meta::set(tx, &slot, &0)).unwrap();
        save(&format!("{id}-again"));
        assert!(claim(auth::now_ms()), "{id} lost its run");
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn automations_saved_at_the_same_time_are_all_kept() {
    let f = Fixture::new();
    let ws = tempfile::tempdir().unwrap();
    let ids: Vec<String> = (0..8).map(|n| format!("parallel-{n}")).collect();
    let service = &f.service;
    std::thread::scope(|threads| {
        for id in &ids {
            let body = automation(id, false, json!({ "kind": "manual" }), ws.path());
            let save = cmd(&format!("save-{id}"), json!({ "automation": body }));
            threads.spawn(|| service.automation_save(&f.admin, save).unwrap());
        }
    });
    let mut kept: Vec<String> = load_automations(&service.store).unwrap().into_iter().map(|a| a.id).collect();
    kept.sort_unstable();
    assert_eq!(kept, ids);
}

/// All settings of the machine are in one row. Writing a new row for one of them would lose the others.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_settings_that_cannot_be_read_are_not_replaced() {
    let f = Fixture::new();
    // SQLite reads this number, serde_json does not.
    let broken = r#"{"ultra_default_tiers":["high"],"number":1e999}"#;
    f.service
        .store
        .write_with(move |tx, _| {
            let sql = "INSERT INTO config_entry(scope,owner_id,revision,body_json) VALUES('machine','default',1,?1)";
            Ok(tx.execute(sql, [broken])?)
        })
        .unwrap();
    let ws = tempfile::tempdir().unwrap();
    let body = automation(AUTO_MAKEFUN_ID, false, json!({ "kind": "hourly" }), ws.path());
    f.service.automation_save(&f.admin, cmd("save", json!({ "automation": body }))).unwrap_err();
    let settings = json!({ "scope": "machine", "auto_makefun": { "enabled": false, "limit": 3 } });
    f.service.features_set(&f.admin, cmd("set", settings)).await.unwrap_err();

    assert!(load_automations(&f.service.store).unwrap().is_empty(), "half of the refused command was stored");
    let stored = "SELECT body_json FROM config_entry WHERE scope='machine'";
    let stored: String = f.service.store.read_with(|db| Ok(db.query_row(stored, [], |r| r.get(0))?)).unwrap();
    assert_eq!(stored, broken);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_start_leaves_its_reason_and_no_folder() {
    let f = Fixture::new();
    let ws = tempfile::tempdir().unwrap();
    let hourly = automation("audit", true, json!({ "kind": "hourly" }), ws.path());
    // The model was there when the automation was saved.
    let mut stored: WorkflowAutomation = serde_json::from_value(hourly.clone()).unwrap();
    stored.main_model = Some("gone/model".into());
    f.service.store.write_with(move |tx, _| save_automations(tx, &[stored])).unwrap();
    let last_error = || f.service.automation_list().unwrap()["automations"][0]["status"]["last_error"].clone();

    let refused = f.service.automation_run(&f.admin, cmd("first", json!({ "id": "audit" }))).await.unwrap_err();
    assert_eq!(refused.message, ROUTE_REFUSED);
    f.service.tick_generic_automations(auth::now_ms()).await;
    assert_eq!(std::fs::read_dir(ws.path()).unwrap().count(), 0, "the folder of a run that never was");
    assert!(last_error().as_str().is_some_and(|reason| reason.contains("gone")), "{}", last_error());
    let of_makefun = |db: &rusqlite::Connection| harness_store::meta::get_raw(db, "makefun:last_failure");
    assert_eq!(f.service.store.read_with(of_makefun).unwrap(), None, "the reason belongs to another automation");

    f.service.automation_save(&f.admin, cmd("repair", json!({ "automation": hourly }))).unwrap();
    let run = f.service.automation_run(&f.admin, cmd("second", json!({ "id": "audit" }))).await.unwrap();
    assert_eq!(last_error(), Value::Null, "a good start ends the warning");
    f.finalized(run["session_id"].as_str().unwrap()).await;
}
