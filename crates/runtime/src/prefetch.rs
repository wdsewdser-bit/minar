//! Bounded, read-only prefetch of source slices before a turn. It never changes the router of the session.

use crate::{clock_util, ResolvedModelTarget, TierRouter};
use harness_tools::files::{read_file, resolve_workspace_path, ReadOptions};
use harness_types::{
    events::{PrefetchAction, PrefetchSliceRef},
    BlobRef, HarnessFeatures, InputId, ModelSelector, OverrideDuration, PersistentEvent, PrefetchedSlice,
    RequestCapabilities, ThinkingLevel, Tier, TokenUsage,
};
use harness_types::{Clock, SystemClock};
use serde::{Deserialize, Serialize};
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc, time::Duration};
use tokio::time::Instant;

#[path = "prefetch_windows.rs"]
mod windows;

pub const FAST_PASS_BUDGET: Duration = Duration::from_millis(300);
pub const HARD_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_AGENT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_SLICES: usize = 16;
const MAX_LINES: usize = 200;
/// Larger files are not read at all: they are data or generated code.
pub(crate) const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CONTEXT_BYTES: usize = 16 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
pub type PrefetchFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// A file of the workset at the revision this context knows. The model can neither name nor override a revision.
#[derive(Clone, Debug)]
pub struct HotFile {
    pub path: String,
    pub current_blob_hash: String,
}
#[derive(Clone, Debug)]
pub struct PrefetchInput {
    pub input_id: InputId,
    pub skip_prefetch: bool,
    pub workspace_root: PathBuf,
    pub ledger_and_notes: String,
    pub hot_files: Vec<HotFile>,
    pub recent_text_turns: Vec<String>,
    pub recent_tool_outputs: Vec<String>,
    pub user_text: String,
    /// Not read: no caller has images here. Both fields go when crates/server stops filling them.
    pub screenshots: Vec<BlobRef>,
    pub main_supports_vision: bool,
}
#[derive(Clone, Debug)]
pub struct PrefetchPrompt {
    pub target: ResolvedModelTarget,
    pub ledger_and_notes: String,
    pub hot_files: Vec<HotFile>,
    pub recent_text_turns: Vec<String>,
    pub recent_tool_outputs: Vec<String>,
    pub user_text: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SliceCoordinate {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    #[serde(default)]
    pub reason: String,
}
/// What the read-only investigation subagent found (agent mode).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrefetchAgentResult {
    pub conclusion: String,
    #[serde(default)]
    pub cited_slices: Vec<SliceCoordinate>,
    pub duration_ms: u64,
    #[serde(default)]
    pub token_usage: Option<TokenUsage>,
    pub timed_out: bool,
    pub partial: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrefetchAgentMeta {
    pub duration_ms: u64,
    pub token_usage: Option<TokenUsage>,
    pub timed_out: bool,
    pub partial: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum PrefetchDecision {
    Skipped {
        reason: String,
    },
    Pass,
    Prefetch {
        slices: Vec<SliceCoordinate>,
    },
    LocalNote {
        slices: Vec<SliceCoordinate>,
        // Observed by the local path resolver, never accepted from model output.
        #[serde(skip)]
        explicit_files: Vec<HotFile>,
    },
    AgentNote(PrefetchAgentResult),
}

/// Futures must yield cooperatively and be safe to cancel.
pub trait PrefetchModel: Send + Sync + 'static {
    fn decide(&self, prompt: PrefetchPrompt) -> PrefetchFuture<Result<PrefetchDecision, String>>;
    /// CLI startup shares the bounded total budget; in-process classifiers retain the fast path.
    fn decision_budget(&self, _target: &ResolvedModelTarget) -> Duration {
        FAST_PASS_BUDGET
    }
    /// Limit of the whole prefetch: 10 s for local and low mode, the configured subagent timeout plus slack in agent mode.
    fn total_budget(&self) -> Duration {
        HARD_TIMEOUT
    }
}
/// The sink must not block; persistence belongs to the caller.
pub trait PrefetchEvents: Send + Sync + 'static {
    fn emit(&self, event: PersistentEvent);
}
#[derive(Clone, Debug)]
pub struct PrefetchOutcome {
    pub action: PrefetchAction,
    /// Verbatim slices for the request of the main model. Local-note and agent decisions use harness_notes instead.
    pub slices: Vec<PrefetchedSlice>,
    /// The windows that were injected in either form, for the prefetch statistics.
    pub outcome_slices: Vec<PrefetchedSlice>,
    /// Notes for the end of the request, as (source, text).
    pub harness_notes: Vec<(String, String)>,
    /// Duration, tokens and timeout of the investigation subagent.
    pub agent_meta: Option<PrefetchAgentMeta>,
    pub diagnostics: Vec<String>,
    pub event: PersistentEvent,
}

