//! A stop for an input that has not started yet.

use crate::client::string;
use serde_json::Value;

/// The input this client sent last, and whether Ctrl+C asked to stop it once it starts.
/// It names its session, so a stop pressed while another session is selected leaves it alone.
#[derive(Default)]
pub(super) struct PendingStop {
    target: Option<(String, String)>,
    armed: bool,
}

impl PendingStop {
    pub(super) fn sent(&mut self, session: &str, input: &str) {
        self.target = Some((session.to_owned(), input.to_owned()));
        self.armed = false;
    }

    /// Ctrl+C with no run in the selected session. Returns whether an input is queued there.
    pub(super) fn arm(&mut self, selected: Option<&str>) -> bool {
        let here = self.target.as_ref().is_some_and(|(session, _)| Some(session.as_str()) == selected);
        self.armed |= here;
        here
    }

    /// The session's current run is being interrupted; an input queued behind it keeps going.
    pub(super) fn forget(&mut self, session: &str) {
        if self.target.as_ref().is_some_and(|(owner, _)| owner == session) {
            *self = Self::default();
        }
    }

    /// Returns the session and run to interrupt when the armed input has just started.
    pub(super) fn on_event(&mut self, event: &Value) -> Option<(String, String)> {
        let (session, input) = self.target.as_ref()?;
        if event["stream_id"] != session.as_str() {
            return None;
        }
        let data = &event["data"];
        let direct = data["input_id"] == input.as_str();
        let started = match event["type"].as_str()? {
            "input.delivered" => direct,
            "run.started" => data["input_ids"].as_array().is_some_and(|ids| ids.iter().any(|id| id == input.as_str())),
            "input.cancelled" | "input.uncertain" if direct => {
                *self = Self::default();
                return None;
            }
            _ => false,
        };
        if !started {
            return None;
        }
        let (session, _) = self.target.take()?;
        std::mem::take(&mut self.armed).then(|| (session, string(data, "run_id")))
    }
}
