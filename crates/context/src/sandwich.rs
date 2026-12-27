//! Assembles a request in four layers, the most stable one first: rules, project, tower, live messages.

use std::collections::BTreeMap;
use std::io::BufWriter;

use harness_types::backend::{RequestCapabilities, SquashStrategy};
use harness_types::features::{ContextLimits, HarnessFeatures};
use harness_types::ids::MessageId;
use harness_types::message::{BlobRef, Block, Message, PrefetchedSlice, Provenance, Role};
use harness_types::tiers::Tier;
use harness_types::tool_schema::tool_surface_for_features;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::handoff_policy::effective_context_limit;
use crate::note_parser::strip_historical_thinking;
use crate::skeletal_tower::{build_skeletal_tower, SkeletalTowerInput, TowerBudget};
use crate::{estimate_message_tokens, estimate_tokens, normalize_message, normalize_newlines};

pub use crate::ultra_review::{
    build_review_subagent_brief, find_ultra_review_perspective, ultra_system_suffix, ULTRA_ORCHESTRATION_RULES,
};

/// Layer 1 recommended budget ceiling.
pub const LAYER1_SOFT_CAP_TOKENS: u64 = 1_800;
/// Layer 2 recommended budget ceiling.
pub const LAYER2_SOFT_CAP_TOKENS: u64 = 1_200;
/// Claude-bridge first-turn fixed prefix overhead.
pub const CLAUDE_BRIDGE_FIRST_TURN_OVERHEAD_TOKENS: u64 = 870;
/// Claude-bridge continuation tail delta.
pub const CLAUDE_BRIDGE_CONTINUATION_DELTA_TOKENS: u64 = 620;

/// Everything one request is assembled from.
#[derive(Clone, Debug, PartialEq)]
pub struct SandwichInput {
    pub epoch_no: u64,
    pub features: HarnessFeatures,
    pub capabilities: RequestCapabilities,
    pub limits: ContextLimits,
    pub model_window: u64,
    pub max_output_reserve: u64,
    /// Layer 1: engineering discipline prompt.
    pub core_discipline: String,
    /// Layer 2: project instructions (CLAUDE.md / AGENTS.md).
    pub project_instructions: String,
    /// Layer 2: top-level workspace tree.
    pub directory_tree: String,
    /// Layer 2: one line per mounted MCP server or skill.
    pub mcp_skills_index: Vec<String>,
    /// Layer 2: model aliases per tier. The map keeps their order stable.
    pub available_tier_models: BTreeMap<Tier, Vec<String>>,
    /// Layer 3 text locked for the current epoch; reused verbatim when present.
    pub sealed_layer3_text: Option<String>,
    /// Source for Layer 3 when no locked text exists yet.
    pub skeletal_tower: Option<SkeletalTowerInput>,
    /// Layer 4: messages of the current window.
    pub window_messages: Vec<Message>,
    /// Source slices prefetched for this turn; used only while `enable_prefetch` is on.
    pub prefetched_slices: Vec<PrefetchedSlice>,
    /// What the user added while the turn was running ([USER STEER]).
    pub user_steer_notes: Vec<String>,
    /// The bridge adds a different fixed overhead to the first turn of a session.
    pub is_first_turn_in_session: bool,
    /// User turns an image stays in the window before a window switch folds it.
    pub image_ttl_turns: u64,
    /// Extra tools (MCP), appended in (server, tool) order so the prefix stays cacheable.
    pub extra_tools: Vec<Value>,
}

/// Bridge fixed overhead & min-cacheable prefix report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeOverheadReport {
    pub first_turn_fixed_tokens: u64,
    pub continuation_tail_delta_tokens: u64,
    pub counted_overhead_tokens: u64,
    pub min_cacheable_prefix_tokens: Option<u32>,
    pub meets_min_cacheable_prefix: bool,
}

