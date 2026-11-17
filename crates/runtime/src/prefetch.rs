//! 有界只读前置切片预取；不改变主线档位（SPEC 4.2）。
//! Bounded readonly slice prefetch; never mutates the main router (SPEC 4.2).

use crate::{ResolvedModelTarget, TierRouter};
use harness_tools::files::{read_file, resolve_workspace_path, ReadOptions};
use harness_types::{
    events::{PrefetchAction, PrefetchSliceRef},
    BlobRef, Block, HarnessFeatures, InputId, ModelSelector, OverrideDuration, PersistentEvent,
    PrefetchedSlice, RequestCapabilities, ThinkingLevel, Tier, TokenUsage,
};
use serde::{Deserialize, Serialize};
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc, time::Duration};
use tokio::time::Instant;

pub const FAST_PASS_BUDGET: Duration = Duration::from_millis(300);
pub const HARD_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SLICES: usize = 16;
const MAX_LINES: usize = 200;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CONTEXT_BYTES: usize = 16 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
pub type PrefetchFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// 来自 file_workset 的可信全修订快照；模型不能指定或覆盖它。
/// Trusted full revision from file_workset; the model cannot override it.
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
/// agent 模式下只读调查子代理产出的结论与元数据。
/// Findings and metadata produced by the readonly prefetch investigation subagent.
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
    Skipped { reason: String },
    Pass,
    Prefetch { slices: Vec<SliceCoordinate> },
    AgentNote(PrefetchAgentResult),
}

