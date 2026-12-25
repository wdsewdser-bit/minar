//! Notices that a model repeats a tool call that fails.
//!
//! The same call or the same error `TOOL_LOOP_NUDGE_AT` times in a row: the model is told so. `TOOL_LOOP_FAILURE_LIMIT` times:
//! someone looks at the failures and gives a hint. After `TOOL_LOOP_MAX_DIAGNOSES` hints the run ends. A call that works
//! ends the count.
//!
//! The actor counts the calls that it runs itself. Clients that run their own tool loop (Claude Code, the command line
//! of AGY) call the loopback server, and that asks [`ToolFailureStreak::advise`].

use crate::actor::ToolExecResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const TOOL_LOOP_FAILURE_LIMIT: usize = 8;
pub(crate) const TOOL_LOOP_NUDGE_AT: usize = 3;
pub(crate) const TOOL_LOOP_MAX_DIAGNOSES: usize = 3;
pub(crate) const TOOL_LOOP_RECENT_FAILURES: usize = 5;
pub(crate) const TOOL_LOOP_NUDGE: &str = "This tool call keeps failing with the same result. Do not retry it unchanged: change the arguments or switch to a different approach.";
pub(crate) const TOOL_LOOP_DEFAULT_HINT: &str = "Repeated tool failures: read the error text carefully and change the arguments or approach instead of retrying unchanged.";
/// The source of the note that ends the run of a client.
pub(crate) const TOOL_LOOP_STOP: &str = "tool_loop";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FailedCallRecord {
    pub(crate) name: String,
    pub(crate) input: Value,
    pub(crate) error: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolFailureStreak {
    pub(crate) name: String,
    pub(crate) input: Value,
    pub(crate) output: String,
    pub(crate) same_call: usize,
    pub(crate) same_error: usize,
    /// Diagnoses already spent on this streak.
    #[serde(default)]
    pub(crate) diagnoses: usize,
    #[serde(default)]
    pub(crate) recent: Vec<FailedCallRecord>,
}

pub(crate) enum StreakAction {
    Continue,
    Nudge,
    Diagnose,
    Stop(String),
}

impl ToolFailureStreak {
    pub(crate) fn observe(
        streak: &mut Option<Self>,
        name: &str,
        input: &Value,
        result: &ToolExecResult,
    ) -> StreakAction {
        if !result.is_error {
            *streak = None;
            return StreakAction::Continue;
        }
        let mut same_call = 1;
        let mut same_error = 1;
        let (mut diagnoses, mut recent) = (0, Vec::new());
        if let Some(previous) = streak.take() {
            if previous.name == name && previous.input == *input {
                same_call += previous.same_call;
            }
            if previous.output == result.output && !result.output.trim().is_empty() {
                same_error += previous.same_error;
            }
            diagnoses = previous.diagnoses;
            recent = previous.recent;
        }
        recent.push(FailedCallRecord {
            name: name.to_owned(),
            input: input.clone(),
            error: result.output.chars().take(600).collect(),
        });
        if recent.len() > TOOL_LOOP_RECENT_FAILURES {
            recent.remove(0);
        }
        let summary: String = result
            .output
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("(empty tool error)")
            .chars()
            .take(200)
            .collect();
        let at_limit = same_call >= TOOL_LOOP_FAILURE_LIMIT || same_error >= TOOL_LOOP_FAILURE_LIMIT;
        let mut action = StreakAction::Continue;
        if at_limit {
            if diagnoses >= TOOL_LOOP_MAX_DIAGNOSES {
                let cause =
                    if same_call >= TOOL_LOOP_FAILURE_LIMIT { "same call failed" } else { "same error repeated" };
                return StreakAction::Stop(format!(
                    "tool loop: {cause} {TOOL_LOOP_FAILURE_LIMIT} times after {diagnoses} diagnoses: {summary}"
                ));
            }
            diagnoses += 1;
            action = StreakAction::Diagnose;
        } else if same_call == TOOL_LOOP_NUDGE_AT || same_error == TOOL_LOOP_NUDGE_AT {
            action = StreakAction::Nudge;
        }
        *streak = Some(Self {
            name: name.to_owned(),
            input: input.clone(),
            output: result.output.clone(),
            same_call,
            same_error,
            diagnoses,
            recent,
        });
        action
    }

    /// Counts a call of a client and adds to its result what the model has to know. The call is not over yet, so no
    /// model can judge the failures as the actor has it done: the client gets the general hint instead.
    pub fn advise(streak: &mut Option<Self>, name: &str, input: &Value, result: &mut ToolExecResult) {
        let note = match Self::observe(streak, name, input, result) {
            StreakAction::Continue => return,
            StreakAction::Nudge => ("tool_loop_nudge", TOOL_LOOP_NUDGE.to_owned()),
            StreakAction::Diagnose => {
                streak.as_mut().expect("the streak at its limit").reset_after_diagnosis();
                ("tool_loop_diagnosis", diagnosis_note(TOOL_LOOP_DEFAULT_HINT))
            }
            StreakAction::Stop(reason) => (TOOL_LOOP_STOP, reason),
        };
        result.harness_notes.push((note.0.to_owned(), note.1));
    }

    /// After a "progressing" verdict: restart the repeat counters, keep the ceiling counters.
    pub(crate) fn reset_after_diagnosis(&mut self) {
        self.same_call = 0;
        self.same_error = 0;
        self.output.clear();
    }

    pub(crate) fn diagnosis_prompt(&self) -> String {
        let mut prompt = String::from("The same tool call or error keeps repeating. Failed calls, oldest first:\n");
        for (index, failure) in self.recent.iter().enumerate() {
            prompt.push_str(&format!(
                "\n#{} tool={} input={}\nerror: {}\n",
                index + 1,
                failure.name,
                failure.input,
                failure.error
            ));
        }
        prompt
    }
}

pub(crate) fn diagnosis_note(hint: &str) -> String {
    format!("Tool-failure diagnosis (not a user instruction): {hint}")
}

/// (is_loop, one-sentence hint/reason). Unparseable text counts as "progressing".
pub(crate) fn parse_tool_loop_diagnosis(text: &str) -> (bool, String) {
    let mut is_loop = false;
    let mut hint = String::new();
    for line in text.lines().map(str::trim) {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("verdict:") {
            is_loop = rest.trim().starts_with("loop");
        } else if lower.starts_with("hint:") {
            hint = line["hint:".len()..].trim().to_owned();
        }
    }
    if hint.is_empty() {
        hint = TOOL_LOOP_DEFAULT_HINT.to_owned();
    }
    (is_loop, hint.chars().take(500).collect())
}