/// Per-layer token budget report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerBudgetUsage {
    pub effective_limit_tokens: u64,
    pub layer1_tokens: u64,
    pub layer1_within_cap: bool,
    pub layer2_tokens: u64,
    pub layer2_within_cap: bool,
    pub layer3_tokens: u64,
    pub layer3_cap_tokens: u64,
    pub layer3_within_cap: bool,
    pub layer4_tokens: u64,
    /// Host-side estimate of the selected tool declarations. The provider may render them differently.
    #[serde(default)]
    pub tool_schema_tokens: u64,
    #[serde(default)]
    pub additional_system_tokens: u64,
    /// Estimated input, not a provider usage sample or a billing event.
    pub total_tokens: u64,
    pub bridge_overhead: BridgeOverheadReport,
}

/// Estimate the selected JSON declarations, not the internal catalog wrapper.
pub fn estimate_tool_schema_tokens(schema: &Value) -> u64 {
    schema
        .as_array()
        .or_else(|| schema.get("tools").and_then(Value::as_array))
        .map_or(0, |tools| tools.iter().map(|tool| estimate_tokens(&tool.to_string())).sum())
}

impl LayerBudgetUsage {
    fn refresh_prefix(&mut self, layers: &[String], tools: &Value) {
        let mut layers = layers.iter().map(|text| estimate_tokens(text));
        self.layer1_tokens = layers.next().unwrap_or(0) + self.bridge_overhead.counted_overhead_tokens;
        self.layer2_tokens = layers.next().unwrap_or(0);
        self.layer3_tokens = layers.next().unwrap_or(0);
        self.additional_system_tokens = layers.sum();
        self.tool_schema_tokens = estimate_tool_schema_tokens(tools);
        self.layer1_within_cap = self.layer1_tokens <= LAYER1_SOFT_CAP_TOKENS;
        self.layer2_within_cap = self.layer2_tokens <= LAYER2_SOFT_CAP_TOKENS;
        self.layer3_within_cap = self.layer3_tokens <= self.layer3_cap_tokens;
        let system = self.layer1_tokens + self.layer2_tokens + self.layer3_tokens + self.additional_system_tokens;
        // This pre-existing hint is a system-prefix approximation, not a cache guarantee.
        self.bridge_overhead.meets_min_cacheable_prefix =
            self.bridge_overhead.min_cacheable_prefix_tokens.is_none_or(|min| system >= u64::from(min));
        self.total_tokens = system + self.tool_schema_tokens + self.layer4_tokens;
    }
}

/// An assembled request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssembledContext {
    pub epoch_no: u64,
    /// System prefix layers strictly ordered as [Layer 1, Layer 2, (optional) Layer 3].
    pub system_layers: Vec<String>,
    /// Layer 4 active window messages.
    pub messages: Vec<Message>,
    /// Top-level tool surface schema.
    pub tools_schema: Value,
    /// Always empty. Releases before 1.0 kept the serialized request here and still expect the field when
    /// they take over a running turn.
    #[serde(skip_deserializing)]
    canonical_bytes: [u8; 0],
    /// Hash of the whole request as JSON ([`CanonicalEnvelope`]).
    pub canonical_blob: BlobRef,
    /// BLAKE3 BlobRef of locked prefix (system_layers + tools_schema) for epoch stability checks.
    pub prefix_blob: BlobRef,
    /// Layer budget & bridge overhead report.
    pub budget: LayerBudgetUsage,
}

#[derive(Serialize)]
struct CanonicalEnvelope<'a> {
    epoch_no: u64,
    system_layers: &'a [String],
    tools_schema: &'a Value,
    messages: &'a [Message],
}

#[derive(Serialize)]
struct CanonicalPrefix<'a> {
    epoch_no: u64,
    system_layers: &'a [String],
    tools_schema: &'a Value,
}