/// Future 必须协作让出执行且取消安全；原生 API 默认 300ms，CLI 冷启动受预算约束；agent 模式使用可配置的 30s 上限。
/// Futures must yield cooperatively and be cancellation safe; agent mode uses the configurable 30s budget.
pub trait PrefetchModel: Send + Sync + 'static {
    fn decide(&self, prompt: PrefetchPrompt) -> PrefetchFuture<Result<PrefetchDecision, String>>;
    /// CLI startup shares the bounded total budget; in-process classifiers retain the fast path.
    fn decision_budget(&self, _target: &ResolvedModelTarget) -> Duration { FAST_PASS_BUDGET }
    /// 总时间上限：local/low 模式为 10 秒，agent 模式使用配置的子代理上限（默认 30 秒）加余量。
    /// Total prefetch budget: 10s for local/low, configurable subagent timeout + slack for agent mode.
    fn total_budget(&self) -> Duration { HARD_TIMEOUT }
    /// 明确要求预取后才生成坐标；默认兼容已在判定中提供坐标的模型。
    /// Generate coordinates only after opting in; default supports coordinates supplied with the decision.
    fn generate_slices(
        &self,
        _prompt: PrefetchPrompt,
        slices: Vec<SliceCoordinate>,
    ) -> PrefetchFuture<Result<Vec<SliceCoordinate>, String>> {
        Box::pin(async move { Ok(slices) })
    }
    fn supports_vision(&self, _target: &ResolvedModelTarget) -> bool {
        false
    }
    fn extract_vision(
        &self,
        _target: ResolvedModelTarget,
        _images: Vec<BlobRef>,
    ) -> PrefetchFuture<Result<String, String>> {
        Box::pin(async { Err("vision extraction unavailable".into()) })
    }
}
/// 事件接收器必须非阻塞；持久化由调用方负责。
/// The event sink must not block; persistence belongs to the caller.
pub trait PrefetchEvents: Send + Sync + 'static {
    fn emit(&self, event: PersistentEvent);
}
#[derive(Clone, Debug)]
pub struct PrefetchOutcome {
    pub action: PrefetchAction,
    /// 注入到主模型请求里的原文切片（仅 local/low 模式非空；agent 模式改为 harness_notes）。
    pub slices: Vec<PrefetchedSlice>,
    /// 供 prefetch.outcome 统计口径判定的切片集合（agent 模式为子代理结论引用的文件:行段）。
    pub outcome_slices: Vec<PrefetchedSlice>,
    /// agent 模式通过 HarnessNote 注入请求末尾的子代理调查结论。
    pub harness_notes: Vec<(String, String)>,
    /// agent 模式子代理运行元数据（耗时、token、是否超时）。
    pub agent_meta: Option<PrefetchAgentMeta>,
    pub vision_text: Option<String>,
    pub diagnostics: Vec<String>,
    pub event: PersistentEvent,
}
impl PrefetchOutcome {
    /// 只追加本轮增量，不重写历史。/ Append this turn's delta without rewriting history.
    pub fn append_to(&self, blocks: &mut Vec<Block>) {
        if !self.slices.is_empty() {
            blocks.push(Block::PrefetchedContext {
                slices: self.slices.clone(),
            });
        }
        if let Some(text) = &self.vision_text {
            blocks.push(Block::Text {
                text: format!("<screenshot_context>\n{text}\n</screenshot_context>"),
            });
        }
    }
}
pub struct SmartSlicePrefetcher {
    model: Arc<dyn PrefetchModel>,
    events: Arc<dyn PrefetchEvents>,
}
impl SmartSlicePrefetcher {
    pub fn new(model: Arc<dyn PrefetchModel>, events: Arc<dyn PrefetchEvents>) -> Self {
        Self { model, events }
    }
    pub async fn run(
        &self,
        features: &HarnessFeatures,
        router: &TierRouter,
        input: PrefetchInput,
    ) -> PrefetchOutcome {
        let start = Instant::now();
        if !features.enable_prefetch || input.skip_prefetch {
            return self.complete(
                input.input_id,
                PrefetchAction::Skipped,
                vec![],
                vec![],
                vec![],
                None,
                None,
                vec![if input.skip_prefetch { "explicit skip_prefetch" } else { "prefetch disabled" }.into()],
                None,
                0,
            );
        }
        let target = match route(router, Tier::Low, Some(ThinkingLevel::Off)) {
            Ok(t) => t,
            Err(e) => {
                return self.complete(
                    input.input_id,
                    PrefetchAction::Skipped,
                    vec![],
                    vec![],
                    vec![],
                    None,
                    None,
                    vec![e],
                    None,
                    0,
                )
            }
        };
        let total_budget = self.model.total_budget().max(HARD_TIMEOUT);
        let decision_budget = self.model.decision_budget(&target).min(total_budget);
        let model_id = Some(target.model_id.clone());
        let id = input.input_id.clone();
        let work = async {
            let mut remaining = MAX_CONTEXT_BYTES;
            // 热文件元数据也计入提示预算，给当前输入保留至少一半空间。
            // Count hot-file metadata in the prompt budget, reserving half for current text.
            let mut hot_budget = MAX_CONTEXT_BYTES / 2;
            let hot_files = input
                .hot_files
                .iter()
                .take(64)
                .filter_map(|f| {
                    let cost = f
                        .path
                        .len()
                        .saturating_add(f.current_blob_hash.len())
                        .saturating_add(32);
                    if f.path.len() > 512 || f.current_blob_hash.len() != 64 || cost > hot_budget {
                        return None;
                    }
                    hot_budget -= cost;
                    remaining -= cost;
                    Some(f.clone())
                })
                .collect();
            let prompt = PrefetchPrompt {
                target,
                user_text: bounded(&input.user_text, &mut remaining),
                ledger_and_notes: bounded(&input.ledger_and_notes, &mut remaining),
                hot_files,
                recent_text_turns: input
                    .recent_text_turns
                    .iter()
                    .rev()
                    .take(2)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .map(|s| bounded(s, &mut remaining))
                    .collect(),
                recent_tool_outputs: input
                    .recent_tool_outputs
                    .iter()
                    .take(16)
                    .map(|s| bounded(s, &mut remaining))
                    .collect(),
            };
            // Classifier startup must fit its declared budget and the total hard deadline.
            let decision = match tokio::time::timeout_at(
                start + decision_budget,
                self.model.decide(prompt.clone()),
            )
            .await
            {
                Ok(decision) => decision,
                Err(_) => {
                    return Err("prefetch decision deadline exceeded; continuing turn".into())
                }
            };
            let mut diagnostics = vec![];
            let mut agent_result: Option<PrefetchAgentResult> = None;
            let coords = match decision {
                Ok(PrefetchDecision::Skipped { reason }) => return Err(reason),
                Ok(PrefetchDecision::Pass) => vec![],
                Ok(PrefetchDecision::Prefetch { slices }) => self
                    .model
                    .generate_slices(prompt, slices)
                    .await
                    .map_err(|_| "prefetch slice generation failed; continuing turn".to_owned())?,
                Ok(PrefetchDecision::AgentNote(res)) => {
                    agent_result = Some(res);
                    vec![]
                }
                Err(_) => return Err("prefetch classifier request or response failed; continuing turn".into()),
            };
            let mut vision = None;
            if !input.main_supports_vision && !input.screenshots.is_empty() {
                match route(router, Tier::Med, None) {
                    Ok(t) if self.model.supports_vision(&t) => {
                        match self
                            .model
                            .extract_vision(t, input.screenshots.iter().take(4).cloned().collect())
                            .await
                        {
                            Ok(s) => {
                                let mut budget = MAX_CONTEXT_BYTES;
                                vision = Some(bounded(&s, &mut budget));
                            }
                            Err(_) => diagnostics.push("med vision extraction failed".into()),
                        }
                    }
                    _ => diagnostics
                        .push("no vision-capable med binding; screenshots not extracted".into()),
                }
            }
            if let Some(agent) = agent_result {
                let root = input.workspace_root;
                let cited = agent.cited_slices.clone();
                let outcome_slices = if cited.is_empty() {
                    Vec::new()
                } else {
                    tokio::task::spawn_blocking(move || materialize_cited(root, cited))
                        .await
                        .unwrap_or_default()
                };
                if agent.timed_out {
                    diagnostics.push("subagent deadline exceeded; partial findings injected".into());
                }
                let notes = if agent.conclusion.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![("harness_runtime".to_owned(), agent.conclusion)]
                };
                let meta = PrefetchAgentMeta {
                    duration_ms: agent.duration_ms,
                    token_usage: agent.token_usage,
                    timed_out: agent.timed_out,
                    partial: agent.partial,
                };
                return Ok::<_, String>((vec![], outcome_slices, notes, Some(meta), vision, diagnostics));
            }
            if coords.is_empty() {
                return Ok((vec![], vec![], vec![], None, vision, diagnostics));
            }
            let root = input.workspace_root;
            let hot = input.hot_files;
            let (slices, rejected) =
                tokio::task::spawn_blocking(move || materialize(root, hot, coords))
                    .await
                    .map_err(|_| "source reader failed".to_owned())?;
            diagnostics.extend(rejected);
            let outcome_slices = slices.clone();
            Ok::<_, String>((slices, outcome_slices, vec![], None, vision, diagnostics))
        };
        let (action, slices, outcome_slices, harness_notes, agent_meta, vision, diagnostics) =
            match tokio::time::timeout_at(start + total_budget, work).await {
                Err(_) => (
                    PrefetchAction::Skipped,
                    vec![],
                    vec![],
                    vec![],
                    None,
                    None,
                    vec!["prefetch deadline exceeded; continuing turn".into()],
                ),
                Ok(Err(e)) => (PrefetchAction::Skipped, vec![], vec![], vec![], None, None, vec![e]),
                Ok(Ok((s, os, notes, meta, v, d))) => {
                    let act = if !s.is_empty() || !notes.is_empty() {
                        PrefetchAction::Prefetch
                    } else if d.is_empty() {
                        PrefetchAction::Pass
                    } else {
                        PrefetchAction::Skipped
                    };
                    (act, s, os, notes, meta, v, d)
                }
            };
        self.complete(
            id,
            action,
            slices,
            outcome_slices,
            harness_notes,
            agent_meta,
            vision,
            diagnostics,
            model_id,
            start.elapsed().as_millis() as u64,
        )
    }
    #[allow(clippy::too_many_arguments)]
    fn complete(
        &self,
        input_id: InputId,
        action: PrefetchAction,
        slices: Vec<PrefetchedSlice>,
        outcome_slices: Vec<PrefetchedSlice>,
        harness_notes: Vec<(String, String)>,
        agent_meta: Option<PrefetchAgentMeta>,
        vision_text: Option<String>,
        diagnostics: Vec<String>,
        model_id: Option<String>,
        duration_ms: u64,
    ) -> PrefetchOutcome {
        let event = PersistentEvent::PrefetchCompleted {
            input_id,
            action,
            reason: if diagnostics.is_empty() { None } else { Some(diagnostics.join("; ")) },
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
        PrefetchOutcome {
            action,
            slices,
            outcome_slices,
            harness_notes,
            agent_meta,
            vision_text,
            diagnostics,
            event,
        }
    }
}
fn route(
    router: &TierRouter,
    tier: Tier,
    thinking: Option<ThinkingLevel>,
) -> Result<ResolvedModelTarget, String> {
    router
        .preview_override(
            &ModelSelector {
                tier: Some(tier),
                explicit_model: None,
                thinking,
                duration: OverrideDuration::Once,
            },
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
fn materialize(
    root: PathBuf,
    hot: Vec<HotFile>,
    coords: Vec<SliceCoordinate>,
) -> (Vec<PrefetchedSlice>, Vec<String>) {
    let mut slices = vec![];
    let mut diagnostics = vec![];
    let mut output_bytes = MAX_OUTPUT_BYTES;
    for c in coords.into_iter().take(MAX_SLICES) {
        let result = (|| {
            if c.start_line == 0 || c.end_line < c.start_line || c.path.len() > 512 {
                return None;
            }
            // 只接受工作集中的已知修订，且复用 W04 路径约束。
            // Accept only known workset revisions and reuse W04 confinement.
            let wp = resolve_workspace_path(&root, &c.path).ok()?;
            let expected = hot.iter().find(|h| {
                resolve_workspace_path(&root, &h.path)
                    .ok()
                    .is_some_and(|p| p.key == wp.key)
            })?;
            if std::fs::metadata(&wp.abs).ok()?.len() > MAX_FILE_BYTES {
                return None;
            }
            let end =
                (c.end_line as usize).min((c.start_line as usize).saturating_add(MAX_LINES - 1));
            let read = read_file(
                &root,
                &c.path,
                ReadOptions {
                    start: Some(c.start_line as usize),
                    end: Some(end),
                    outline_only: false,
                },
            )
            .ok()?;
            if read.blake3 != expected.current_blob_hash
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
            None => diagnostics
                .push("slice rejected: invalid coordinates, path, revision or budget".into()),
        }
    }
    (slices, diagnostics)
}
/// 为 agent 模式子代理引用的文件:行段物化只读切片（仅用于 prefetch.outcome 统计判定）。
fn materialize_cited(root: PathBuf, coords: Vec<SliceCoordinate>) -> Vec<PrefetchedSlice> {
    let mut slices = Vec::new();
    let mut output_bytes = MAX_OUTPUT_BYTES;
    for c in coords.into_iter().take(MAX_SLICES) {
        if c.start_line == 0 || c.end_line < c.start_line || c.path.len() > 512 {
            continue;
        }
        let Ok(wp) = resolve_workspace_path(&root, &c.path) else { continue; };
        let Ok(meta) = std::fs::metadata(&wp.abs) else { continue; };
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let end = (c.end_line as usize).min((c.start_line as usize).saturating_add(MAX_LINES - 1));
        if let Ok(read) = read_file(
            &root,
            &c.path,
            ReadOptions {
                start: Some(c.start_line as usize),
                end: Some(end),
                outline_only: false,
            },
        ) {
            if read.content.len() <= output_bytes {
                output_bytes -= read.content.len();
                slices.push(PrefetchedSlice {
                    path: read.path,
                    start_line: read.start_line as u32,
                    end_line: read.end_line as u32,
                    rev_short: read.rev_short,
                    verbatim_lines: read.content,
                    reason: bounded(&c.reason, &mut 512),
                });
            }
        }
    }
    slices
}
