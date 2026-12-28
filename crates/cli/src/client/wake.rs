//! Whether the server goes on by itself after a finished run.

use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

/// Follows the server's automatic fresh-window continuation after a finished run.
/// The server appends `context.bridge_auto_handoff_planned` (wake in ~5s),
/// `..._skipped` or `..._cancelled` under the finished run; a run that never wrote
/// a ledger entry cannot be continued, so it exits at once as before.
/// A run that ends at a batch boundary with background-job notices still queued is
/// followed too: the server opens the next run for them by itself.
/// So is a run that ends while work that it started in the background goes on: the
/// model was told that the end of that work wakes the session.
#[derive(Default)]
pub(super) struct WakeWatch {
    ledger_seen: bool,
    notices: Vec<String>,
    /// Jobs and subagents that the followed runs left in the background.
    working: HashSet<String>,
    /// How much of it has ended without a run for its notice, which may still come.
    ended: usize,
    /// Other runs already started while ours was open, with their inputs: the next
    /// run's start can be logged just before the end of the one it continues.
    pub(super) started: Vec<(String, Value)>,
    pub(super) deadline: Option<tokio::time::Instant>,
}
impl WakeWatch {
    /// Upper bounds only for servers that never answer; normal paths end on an event.
    const DECISION: Duration = Duration::from_secs(15);
    const WAKE: Duration = Duration::from_secs(90);
    /// Longer than the server lets any job run.
    const WORK: Duration = Duration::from_secs(25 * 60 * 60);
    pub(super) fn note(&mut self, kind: &str) {
        if kind == "context.bridge_ledger" {
            self.ledger_seen = true;
        }
    }
    /// Follows what `run` started in the background, from the start to the end of it.
    pub(super) fn note_work(&mut self, kind: &str, data: &Value, run: &str, now: tokio::time::Instant) {
        let (id, state) = match kind {
            "job.changed" => (&data["job_id"], data["state"].as_str()),
            "subagent.started" => (&data["child_id"], Some("running")),
            "subagent.completed" | "subagent.failed" => (&data["child_id"], None),
            _ => return,
        };
        let Some(id) = id.as_str() else { return };
        if matches!(state, Some("running" | "queued")) {
            // What another client started in this session is not ours to wait for.
            if data["background"] == true && data["origin_run_id"].as_str().is_none_or(|origin| origin == run) {
                self.working.insert(id.to_owned());
            }
        } else if self.working.remove(id) {
            self.ended += 1;
            if self.deadline.is_some() && self.working.is_empty() {
                self.deadline = Some(now + Self::WAKE);
            }
        }
    }
    /// True while a finished run is kept open only by its work in the background.
    pub(super) fn waits_for_work(&self) -> bool {
        self.deadline.is_some() && !self.working.is_empty()
    }
    /// True when the CLI must keep listening for a continuation after a clean finish.
    pub(super) fn finished(&mut self, clean: bool, now: tokio::time::Instant) -> bool {
        let wait = if !self.working.is_empty() {
            Some(Self::WORK)
        } else if !self.notices.is_empty() {
            Some(Self::WAKE)
        } else {
            (self.ledger_seen || self.ended > 0).then_some(Self::DECISION)
        };
        self.deadline = wait.filter(|_| clean).map(|wait| now + wait);
        self.deadline.is_some()
    }
    /// Job notices the finished run left for the run the server starts next.
    pub(super) fn note_finish(&mut self, data: &Value) {
        if data["reason"] != "batch_boundary" {
            return;
        }
        self.notices = data["pending_input_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|id| id.starts_with("jinp_notif-"))
            .map(str::to_owned)
            .collect();
    }
    /// The run that already continues the finished one, if its start came first.
    pub(super) fn already_continued(&self) -> Option<(String, Value)> {
        self.started.iter().find(|(_, inputs)| self.continues(inputs)).cloned()
    }
    /// True when a run started with these inputs continues the finished one.
    pub(super) fn continues(&self, input_ids: &Value) -> bool {
        let any_notice = self.ended > 0 || !self.working.is_empty();
        self.deadline.is_some()
            && input_ids.as_array().into_iter().flatten().filter_map(Value::as_str).any(|id| {
                id.starts_with("jinp_context-wake-")
                    || any_notice && id.starts_with("jinp_notif-")
                    || self.notices.iter().any(|n| n == id)
            })
    }
    /// True when waiting is over without a continuation.
    pub(super) fn settled(&mut self, kind: &str, now: tokio::time::Instant) -> bool {
        if self.deadline.is_none() || !self.notices.is_empty() || self.ended > 0 || !self.working.is_empty() {
            return false;
        }
        match kind {
            "context.bridge_auto_handoff_planned" => {
                self.deadline = Some(now + Self::WAKE);
                false
            }
            "context.bridge_auto_handoff_skipped" | "context.bridge_auto_handoff_cancelled" => true,
            _ => false,
        }
    }
    /// The followed run is now the one that these inputs started.
    pub(super) fn resumed(&mut self, input_ids: &Value) {
        let ids = input_ids.as_array().into_iter().flatten().filter_map(Value::as_str);
        let ended = self.ended.saturating_sub(ids.filter(|id| id.starts_with("jinp_notif-")).count());
        *self = Self { working: std::mem::take(&mut self.working), ended, ..Self::default() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wake_watch_waits_only_for_a_planned_continuation() {
        let now = tokio::time::Instant::now();
        // No ledger written in the run: nothing can be scheduled, exit immediately.
        let mut w = WakeWatch::default();
        assert!(!w.finished(true, now));
        // Non-clean finish never waits.
        let mut w = WakeWatch::default();
        w.note("context.bridge_ledger");
        assert!(!w.finished(false, now));
        // Ledger written and clean finish: wait for the server's decision.
        let mut w = WakeWatch::default();
        w.note("context.bridge_ledger");
        assert!(w.finished(true, now));
        assert!(!w.settled("message.finalized", now));
        assert!(!w.settled("context.bridge_auto_handoff_planned", now));
        assert!(w.deadline.unwrap() > now + WakeWatch::DECISION);
        assert!(w.settled("context.bridge_auto_handoff_cancelled", now));
        // An explicit skip ends the wait.
        let mut w = WakeWatch::default();
        w.note("context.bridge_ledger");
        assert!(w.finished(true, now));
        assert!(w.settled("context.bridge_auto_handoff_skipped", now));
        // The continuation run starts fresh.
        w.resumed(&json!(["jinp_context-wake-1"]));
        assert!(w.deadline.is_none() && !w.ledger_seen);
    }

    #[test]
    fn wake_watch_follows_queued_job_notices() {
        let now = tokio::time::Instant::now();
        let boundary = json!({"status":"succeeded","reason":"batch_boundary","pending_input_ids":["jinp_notif-job-1"]});
        let mut w = WakeWatch::default();
        w.note_finish(&boundary);
        assert!(w.finished(true, now));
        // A handoff decision must not end the wait for a queued notice.
        assert!(!w.settled("context.bridge_auto_handoff_skipped", now));
        assert!(!w.continues(&json!(["jinp_someone-else"])));
        assert!(w.continues(&json!(["jinp_notif-job-1"])));
        w.resumed(&json!(["jinp_notif-job-1"]));
        assert!(!w.continues(&json!(["jinp_notif-job-1"])) && !w.finished(true, now));
        // The next run may be logged as started before the finished one ends.
        let mut w = WakeWatch::default();
        w.started.push(("run-x".into(), json!(["jinp_someone-else"])));
        w.started.push(("run-2".into(), json!(["jinp_notif-job-1"])));
        assert_eq!(w.already_continued(), None);
        w.note_finish(&boundary);
        assert!(w.finished(true, now));
        assert_eq!(w.already_continued().map(|(run, _)| run).as_deref(), Some("run-2"));
        // Stopped or failed runs, other inputs and other reasons still exit at once.
        let mut w = WakeWatch::default();
        w.note_finish(&boundary);
        assert!(!w.finished(false, now));
        for data in [
            json!({"reason":"batch_boundary","pending_input_ids":["jinp_user"]}),
            json!({"reason":"succeeded","pending_input_ids":["jinp_notif-job-1"]}),
        ] {
            let mut w = WakeWatch::default();
            w.note_finish(&data);
            assert!(!w.finished(true, now));
        }
    }

    #[test]
    fn wake_watch_waits_for_work_in_the_background() {
        let now = tokio::time::Instant::now();
        let job =
            |id: &str, state: &str, run: &str| json!({"job_id":id,"state":state,"background":true,"origin_run_id":run});
        let succeeded = json!({"status":"succeeded","reason":"succeeded","pending_input_ids":[]});
        let mut w = WakeWatch::default();
        w.note_work("job.changed", &job("other", "running", "run-0"), "run-1", now);
        w.note_work("job.changed", &json!({"job_id":"front","state":"running","background":false}), "run-1", now);
        w.note_finish(&succeeded);
        assert!(!w.finished(true, now), "nothing of this run goes on");

        w.note_work("job.changed", &job("train", "running", "run-1"), "run-1", now);
        w.note_work("subagent.started", &json!({"child_id":"child","background":true}), "run-1", now);
        assert!(w.finished(true, now) && w.waits_for_work());
        assert!(w.deadline.unwrap() > now + Duration::from_secs(24 * 60 * 60));
        assert!(!w.settled("context.bridge_auto_handoff_skipped", now));
        w.note_work("job.changed", &job("train", "succeeded", "run-1"), "run-1", now);
        assert!(w.waits_for_work() && w.continues(&json!(["jinp_notif-job-train"])));
        assert!(!w.continues(&json!(["jinp_someone-else"])));

        // The next run ends while the subagent of the first one still works.
        w.resumed(&json!(["jinp_notif-job-train"]));
        assert!(w.finished(true, now) && w.waits_for_work());
        w.note_work("subagent.completed", &json!({"child_id":"child","background":true}), "run-2", now);
        assert_eq!(w.deadline, Some(now + WakeWatch::WAKE));
        assert!(w.continues(&json!(["jinp_notif-subagent-1"])));
        w.resumed(&json!(["jinp_notif-subagent-1"]));
        assert!(!w.finished(true, now), "all of it has been read");

        // Work that ended in the run: its notice can start a run right after this one.
        w.note_work("job.changed", &job("quick", "running", "run-3"), "run-3", now);
        w.note_work("job.changed", &job("quick", "succeeded", "run-3"), "run-3", now);
        assert!(w.finished(true, now) && !w.waits_for_work());
        assert_eq!(w.deadline, Some(now + WakeWatch::DECISION));
        // A stopped or failed run does not wait.
        w.note_work("job.changed", &job("long", "running", "run-3"), "run-3", now);
        assert!(!w.finished(false, now));
    }
}
