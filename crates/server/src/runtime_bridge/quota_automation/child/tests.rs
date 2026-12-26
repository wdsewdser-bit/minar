//! A running Claude child, driven through the quota tick and a scripted bridge process.
//! The native API child is covered in `subagent_tests/background.rs`, the AGY child in `agy_tests/children.rs`.
use super::super::tests::{
    child_notices, finished, fixture, fixture_lead, notices, send, tick_without_writing, wait_reset, MODEL, PROVIDER,
};
use super::*;
use crate::runtime_bridge::test_support::{until, Fixture};

/// A child in the middle of a turn, whose account is over the threshold.
pub(in crate::runtime_bridge) struct Running {
    pub f: Fixture,
    pub parent: String,
    pub child: String,
}

impl Running {
    /// The parent spends the same account.
    pub async fn start() -> Self {
        let (f, parent, ..) = fixture().await;
        Self::start_below(parent.clone(), f, &parent).await
    }

    async fn start_below(parent: String, f: Fixture, on_the_account: &str) -> Self {
        // This reading resets in five hours, later than any tick that expects it to last.
        send(&f, &f.service, on_the_account, "next-high").await;
        finished(&f, on_the_account, 1).await;
        let input = json!({"name":"scan","model":format!("{PROVIDER}/{MODEL}"),"context":"fresh","task":"child-works"});
        let dispatched = f.subagent(&parent, input).await;
        assert!(!dispatched.is_error, "{}", dispatched.output);
        let child = until("the child starts", || {
            f.events(&parent, "subagent.started").first()?["child_id"].as_str().map(str::to_owned)
        })
        .await;
        let running = Self { f, parent, child };
        until("its turn runs", || running.path("child-running").exists().then_some(())).await;
        // The process has the turn a moment before the server knows that it can take messages.
        let bridge = running.f.service.registry.claude_bridge().unwrap();
        until("its turn takes messages", || bridge.has_active_turn(&running.child).then_some(())).await;
        running
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.f._dir.path().join(name)
    }

    fn tick(&self, later_ms: i64) {
        self.f.service.quota_tick(auth::now_ms() + later_ms).unwrap();
    }

    fn tick_without_news(&self, later_ms: i64) {
        tick_without_writing(&self.f, auth::now_ms() + later_ms);
    }

    pub fn steers(&self) -> Vec<Value> {
        let log = std::fs::read_to_string(self.path("steers.jsonl")).unwrap_or_default();
        log.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
    }

    fn states(&self, stream: &str) -> Vec<String> {
        child_notices(&self.f, stream).iter().map(|e| e["state"].as_str().unwrap().to_owned()).collect()
    }

    async fn both_say(&self, expected: &[&str]) {
        for stream in [&self.parent, &self.child] {
            until(&format!("{expected:?}"), || (self.states(stream) == expected).then_some(())).await;
        }
    }

    /// Turns the running child into a team lead with one idle member on the same account.
    fn join_team(&self) {
        use harness_store::{
            job_notifications::BackgroundSubagentJob,
            team::{TeamCardSpec, TeamKind},
        };
        let job = BackgroundSubagentJob {
            id: "job-running-lead".into(),
            parent: self.parent.clone(),
            child: self.child.clone(),
            origin_run: "fixture-board".into(),
            call: "running-lead".into(),
            team: Some(TeamCardSpec { task: "Lead the fixture".into(), needs: None, acceptance: None }),
        };
        let store = &self.f.service.store;
        store.write_with(move |tx, _| job.insert_with_kind(tx, 1, TeamKind::Lead)).unwrap();
        fixture_lead(&self.f, &self.child, "idle-member", false);
    }