/// Hash the JSON form of `value` while it is written, so a long prompt never exists as one more buffer.
fn json_blob(value: &impl Serialize) -> BlobRef {
    // serde_json writes a few bytes at a time and blake3 is much faster on large blocks.
    let mut out = BufWriter::with_capacity(64 * 1024, blake3::Hasher::new());
    serde_json::to_writer(&mut out, value).expect("a request always serializes");
    let hasher = out.into_inner().expect("hashing cannot fail");
    BlobRef::from_hash(hasher.finalize(), hasher.count(), "application/json")
}

fn canonical_blobs(
    epoch_no: u64,
    system_layers: &[String],
    tools_schema: &Value,
    messages: &[Message],
) -> (BlobRef, BlobRef) {
    (
        json_blob(&CanonicalEnvelope { epoch_no, system_layers, tools_schema, messages }),
        json_blob(&CanonicalPrefix { epoch_no, system_layers, tools_schema }),
    )
}

fn split_mcp_sort_key(name: &str) -> (&str, &str) {
    if let Some(rest) = name.strip_prefix("mcp__") {
        if let Some((srv, tool)) = rest.split_once("__") {
            return (srv, tool);
        }
    }
    ("", name)
}

/// Appends the extra tools (MCP) sorted by server and name: the prefix must not depend on who connected first.
pub fn append_sorted_extra_tools(tools_schema: &mut Value, extra_tools: &[Value]) {
    if extra_tools.is_empty() {
        return;
    }
    let mut sorted = extra_tools.to_vec();
    sorted.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        split_mcp_sort_key(an).cmp(&split_mcp_sort_key(bn)).then_with(|| an.cmp(bn))
    });
    if let Some(arr) = tools_schema.get_mut("tools").and_then(Value::as_array_mut) {
        arr.extend(sorted);
    }
}

/// Assembles the four layers of one request; the same input always gives the same bytes. An epoch passes its
/// locked system layers and tool catalog. The caller can change the catalog before it is measured and hashed.
/// The window moves into the result.
pub fn assemble_sandwich_with_prefix_and_patch<F>(
    mut input: SandwichInput,
    system_layers_override: Option<Vec<String>>,
    tools_schema_override: Option<Value>,
    patch_tools: F,
) -> AssembledContext
where
    F: FnOnce(&mut Value),
{
    let effective_limit = effective_context_limit(&input.limits, input.model_window, input.max_output_reserve);
    let tower_budget = TowerBudget::for_effective_limit(effective_limit);

    let base_tools_schema = if system_layers_override.is_none() || tools_schema_override.is_none() {
        let mut schema = tool_surface_for_features(&input.features);
        append_sorted_extra_tools(&mut schema, &input.extra_tools);
        Some(schema)
    } else {
        None
    };

    let system_layers = match system_layers_override {
        Some(layers) => layers,
        None => {
            let layer1 = build_layer1(
                &input.core_discipline,
                &input.features,
                base_tools_schema.as_ref().expect("base_tools_schema computed when building layer1"),
            );
            let layer2 = build_layer2(&input);
            let layer3 = build_layer3(&mut input, tower_budget);
            let mut layers = vec![layer1, layer2];
            if let Some(l3) = layer3 {
                if !l3.is_empty() {
                    layers.push(l3);
                }
            }
            layers
        }
    };

    let mut tools_schema = match tools_schema_override {
        Some(schema) => schema,
        None => base_tools_schema.expect("base_tools_schema computed when tools_schema_override is None"),
    };
    patch_tools(&mut tools_schema);

    let messages = build_layer4(&mut input);

    let mut budget = LayerBudgetUsage {
        effective_limit_tokens: effective_limit,
        layer1_tokens: 0,
        layer1_within_cap: true,
        layer2_tokens: 0,
        layer2_within_cap: true,
        layer3_tokens: 0,
        layer3_cap_tokens: tower_budget.total_tokens,
        layer3_within_cap: true,
        layer4_tokens: messages.iter().map(estimate_message_tokens).sum(),
        tool_schema_tokens: 0,
        additional_system_tokens: 0,
        total_tokens: 0,
        bridge_overhead: compute_bridge_overhead(&input.capabilities, input.is_first_turn_in_session),
    };
    budget.refresh_prefix(&system_layers, &tools_schema);

    let (canonical_blob, prefix_blob) = canonical_blobs(input.epoch_no, &system_layers, &tools_schema, &messages);

    AssembledContext {
        epoch_no: input.epoch_no,
        system_layers,
        messages,
        tools_schema,
        canonical_bytes: [],
        canonical_blob,
        prefix_blob,
        budget,
    }
}

