//! Whether the server goes on by itself after a finished run.

use serde_json::Value;
use std::time::Duration;

/// Follows the server's automatic fresh-window continuation after a finished run.
/// The server appends `context.bridge_auto_handoff_planned` (wake in ~5s),
/// `..._skipped` or `..._cancelled` under the finished run; a run that never wrote
/// a ledger entry cannot be continued, so it exits at once as before.
/// A run that ends at a batch boundary with background-job notices still queued is
/// followed too: the server opens the next run for them by itself.
#[derive(Default)]
pub(super) struct WakeWatch {
    ledger_seen: bool,
    notices: Vec<String>,
    /// Other runs already started while ours was open, with their inputs: the next
    /// run's start can be logged just before the end of the one it continues.
    pub(super) started: Vec<(String, Value)>,
    pub(super) deadline: Option<tokio::time::Instant>,
}
impl WakeWatch {
    /// Upper bounds only for servers that never answer; normal paths end on an event.
    const DECISION: Duration = Duration::from_secs(15);
    const WAKE: Duration = Duration::from_secs(90);
    pub(super) fn note(&mut self, kind: &str) {
        if kind == "context.bridge_ledger" {
            self.ledger_seen = true;
        }
    }
    /// True when the CLI must keep listening for a continuation after a clean finish.
    pub(super) fn finished(&mut self, clean: bool, now: tokio::time::Instant) -> bool {
        let wait = if self.notices.is_empty() { self.ledger_seen.then_some(Self::DECISION) } else { Some(Self::WAKE) };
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
    pub(super) fn already_continued(&self) -> Option<String> {
        self.started.iter().find(|(_, inputs)| self.continues(inputs)).map(|(run, _)| run.clone())
    }
    /// True when a run started with these inputs continues the finished one.
    pub(super) fn continues(&self, input_ids: &Value) -> bool {
        self.deadline.is_some()
            && input_ids
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|id| id.starts_with("jinp_context-wake-") || self.notices.iter().any(|n| n == id))
    }
    /// True when waiting is over without a continuation.
    pub(super) fn settled(&mut self, kind: &str, now: tokio::time::Instant) -> bool {
        if self.deadline.is_none() || !self.notices.is_empty() {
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
    pub(super) fn resumed(&mut self) {
        *self = Self::default();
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
        w.resumed();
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
        w.resumed();
        assert!(!w.continues(&json!(["jinp_notif-job-1"])) && !w.finished(true, now));
        // The next run may be logged as started before the finished one ends.
        let mut w = WakeWatch::default();
        w.started.push(("run-x".into(), json!(["jinp_someone-else"])));
        w.started.push(("run-2".into(), json!(["jinp_notif-job-1"])));
        assert_eq!(w.already_continued(), None);
        w.note_finish(&boundary);
        assert!(w.finished(true, now));
        assert_eq!(w.already_continued().as_deref(), Some("run-2"));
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
}
