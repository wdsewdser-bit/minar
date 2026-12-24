//! A running Claude child, driven through the quota tick and a scripted bridge process.
//! The native API child is covered in `subagent_background_tests.rs`, the AGY child in `w11_review_tests.rs`.
use super::super::tests::{child_notices, finished, fixture, send, MODEL, PROVIDER};
use super::*;
use crate::runtime_bridge::w11_review_tests::Fixture;

async fn until<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let polled = async {
        loop {
            if let Some(value) = ready() {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), polled).await.unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// A parent whose account is over the threshold, and its child in the middle of a turn.
struct Running {
    f: Fixture,
    parent: String,
    child: String,
}

impl Running {
    async fn start() -> Self {
        let (f, parent, ..) = fixture().await;
        // This reading resets in five hours, later than any tick of these tests.
        send(&f, &f.service, &parent, "next-high").await;
        finished(&f, &parent, 1).await;
        let runner = f.service.sessions.lock().unwrap()[&parent].session_tool_runner.clone();
        let input = json!({"name":"scan","model":format!("{PROVIDER}/{MODEL}"),"context":"fresh","task":"child-works"});
        let (call, origin) = (CallId::new("dispatch-scan"), Some(RunId::new("test-origin")));
        let dispatched = runner.dispatch_subagent(call, input, CancellationToken::new(), origin).await;
        assert!(!dispatched.is_error, "{}", dispatched.output);
        let child = until("the child starts", || {
            f.events(&parent, "subagent.started").first()?["child_id"].as_str().map(str::to_owned)
        })
        .await;
        let running = Self { f, parent, child };
        until("its turn runs", || running.path("child-running").exists().then_some(())).await;
        running
    }

    fn path(&self, name: &str) -> PathBuf {
        self.f._dir.path().join(name)
    }

    fn tick(&self, later_ms: i64) {
        self.f.service.quota_tick(auth::now_ms() + later_ms).unwrap();
    }

    fn steers(&self) -> Vec<Value> {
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
    assert!(text.starts_with("【Harness 额度自动通知】5 小时额度已用 97.0%"), "{text}");
    assert!(text.contains("没做完的改动先提交") && text.contains("账本") && text.contains("结束本回合"), "{text}");
    let told = &child_notices(&run.f, &run.parent)[0];
    assert_eq!((&told["child_id"], &told["child_name"]), (&json!(run.child), &json!("scan")));

    let result: Value = until("a tool answers after the notice", || {
        serde_json::from_slice(&std::fs::read(run.path("tool-result.json")).ok()?).ok()
    })
    .await;
    let result = result.to_string();
    assert!(result.contains("missing.txt") && !result.contains("额度"), "{result}");

    run.tick(5_000);
    run.tick(10_000);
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