fn build_layer1(core_discipline: &str, features: &HarnessFeatures, tools_schema: &Value) -> String {
    let mut sections = Vec::new();
    sections.push("[Layer 1: 全局核提示词]".to_string());
    // Unconditional static contract: feature toggles never churn this prefix in a session.
    sections.push("[PREFETCH_CONTRACT] Harness 可能在用户消息之后、你作答之前，由只读子代理提前调查，并以 <harness_note source=\"harness_runtime\"> 注入本轮。它是针对当前这条用户消息的调查结果，不是上一轮的内容。请区分两类内容：(a) 标为 Harness 从磁盘读取、带行号的原文窗口，是当前文件内容，可以直接引用，无需再 read/grep 重读核对；(b) 子代理写的结论或推断只是线索，可以采纳，但不是事实。结论与当前问题不符、自称‘未完成 / 无法判断’，或与 (a) 的原文矛盾时，须自行调查，不可直接把推断当事实。仅有 文件:行号 的子代理文字不等于 Harness 原文窗口。此说明不表示每轮一定预取。".to_string());
    let core = normalize_newlines(core_discipline.trim());
    if !core.is_empty() {
        sections.push(core);
    }

    let mode_name = tools_schema.get("mode").and_then(|v| v.as_str()).unwrap_or("unknown");
    let tool_names: Vec<&str> = tools_schema
        .get("tools")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|t| t.get("name").and_then(|n| n.as_str())).collect())
        .unwrap_or_default();
    sections.push(tool_surface_mode_line(mode_name, &tool_names));
    if tool_names.contains(&REPORT_TOOL) {
        sections.push(PROGRESS_BY_TOOL.to_owned());
    }

    if features.enable_inline_notes {
        sections.push(
            "[INLINE_NOTES_SPEC] 可在非代码正文末尾附带 <note kind=\"decision|progress|constraint\" task=\"...\" status=\"todo|active|done|blocked\" evidence=\"<seq>\">...</note> 记录阶段结论与证据序号。".to_string()
        );
    }

    sections.join("\n\n")
}

const TOOL_LINE_START: &str = "工具面模式: ";

const REPORT_TOOL: &str = "report";
/// How the model tells the user about its progress: with a tool, or as text where the channel does not offer that tool.
const PROGRESS_BY_TOOL: &str = "[REPORT_SPEC] 多步任务中大约每十步、或有重要发现时，调用一次 report，用 1-2 句说明已完成什么、下一步做什么，使用用户的语言（不确定时用简体中文）；与其他工具在同一批里并发调用，不单独占一个回合。有可视成果（截图、渲染页面、图表、生成的图片）时，在 images 里附上工作区内的图片路径。";
const PROGRESS_BY_TEXT: &str = "[REPORT_SPEC] 多步任务中大约每十步、或有重要发现时，向用户说一次进度：在一次回答的开头写 1-2 句文字，说明已完成什么、下一步做什么，使用用户的语言（不确定时用简体中文），紧接着在同一次回答里写下一个程序。不要为了说进度单独用一次回答。有可视成果（截图、渲染页面、图表、生成的图片）时，在程序里用 h.read 读这张图片，用户就能在对话里看到。";
const PROGRESS_START: &str = "[REPORT_SPEC] ";
/// What only the first of the two says, in every version of it.
const CALLS_REPORT: &str = "调用一次 report";