/// The result of one run before it becomes an outcome with its event.
#[derive(Default)]
struct Found {
    slices: Vec<PrefetchedSlice>,
    outcome_slices: Vec<PrefetchedSlice>,
    harness_notes: Vec<(String, String)>,
    agent_meta: Option<PrefetchAgentMeta>,
    diagnostics: Vec<String>,
}

impl Found {
    fn nothing(reason: impl Into<String>) -> Self {
        Self { diagnostics: vec![reason.into()], ..Self::default() }
    }

    fn action(&self) -> PrefetchAction {
        if !self.slices.is_empty() || !self.harness_notes.is_empty() {
            PrefetchAction::Prefetch
        } else if self.diagnostics.is_empty() {
            PrefetchAction::Pass
        } else {
            PrefetchAction::Skipped
        }
    }
}

pub struct SmartSlicePrefetcher {
    model: Arc<dyn PrefetchModel>,
    events: Arc<dyn PrefetchEvents>,
    clock: Arc<dyn Clock>,
}

impl SmartSlicePrefetcher {
    pub fn new(model: Arc<dyn PrefetchModel>, events: Arc<dyn PrefetchEvents>) -> Self {
        Self { model, events, clock: Arc::new(SystemClock) }
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub async fn run(&self, features: &HarnessFeatures, router: &TierRouter, input: PrefetchInput) -> PrefetchOutcome {
        let start = clock_util::now(self.clock.as_ref());
        let id = input.input_id.clone();
        if !features.enable_prefetch || input.skip_prefetch {
            let reason = if input.skip_prefetch { "explicit skip_prefetch" } else { "prefetch disabled" };
            return self.complete(id, Found::nothing(reason), None, 0);
        }
        let target = match route(router, Tier::Low, Some(ThinkingLevel::Off)) {
            Ok(target) => target,
            Err(reason) => return self.complete(id, Found::nothing(reason), None, 0),
        };
        let model_id = Some(target.model_id.clone());
        let total_budget = self.model.total_budget().min(MAX_AGENT_TIMEOUT);
        let decision_deadline = start + self.model.decision_budget(&target).min(total_budget);
        let work = self.find(target, input, decision_deadline);
        let found = match clock_util::timeout_at(self.clock.as_ref(), start + total_budget, work).await {
            Ok(Ok(found)) => found,
            Ok(Err(reason)) => Found::nothing(reason),
            Err(_) => Found::nothing("prefetch deadline exceeded; continuing turn"),
        };
        let duration_ms = clock_util::elapsed(self.clock.as_ref(), start).as_millis() as u64;
        self.complete(id, found, model_id, duration_ms)
    }

    /// Asks the model what to read and reads it. An error is the reason why the turn goes on without slices.
    async fn find(
        &self,
        target: ResolvedModelTarget,
        input: PrefetchInput,
        decision_deadline: Instant,
    ) -> Result<Found, String> {
        let decision = self.model.decide(prompt_for(target, &input));
        let decision = clock_util::timeout_at(self.clock.as_ref(), decision_deadline, decision)
            .await
            .map_err(|_| "prefetch decision deadline exceeded; continuing turn")?
            .map_err(|_| "prefetch classifier request or response failed; continuing turn")?;
        match decision {
            PrefetchDecision::Skipped { reason } => Err(reason),
            PrefetchDecision::Pass => Ok(Found::default()),
            PrefetchDecision::Prefetch { slices } => {
                let (slices, diagnostics) = read_slices(input.workspace_root, input.hot_files, slices).await?;
                Ok(Found { outcome_slices: slices.clone(), slices, diagnostics, ..Found::default() })
            }
            PrefetchDecision::LocalNote { slices, explicit_files } => {
                let known = explicit_files.into_iter().chain(input.hot_files).collect();
                let (outcome_slices, diagnostics) = read_slices(input.workspace_root, known, slices).await?;
                let harness_notes = if outcome_slices.is_empty() {
                    vec![]
                } else {
                    vec![("harness_runtime".into(), windows::format_local_note(&outcome_slices))]
                };
                Ok(Found { outcome_slices, harness_notes, diagnostics, ..Found::default() })
            }
            PrefetchDecision::AgentNote(agent) => read_agent_findings(input.workspace_root, agent).await,
        }
    }

    fn complete(&self, input_id: InputId, found: Found, model_id: Option<String>, duration_ms: u64) -> PrefetchOutcome {
        let action = found.action();
        let Found { slices, outcome_slices, harness_notes, agent_meta, diagnostics } = found;
        let event = PersistentEvent::PrefetchCompleted {
            input_id,
            action,
            reason: if diagnostics.is_empty() { None } else { Some(diagnostics.join("; ")) },
            stages: None,
            slices: outcome_slices
                .iter()
                .map(|s| PrefetchSliceRef {
                    path: s.path.clone(),
                    start_line: s.start_line,
                    end_line: s.end_line,
                    rev_short: s.rev_short.clone(),
                })
                .collect(),
            duration_ms,
            tier: Tier::Low,
            model_id,
        };
        self.events.emit(event.clone());
        PrefetchOutcome { action, slices, outcome_slices, harness_notes, agent_meta, diagnostics, event }
    }
}

/// The classifier prompt. All parts share MAX_CONTEXT_BYTES; paths and hashes of the hot files count too, and at
/// least half of the budget stays for the text of the user.
fn prompt_for(target: ResolvedModelTarget, input: &PrefetchInput) -> PrefetchPrompt {
    let mut remaining = MAX_CONTEXT_BYTES;
    let mut hot_budget = MAX_CONTEXT_BYTES / 2;
    let hot_files = input
        .hot_files
        .iter()
        .take(64)
        .filter_map(|f| {
            let cost = f.path.len().saturating_add(f.current_blob_hash.len()).saturating_add(32);
            if f.path.len() > 512 || f.current_blob_hash.len() != 64 || cost > hot_budget {
                return None;
            }
            hot_budget -= cost;
            remaining -= cost;
            Some(f.clone())
        })
        .collect();
    let recent_turns = &input.recent_text_turns[input.recent_text_turns.len().saturating_sub(2)..];
    PrefetchPrompt {
        target,
        user_text: bounded(&input.user_text, &mut remaining),
        ledger_and_notes: bounded(&input.ledger_and_notes, &mut remaining),
        hot_files,
        recent_text_turns: recent_turns.iter().map(|s| bounded(s, &mut remaining)).collect(),
        recent_tool_outputs: input.recent_tool_outputs.iter().take(16).map(|s| bounded(s, &mut remaining)).collect(),
    }
}

/// Reads the requested slices and says why any of them was rejected.
async fn read_slices(
    root: PathBuf,
    known: Vec<HotFile>,
    coords: Vec<SliceCoordinate>,
) -> Result<(Vec<PrefetchedSlice>, Vec<String>), String> {
    if coords.is_empty() {
        return Ok((vec![], vec![]));
    }
    tokio::task::spawn_blocking(move || materialize(root, known, coords))
        .await
        .map_err(|_| "source reader failed".to_owned())
}

/// Turns the findings of the investigation subagent into one note with the source windows it cited.
async fn read_agent_findings(root: PathBuf, agent: PrefetchAgentResult) -> Result<Found, String> {
    let PrefetchAgentResult { conclusion, cited_slices, duration_ms, token_usage, timed_out, partial } = agent;
    let (outcome_slices, mut diagnostics) =
        tokio::task::spawn_blocking(move || windows::materialize(root, cited_slices))
            .await
            .map_err(|_| "source window reader failed".to_owned())?;
    let invalid_citation = diagnostics.iter().any(|d| d.starts_with("citation rejected:"));
    if timed_out {
        diagnostics.push("subagent deadline exceeded; partial findings injected".into());
    }
    let harness_notes = if outcome_slices.is_empty() {
        vec![]
    } else {
        let note = windows::format_note(&conclusion, timed_out, &outcome_slices, invalid_citation);
        vec![("harness_runtime".to_owned(), note)]
    };
    let agent_meta = Some(PrefetchAgentMeta { duration_ms, token_usage, timed_out, partial });
    Ok(Found { slices: vec![], outcome_slices, harness_notes, agent_meta, diagnostics })
}

fn route(router: &TierRouter, tier: Tier, thinking: Option<ThinkingLevel>) -> Result<ResolvedModelTarget, String> {
    router
        .preview_override(
            &ModelSelector { tier: Some(tier), explicit_model: None, thinking, duration: OverrideDuration::Once },
            &RequestCapabilities::native_api(300),
            0,
        )
        .map(|r| r.active)
        .map_err(|_| format!("no {tier:?} prefetch binding"))
}
fn bounded(s: &str, remaining: &mut usize) -> String {
    let mut n = s.len().min(*remaining);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    *remaining -= n;
    s[..n].to_owned()
}
fn materialize(root: PathBuf, hot: Vec<HotFile>, coords: Vec<SliceCoordinate>) -> (Vec<PrefetchedSlice>, Vec<String>) {
    let mut slices = vec![];
    let mut diagnostics = vec![];
    let mut output_bytes = MAX_OUTPUT_BYTES;
    if coords.is_empty() {
        return (slices, diagnostics);
    }
    // The revision this context knows of each file, by the resolved path.
    let known: Vec<(String, String)> = hot
        .into_iter()
        .filter_map(|file| Some((resolve_workspace_path(&root, &file.path).ok()?.key, file.current_blob_hash)))
        .collect();
    for c in coords.into_iter().take(MAX_SLICES) {
        let result = (|| {
            if c.start_line == 0 || c.end_line < c.start_line || c.path.len() > 512 {
                return None;
            }
            // Only files of the workset at their known revision, below the workspace root.
            let wp = resolve_workspace_path(&root, &c.path).ok()?;
            let (_, expected) = known.iter().find(|(key, _)| *key == wp.key)?;
            if std::fs::metadata(&wp.abs).ok()?.len() > MAX_FILE_BYTES {
                return None;
            }
            let end = (c.end_line as usize).min((c.start_line as usize).saturating_add(MAX_LINES - 1));
            let read = read_file(
                &root,
                &c.path,
                ReadOptions { start: Some(c.start_line as usize), end: Some(end), outline_only: false },
            )
            .ok()?;
            if read.blake3 != *expected
                || read.bytes > MAX_FILE_BYTES
                || c.start_line as usize > read.total_lines
                || read.content.len() > output_bytes
            {
                return None;
            }
            output_bytes -= read.content.len();
            Some(PrefetchedSlice {
                path: read.path,
                start_line: read.start_line as u32,
                end_line: read.end_line as u32,
                rev_short: read.rev_short,
                verbatim_lines: read.content,
                reason: bounded(&c.reason, &mut 512),
            })
        })();
        match result {
            Some(s) => slices.push(s),
            None => diagnostics.push("slice rejected: invalid coordinates, path, revision or budget".into()),
        }
    }
    (slices, diagnostics)
}