    fn team_facts(&self, recipient: &str) -> String {
        let read = |c: &rusqlite::Connection| {
            let mut q = c.prepare("SELECT body FROM team_fact WHERE recipient=?1 AND kind='quota_notice'")?;
            let rows = q.query_map([recipient], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        };
        self.f.service.store.read_with(read).unwrap().join("\n")
    }

    async fn attempt_is_over(&self) {
        let active = &self.f.service.registry.cache_keepalive.child_notices;
        until("the attempt ends", || active.lock().unwrap().is_empty().then_some(())).await;
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_claude_child_is_told_once_through_its_own_input() {
    let run = Running::start().await;
    run.tick(0);
    run.both_say(&["told"]).await;
    let steers = run.steers();
    let text = steers[0]["content"].as_str().unwrap();
    assert!(text.starts_with("[Harness] Quota notice: the five-hour quota is 97.0% used"), "{text}");
    assert!(
        text.contains("Commit unfinished changes") && text.contains("ledger") && text.contains("end this turn"),
        "{text}"
    );
    let told = &child_notices(&run.f, &run.parent)[0];
    assert_eq!((&told["child_id"], &told["child_name"]), (&json!(run.child), &json!("scan")));
    assert_eq!(told["quota_bucket_id"], "claude:weekly");

    let result: Value = until("a tool answers after the notice", || {
        serde_json::from_slice(&std::fs::read(run.path("tool-result.json")).ok()?).ok()
    })
    .await;
    let result = result.to_string();
    assert!(result.contains("missing.txt") && !result.contains("quota"), "{result}");

    run.tick_without_news(5_000);
    run.tick_without_news(10_000);
    run.attempt_is_over().await;
    std::fs::write(run.path("finish-child"), b"").unwrap();
    until("the child ends", || run.f.events(&run.parent, "subagent.completed").pop()).await;
    assert_eq!(run.steers().len(), 1);
    run.both_say(&["told"]).await;
    run.f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_notice_is_reported_once_and_sent_again_until_it_arrives() {
    let run = Running::start().await;
    std::fs::write(run.path("refuse-steer"), b"").unwrap();
    for attempts in 1..=2 {
        run.tick(0);
        run.attempt_is_over().await;
        assert_eq!(run.steers().len(), attempts);
    }
    run.both_say(&["not_reached"]).await;
    let missed = &child_notices(&run.f, &run.parent)[0];
    assert!(missed["reason"].as_str().unwrap().contains("Context window is switching"), "{missed}");

    std::fs::remove_file(run.path("refuse-steer")).unwrap();
    run.tick(0);
    run.both_say(&["not_reached", "told"]).await;
    run.attempt_is_over().await;
    run.tick(5_000);
    run.attempt_is_over().await;
    let refused: Vec<_> = run.steers().iter().map(|steer| steer["refused"] == true).collect();
    assert_eq!(refused, [true, true, false]);
    let child = run.child.clone();
    let windows: Vec<String> = run
        .f
        .service
        .store
        .read_with(move |c| {
            let mut q = c.prepare("SELECT window FROM quota_notice WHERE session_id=?1")?;
            let rows = q.query_map([child], |r| r.get(0))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
        .unwrap();
    assert_eq!(windows, ["five_hour"]);
    run.f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_that_works_on_after_the_notice_is_shown_in_the_parent_and_keeps_running() {
    let run = Running::start().await;
    run.tick(0);
    run.both_say(&["told"]).await;
    run.attempt_is_over().await;
    run.tick(OVERDUE_MS - 60_000);
    assert_eq!(run.states(&run.parent), ["told"]);
    run.tick(OVERDUE_MS + 1_000);
    run.tick(OVERDUE_MS + 6_000);
    assert_eq!(run.states(&run.parent), ["told", "overdue"]);
    assert_eq!(run.states(&run.child), ["told"]);
    assert!(run.f.service.registry.subagent_runs.lock().unwrap().contains_key(&run.child));
    assert_eq!(run.steers().len(), 1);
    run.f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_team_member_is_told_through_its_own_input_and_not_as_a_team_fact() {
    let run = Running::start().await;
    run.join_team();
    run.tick(0);
    run.both_say(&["told"]).await;
    run.attempt_is_over().await;
    run.tick_without_news(5_000);
    run.attempt_is_over().await;
    assert_eq!(run.steers().len(), 1);
    // The weekly reading asks for nothing urgent and stays a team fact.
    let facts = run.team_facts(&run.child);
    assert!(facts.contains("weekly quota") && !facts.contains("five-hour quota"), "{facts}");
    // Its own wait lets the root wake the team after the reset.
    assert!(wait_reset(&run.f.service.store, &run.child).is_some());
    run.f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_on_another_account_works_on_and_is_woken_to_resume_its_child() {
    let (f, on_the_account, ..) = fixture().await;
    let run = Running::start_below(f.create(), f, &on_the_account).await;
    run.tick(0);
    run.both_say(&["told"]).await;
    run.attempt_is_over().await;
    run.tick_without_news(5_000);
    let reset = wait_reset(&run.f.service.store, &run.parent).expect("somebody has to resume the child");
    assert!(run.f.events(&run.parent, "input.enqueued").is_empty(), "the parent does not have to stop");

    run.f.service.quota_tick(reset + RESUME_SAFETY_MS).unwrap();
    finished(&run.f, &run.parent, 1).await;
    let wakes = notices(&run.f, &run.parent, "quota.resume");
    assert_eq!(wakes.len(), 1);
    let summary = wakes[0]["notification"]["summary"].as_str().unwrap();
    assert!(summary.contains("The subagents scan wrapped up"), "{summary}");
    assert!(summary.contains("This session itself did not stop"), "{summary}");
    run.f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lead_that_only_heard_about_a_branch_is_still_told_when_its_own_turn_runs() {
    let run = Running::start().await;
    run.join_team();
    let service = &run.f.service;
    let account = current_account(&service.registry, PROVIDER, MODEL).unwrap();
    let (lead, reset) = (run.child.clone(), auth::now_ms() + 3_600_000);
    // What a branch notice leaves behind for a lead without a turn.
    let insert = "INSERT INTO quota_notice(session_id,account,window,reset_at_ms) VALUES (?1,?2,'five_hour',?3)";
    service.store.write_with(move |tx, _| Ok(tx.execute(insert, (lead, account, reset))?)).unwrap();
    run.tick(0);
    run.both_say(&["told"]).await;
    run.attempt_is_over().await;
    run.tick(5_000);
    run.attempt_is_over().await;
    assert_eq!(run.steers().len(), 1);
    run.f.shutdown().await;
}