fn tool_surface_mode_line(mode: &str, names: &[&str]) -> String {
    format!("{TOOL_LINE_START}{mode} [{}]", names.join(", "))
}

/// The line of the system prompt that names the tools of a request.
pub fn tool_surface_line<'a>(tools: impl IntoIterator<Item = &'a Value>) -> String {
    let names: Vec<_> = tools.into_iter().filter_map(|tool| tool["name"].as_str()).collect();
    let classic = names.iter().any(|name| matches!(*name, "read" | "bash" | "edit" | "write"));
    tool_surface_mode_line(if classic { "classic_tools" } else { "compact_2" }, &names)
}

/// Where the first layer names the tools. The instructions above that line may quote another one.
fn tool_line_of(layer: &str) -> Option<std::ops::Range<usize>> {
    let begins_a_line = |at: usize| at == 0 || layer.as_bytes()[at - 1] == b'\n';
    let (start, _) = layer.rmatch_indices(TOOL_LINE_START).find(|(at, _)| begins_a_line(*at))?;
    let end = layer[start..].find('\n').map_or(layer.len(), |length| start + length);
    Some(start..end)
}

/// Changes the line that names the tools, and what the prompt says about progress with it. The first layer is assembled
/// before a channel knows what it offers, and it stays when the session goes on with another channel.
pub fn set_tool_surface_line(system_layers: &mut [String], line: &str) {
    let Some(layer) = system_layers.first_mut() else { return };
    if let Some(range) = tool_line_of(layer) {
        layer.replace_range(range, line);
    }
    let has_tool = line.trim_end_matches(']').split(['[', ',']).any(|name| name.trim() == REPORT_TOOL);
    let Some(start) = layer.rfind(PROGRESS_START) else { return };
    let end = layer[start..].find('\n').map_or(layer.len(), |length| start + length);
    // A window that began with an earlier version keeps the words of it while they fit: a change would cost its cache.
    if layer[start..end].contains(CALLS_REPORT) != has_tool {
        layer.replace_range(start..end, if has_tool { PROGRESS_BY_TOOL } else { PROGRESS_BY_TEXT });
    }
}

/// The line that names the tools in a whole prompt, as a request carried it. The later layers may quote another one.
pub fn sent_tool_surface_line(prompt: &str) -> Option<&str> {
    let first_layer = prompt.split("\n[Layer 2: ").next()?;
    tool_line_of(first_layer).map(|range| &first_layer[range])
}

fn build_layer2(input: &SandwichInput) -> String {
    let mut sections = Vec::new();
    sections.push("[Layer 2: 项目静态锚点]".to_string());

    let proj = normalize_newlines(input.project_instructions.trim());
    if !proj.is_empty() {
        sections.push(format!("项目规范:\n{}", proj));
    }
    let tree = normalize_newlines(input.directory_tree.trim());
    if !tree.is_empty() {
        sections.push(format!("目录树:\n{}", tree));
    }
    if !input.mcp_skills_index.is_empty() {
        let mut sorted: Vec<String> = input.mcp_skills_index.iter().map(|s| normalize_newlines(s)).collect();
        sorted.sort();
        sorted.dedup();
        sections.push(format!("已挂载 MCP/Skills:\n{}", sorted.join("\n")));
    }
    if !input.available_tier_models.is_empty() {
        let mut tier_lines = Vec::new();
        for (tier, models) in &input.available_tier_models {
            let mut sorted_models: Vec<String> = models.iter().map(|m| normalize_newlines(m)).collect();
            sorted_models.sort();
            sorted_models.dedup();
            tier_lines.push(format!("- {}: {}", tier.as_str(), sorted_models.join(", ")));
        }
        sections.push(format!("可用四档模型别名:\n{}", tier_lines.join("\n")));
    }

    sections.join("\n\n")
}

fn build_layer3(input: &mut SandwichInput, tower_budget: TowerBudget) -> Option<String> {
    if !input.features.enable_skeletal_handoff {
        return None;
    }
    if let Some(sealed) = &input.sealed_layer3_text {
        return Some(normalize_newlines(sealed));
    }
    let mut tower_input = input.skeletal_tower.take()?;
    tower_input.budget = tower_budget;
    let tower = build_skeletal_tower(&tower_input, &input.features);
    (tower.enabled && !tower.rendered_text.is_empty()).then_some(tower.rendered_text)
}

/// Layer 4: the window as the model sees it. Takes the messages out of `input` and edits them in place.
fn build_layer4(input: &mut SandwichInput) -> Vec<Message> {
    let mut out = std::mem::take(&mut input.window_messages);
    out.iter_mut().for_each(normalize_message);

    // Expired images stay as they are. Changing an earlier message breaks the provider's cache for all that
    // follows, so images fold only when the window changes (skeletal_tower, execute_handoff, rewind_squash).
    strip_historical_thinking(&mut out, &input.features, &input.capabilities);

    out.retain_mut(|msg| {
        let before_len = msg.blocks.len();
        msg.blocks.retain(|b| match b {
            Block::PrefetchedContext { .. } => input.features.enable_prefetch,
            Block::SystemSquash { .. } => input.features.enable_rewind_squash,
            _ => true,
        });
        if msg.blocks.len() != before_len {
            msg.canonical_bytes_ref = None;
        }
        !msg.blocks.is_empty()
    });

    let mut slices = std::mem::take(&mut input.prefetched_slices);
    if input.features.enable_prefetch && !slices.is_empty() {
        for slice in &mut slices {
            slice.verbatim_lines = normalize_newlines(&slice.verbatim_lines);
            slice.reason = normalize_newlines(&slice.reason);
        }
        append_to_active_tail_user(&mut out, Block::PrefetchedContext { slices });
    }

    if !input.user_steer_notes.is_empty() {
        let steer_text = input
            .user_steer_notes
            .iter()
            .map(|s| format!("[USER STEER] {}", normalize_newlines(s.trim())))
            .collect::<Vec<_>>()
            .join("\n");
        append_to_active_tail_user(&mut out, Block::Text { text: steer_text });
    }

    out
}

/// Add a block to the last user message while it is still open; a finished message must never change.
fn append_to_active_tail_user(out: &mut Vec<Message>, block: Block) {
    let can_append_in_place = out.last().map(|m| m.role == Role::User && !m.complete).unwrap_or(false);
    if can_append_in_place {
        if let Some(last) = out.last_mut() {
            last.blocks.push(block);
            last.canonical_bytes_ref = None;
        }
    } else {
        let next_seq = out.iter().map(|m| m.seq).max().unwrap_or(0) + 1;
        out.push(synthetic_user_message(next_seq, vec![block]));
    }
}

fn synthetic_user_message(seq: u64, blocks: Vec<Block>) -> Message {
    Message {
        id: MessageId(format!("synthetic_user_{}", seq)),
        seq,
        role: Role::User,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: false,
        native_items: Vec::new(),
    }
}

fn compute_bridge_overhead(capabilities: &RequestCapabilities, is_first_turn_in_session: bool) -> BridgeOverheadReport {
    let (first_turn_fixed_tokens, continuation_tail_delta_tokens, counted_overhead_tokens) =
        if capabilities.squash_strategy == SquashStrategy::ResumeSessionAt {
            let counted = if is_first_turn_in_session {
                CLAUDE_BRIDGE_FIRST_TURN_OVERHEAD_TOKENS
            } else {
                CLAUDE_BRIDGE_FIRST_TURN_OVERHEAD_TOKENS.saturating_sub(CLAUDE_BRIDGE_CONTINUATION_DELTA_TOKENS)
            };
            (CLAUDE_BRIDGE_FIRST_TURN_OVERHEAD_TOKENS, CLAUDE_BRIDGE_CONTINUATION_DELTA_TOKENS, counted)
        } else {
            (0, 0, 0)
        };

    BridgeOverheadReport {
        first_turn_fixed_tokens,
        continuation_tail_delta_tokens,
        counted_overhead_tokens,
        min_cacheable_prefix_tokens: capabilities.min_cacheable_prefix_tokens,
        meets_min_cacheable_prefix: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_layer_names_the_tools_of_the_request() {
        let mut layers =
            vec!["[Layer 1]\n\n工具面模式: compact_2 [run_code, effort]\n\n[INLINE_NOTES_SPEC]".to_owned()];
        let tools = serde_json::json!([{"name":"read"}, {"name":"run_code"}, {"name":"mcp__fixture__inspect"}]);
        let line = tool_surface_line(tools.as_array().unwrap());
        assert_eq!(line, "工具面模式: classic_tools [read, run_code, mcp__fixture__inspect]");
        set_tool_surface_line(&mut layers, &line);
        assert_eq!(layers[0], format!("[Layer 1]\n\n{line}\n\n[INLINE_NOTES_SPEC]"));
    }

    #[test]
    fn the_line_of_a_sent_prompt_is_not_one_that_a_text_quotes() {
        let own = "工具面模式: compact_2 [run_code]";
        let prompt = format!(
            "[Layer 1]\n\n工具面模式: from [the instructions]\n\n{own}\n\n[REPORT_SPEC]\n\n\
             [Layer 2: 项目静态锚点]\n\n工具面模式: from [the project]"
        );
        assert_eq!(sent_tool_surface_line(&prompt), Some(own));
        assert_eq!(sent_tool_surface_line("A prompt without the layers of the harness."), None);
    }

    #[test]
    fn layer1_asks_for_periodic_concurrent_reports_with_images_when_report_is_exposed() {
        let layer1 = |tools: Value| {
            let schema = serde_json::json!({"mode": "compact_2", "tools": tools});
            build_layer1("", &HarnessFeatures::ultra_saver(), &schema)
        };
        let with = layer1(serde_json::json!([{"name":"run_code"}, {"name":"report"}]));
        assert!(
            with.contains("[REPORT_SPEC]")
                && [PROGRESS_BY_TOOL, PROGRESS_BY_TEXT]
                    .iter()
                    .all(|text| text.contains("大约每十步、或有重要发现时，"))
                && with.contains("并发调用")
                && with.contains("images")
                && with.contains("简体中文"),
            "{with}"
        );
        let without = layer1(serde_json::json!([{"name":"run_code"}]));
        assert!(!without.contains("[REPORT_SPEC]"));

        // A channel may take the tool away, and the next channel of the session may offer it again.
        let line = |tools: Value| tool_surface_line(tools.as_array().unwrap());
        let mut layers = vec![with.clone(), PROGRESS_BY_TOOL.to_owned()];
        set_tool_surface_line(&mut layers, &line(serde_json::json!([{"name":"run_code"}, {"name":"report_blocker"}])));
        assert!(layers[0].contains(PROGRESS_BY_TEXT) && !layers[0].contains(PROGRESS_BY_TOOL), "{}", layers[0]);
        assert_eq!(layers[1], PROGRESS_BY_TOOL, "a project may quote it");
        let offered = line(serde_json::json!([{"name":"run_code"}, {"name":"report"}]));
        set_tool_surface_line(&mut layers, &offered);
        assert_eq!(layers[0], with);

        // An earlier version said it in other words.
        let older = with.replace("大约每十步、或有重要发现时，", "每隔几步");
        let mut layers = vec![older.clone()];
        set_tool_surface_line(&mut layers, &offered);
        assert_eq!(layers[0], older);
        set_tool_surface_line(&mut layers, &line(serde_json::json!([{"name":"run_code"}])));
        assert!(layers[0].contains(PROGRESS_BY_TEXT) && !layers[0].contains("每隔几步"), "{}", layers[0]);
    }
}
