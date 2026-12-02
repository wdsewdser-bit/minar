//! 四层三明治确定性上下文拼装管线（SPEC 4.1 & DESIGN 5.3）。
//! 4-layer deterministic sandwich context assembler (SPEC 4.1 & DESIGN 5.3).

use std::collections::BTreeMap;

use harness_types::backend::{RequestCapabilities, SquashStrategy};
use harness_types::events::{BlobRef, Block, Message, PrefetchedSlice, Provenance, Role};
use harness_types::features::{tool_surface_for_features, ContextLimits, HarnessFeatures};
use harness_types::ids::MessageId;
use harness_types::tiers::Tier;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::note_parser::strip_historical_thinking;
use crate::skeletal_tower::{
    build_skeletal_tower, effective_context_limit, SkeletalTowerInput,
    TowerBudget, DEFAULT_IMAGE_TTL_TURNS,
};
use crate::{estimate_message_tokens, estimate_tokens, normalize_message, normalize_newlines};

/// Layer 1 推荐体积上限（SPEC 4.1：<= 1,800 Tokens）/ Layer 1 recommended budget ceiling.
pub const LAYER1_SOFT_CAP_TOKENS: u64 = 1_800;
/// Layer 2 推荐体积上限（SPEC 4.1：<= 1,200 Tokens）/ Layer 2 recommended budget ceiling.
pub const LAYER2_SOFT_CAP_TOKENS: u64 = 1_200;
/// claude-bridge 首轮不可控固定前缀开销（Tokens）/ claude-bridge first-turn fixed prefix overhead.
pub const CLAUDE_BRIDGE_FIRST_TURN_OVERHEAD_TOKENS: u64 = 870;
/// claude-bridge 第 2 轮起续接尾部固定差（Tokens）/ claude-bridge continuation tail delta.
pub const CLAUDE_BRIDGE_CONTINUATION_DELTA_TOKENS: u64 = 620;

/// 固定的 Ultra 系统提示后缀；放在稳定前缀之后，不进入锁定的窗口前缀。
pub const ULTRA_ORCHESTRATION_RULES: &str = "Ultra 模式 · 编排规则
1. 目标是不计成本把质量做到极致；先把任务拆成互不修改同一文件的子任务，并发派发给子代理。
2. 每轮并行安排 5～8 个审查视角：正确性、边界与并发、安全、回归、用户真实流程、简化、文档一致性、对抗式找茬。审查者使用干净上下文，视角差异只放在共享前缀之后。
3. 串行修复；也可在独立 worktree 中修复后合并，避免语义冲突。
4. 每条审查意见必须带真实触发场景；没有触发场景的假设性加固一律驳回。
5. 连续两轮没有新的「已复现」级问题就收尾。每轮修复后必须运行全部测试；使测试变红的修复必须回滚。
6. 默认最多 20 轮，可调整上限。达到上限或额度见底时，写台账，停在可恢复点并汇报。
7. 子代理预算沿用现有的「换窗次数」计量，不用 token 数。";

/// 三明治拼装纯函数输入 / Pure input for 4-layer sandwich assembly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SandwichInput {
    pub epoch_no: u64,
    pub features: HarnessFeatures,
    pub capabilities: RequestCapabilities,
    #[serde(default)]
    pub limits: ContextLimits,
    pub model_window: u64,
    pub max_output_reserve: u64,
    /// Layer 1 核心工程纪律提示词 / Layer 1 engineering discipline prompt.
    pub core_discipline: String,
    /// Layer 2 项目规则摘要（CLAUDE.md / AGENTS.md）/ Layer 2 project instructions summary.
    pub project_instructions: String,
    /// Layer 2 顶层目录树 / Layer 2 top-level workspace tree.
    pub directory_tree: String,
    /// Layer 2 已挂载 MCP / Skills 单行索引 / Layer 2 mounted MCP/Skills single-line entries.
    #[serde(default)]
    pub mcp_skills_index: Vec<String>,
    /// Layer 2 当前四档位可用模型别名清单（使用 BTreeMap 保证顺序确定性）。
    /// Layer 2 available 4-tier model alias list (BTreeMap for deterministic order).
    #[serde(default)]
    pub available_tier_models: BTreeMap<Tier, Vec<String>>,
    /// 当前 epoch 已锁定的 Layer 3 静态底座文本（若提供则原样复用保证字节锁定）。
    /// Pre-sealed Layer 3 text locked for the current epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_layer3_text: Option<String>,
    /// 若未提供 sealed_layer3_text，可现场由抽骨输入构建 Layer 3 / Optional skeletal tower input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skeletal_tower: Option<SkeletalTowerInput>,
    /// Layer 4 当前窗口内活跃增量消息 / Layer 4 in-window incremental messages.
    #[serde(default)]
    pub window_messages: Vec<Message>,
    /// 本轮前置预取切片（仅在 enable_prefetch == true 时挂载）/ Turn prefetched slices.
    #[serde(default)]
    pub prefetched_slices: Vec<PrefetchedSlice>,
    /// 本轮实时插话（[USER STEER]）/ Real-time user steer notes.
    #[serde(default)]
    pub user_steer_notes: Vec<String>,
    /// 是否会话首轮（用于 claude-bridge 870/620 固定开销口径统计）/ Whether first turn in session.
    #[serde(default)]
    pub is_first_turn_in_session: bool,
    /// 图片活跃窗口保留轮数（默认 3）/ Active-window image TTL in turns (default 3).
    #[serde(default = "default_image_ttl")]
    pub image_ttl_turns: u64,
    /// 额外注入的工具定义（如 MCP 工具），拼装时按 (server, tool) 稳定排序以保持缓存前缀稳定。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_tools: Vec<Value>,
}

fn default_image_ttl() -> u64 {
    DEFAULT_IMAGE_TTL_TURNS
}

/// 订阅桥接固定开销与最小前缀缓存报告 / Bridge fixed overhead & min-cacheable prefix report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeOverheadReport {
    pub first_turn_fixed_tokens: u64,
    pub continuation_tail_delta_tokens: u64,
    pub counted_overhead_tokens: u64,
    pub min_cacheable_prefix_tokens: Option<u32>,
    pub meets_min_cacheable_prefix: bool,
}

/// 各层体积统计 / Per-layer token budget report.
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
    pub total_tokens: u64,
    pub bridge_overhead: BridgeOverheadReport,
}

/// 确定性拼装结果 / Deterministic assembled context output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssembledContext {
    pub epoch_no: u64,
    /// 严格按 Layer 1, Layer 2, (若开启且非空) Layer 3 排列的系统前缀层。
    /// System prefix layers strictly ordered as [Layer 1, Layer 2, (optional) Layer 3].
    pub system_layers: Vec<String>,
    /// Layer 4 窗口内活跃消息流 / Layer 4 active window messages.
    pub messages: Vec<Message>,
    /// 随请求挂载的顶层工具 Schema / Top-level tool surface schema.
    pub tools_schema: Value,
    /// 规范序列化字节（同输入 100% 一致）/ Canonical serialized bytes (100% deterministic).
    pub canonical_bytes: Vec<u8>,
    /// 整体规范字节 BLAKE3 引用 / BLAKE3 BlobRef of canonical_bytes.
    pub canonical_blob: BlobRef,
    /// 前缀锁定区（system_layers + tools_schema）BLAKE3 引用，用于校验同窗口前缀字节锁定。
    /// BLAKE3 BlobRef of locked prefix (system_layers + tools_schema) for epoch stability checks.
    pub prefix_blob: BlobRef,
    /// 各层 Token 统计与桥接开销报告 / Layer budget & bridge overhead report.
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

/// Preserve a previously sent prefix verbatim while rebuilding only the active tail.
pub fn retain_epoch_prefix(assembled:&mut AssembledContext,system_layers:Vec<String>,tools_schema:Value) {
    assembled.system_layers=system_layers;assembled.tools_schema=tools_schema;
    assembled.canonical_bytes=serde_json::to_vec(&CanonicalEnvelope{epoch_no:assembled.epoch_no,system_layers:&assembled.system_layers,tools_schema:&assembled.tools_schema,messages:&assembled.messages}).expect("canonical envelope");
    assembled.canonical_blob=BlobRef::from_bytes(&assembled.canonical_bytes,"application/json");
    let prefix=serde_json::to_vec(&CanonicalPrefix{epoch_no:assembled.epoch_no,system_layers:&assembled.system_layers,tools_schema:&assembled.tools_schema}).expect("canonical prefix");
    assembled.prefix_blob=BlobRef::from_bytes(&prefix,"application/json");
}

fn split_mcp_sort_key(name: &str) -> (&str, &str) {
    if let Some(rest) = name.strip_prefix("mcp__") {
        if let Some((srv, tool)) = rest.split_once("__") {
            return (srv, tool);
        }
    }
    ("", name)
}

/// 将额外工具（如 MCP 工具）按 (server, tool) 稳定排序后追加到工具表。
pub fn append_sorted_extra_tools(tools_schema: &mut Value, extra_tools: &[Value]) {
    if extra_tools.is_empty() {
        return;
    }
    let mut sorted = extra_tools.to_vec();
    sorted.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        split_mcp_sort_key(an)
            .cmp(&split_mcp_sort_key(bn))
            .then_with(|| an.cmp(bn))
    });
    if let Some(arr) = tools_schema.get_mut("tools").and_then(Value::as_array_mut) {
        arr.extend(sorted);
    }
}

/// 四层三明治确定性拼装纯函数（SPEC 4.1 & DESIGN 5.3）。
/// Pure deterministic 4-layer sandwich assembly function (SPEC 4.1 & DESIGN 5.3).
pub fn assemble_sandwich(input: &SandwichInput) -> AssembledContext {
    let effective_limit = effective_context_limit(
        &input.limits,
        input.model_window,
        input.max_output_reserve,
    );
    let tower_budget = TowerBudget::for_effective_limit(effective_limit);

    let mut tools_schema = tool_surface_for_features(&input.features);
    append_sorted_extra_tools(&mut tools_schema, &input.extra_tools);

    // -------------------------------------------------------------------------
    // Layer 1: 全局核提示词（工程纪律 + 工具面契约 + 按开关裁剪的 <note>/rationale 规范）
    // -------------------------------------------------------------------------
    let layer1 = build_layer1(input, &tools_schema);

    // -------------------------------------------------------------------------
    // Layer 2: 项目静态锚点（CLAUDE.md/AGENTS.md + 目录树 + MCP/Skills + 四档位模型清单）
    // -------------------------------------------------------------------------
    let layer2 = build_layer2(input);

    // -------------------------------------------------------------------------
    // Layer 3: 15k 三级抽骨底座（仅在 enable_skeletal_handoff == true 时保留）
    // -------------------------------------------------------------------------
    let layer3 = build_layer3(input, tower_budget);

    let mut system_layers = vec![layer1.clone(), layer2.clone()];
    if let Some(ref l3) = layer3 {
        if !l3.is_empty() {
            system_layers.push(l3.clone());
        }
    }

    // -------------------------------------------------------------------------
    // Layer 4: 窗口内活跃增量（图片 TTL 折叠 + 按开关/能力处理 thinking/prefetch/squash）
    // -------------------------------------------------------------------------
    let messages = build_layer4(input);

    // 计算体积与桥接开销 / Compute token budgets and bridge overhead.
    let l1_tokens = estimate_tokens(&layer1);
    let l2_tokens = estimate_tokens(&layer2);
    let l3_tokens = layer3.as_deref().map(estimate_tokens).unwrap_or(0);
    let l4_tokens: u64 = messages.iter().map(estimate_message_tokens).sum();

    let bridge_overhead = compute_bridge_overhead(
        &input.capabilities,
        input.is_first_turn_in_session,
        l1_tokens + l2_tokens + l3_tokens,
    );
    let l1_effective_tokens = l1_tokens + bridge_overhead.counted_overhead_tokens;
    let total_tokens = l1_effective_tokens + l2_tokens + l3_tokens + l4_tokens;

    let budget = LayerBudgetUsage {
        effective_limit_tokens: effective_limit,
        layer1_tokens: l1_effective_tokens,
        layer1_within_cap: l1_effective_tokens <= LAYER1_SOFT_CAP_TOKENS,
        layer2_tokens: l2_tokens,
        layer2_within_cap: l2_tokens <= LAYER2_SOFT_CAP_TOKENS,
        layer3_tokens: l3_tokens,
        layer3_cap_tokens: tower_budget.total_tokens,
        layer3_within_cap: l3_tokens <= tower_budget.total_tokens,
        layer4_tokens: l4_tokens,
        total_tokens,
        bridge_overhead,
    };

    // 确定性规范字节序列化 / Deterministic canonical byte serialization.
    let canonical_bytes = serde_json::to_vec(&CanonicalEnvelope {
        epoch_no: input.epoch_no,
        system_layers: &system_layers,
        tools_schema: &tools_schema,
        messages: &messages,
    })
    .expect("canonical context serialization cannot fail");
    let canonical_blob = BlobRef::from_bytes(&canonical_bytes, "application/json");

    let prefix_bytes = serde_json::to_vec(&CanonicalPrefix {
        epoch_no: input.epoch_no,
        system_layers: &system_layers,
        tools_schema: &tools_schema,
    })
    .expect("canonical prefix serialization cannot fail");
    let prefix_blob = BlobRef::from_bytes(&prefix_bytes, "application/json");

    AssembledContext {
        epoch_no: input.epoch_no,
        system_layers,
        messages,
        tools_schema,
        canonical_bytes,
        canonical_blob,
        prefix_blob,
        budget,
    }
}

fn build_layer1(input: &SandwichInput, tools_schema: &Value) -> String {
    let mut sections = Vec::new();
    sections.push("[Layer 1: 全局核提示词]".to_string());
    // Unconditional static contract: feature toggles never churn this prefix in a session.
    sections.push("[PREFETCH_CONTRACT] Harness 可能在用户消息之后、你作答之前，由只读子代理提前调查，并以 <harness_note source=\"harness_runtime\"> 注入本轮。它是针对当前这条用户消息的调查结果，不是上一轮的内容。请区分两类内容：(a) 标为 Harness 从磁盘读取、带行号的原文窗口，是当前文件内容，可以直接引用，无需再 read/grep 重读核对；(b) 子代理写的结论或推断只是线索，可以采纳，但不是事实。结论与当前问题不符、自称‘未完成 / 无法判断’，或与 (a) 的原文矛盾时，须自行调查，不可直接把推断当事实。仅有 文件:行号 的子代理文字不等于 Harness 原文窗口。此说明不表示每轮一定预取。".to_string());
    let core = normalize_newlines(input.core_discipline.trim());
    if !core.is_empty() {
        sections.push(core);
    }

    // 附带工具面摘要（按 tool_surface_mode 切换）/ Include active tool surface mode & tool names.
    let mode_name = tools_schema
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let tool_names: Vec<&str> = tools_schema
        .get("tools")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
                .collect()
        })
        .unwrap_or_default();
    sections.push(tool_surface_mode_line(mode_name, &tool_names));
    if tool_names.contains(&"report") {
        sections.push("[REPORT_SPEC] 多步任务中每隔几步调用一次 report，用 1-2 句说明已完成什么、下一步做什么，使用用户的语言（不确定时用简体中文）；与其他工具在同一批里并发调用，不单独占一个回合。有可视成果（截图、渲染页面、图表、生成的图片）时，在 images 里附上工作区内的图片路径。".to_string());
    }

    // 按 HarnessFeatures 开关注入或裁剪 <note> 与 rationale 规范 / Conditional specs per feature flags.
    if input.features.enable_inline_notes {
        sections.push(
            "[INLINE_NOTES_SPEC] 可在非代码正文末尾附带 <note kind=\"decision|progress|constraint\" task=\"...\" status=\"todo|active|done|blocked\" evidence=\"<seq>\">...</note> 记录阶段结论与证据序号。".to_string()
        );
    }
    if input.features.enable_rationale {
        sections.push(
            "[RATIONALE_SPEC] 调用 run_code 时必填 rationale（至少15个非空白字符）：操作说明：写明本次操作的用途、不采用的做法和预期结果；参数被拒绝且工具尚未执行时只允许补充一次，不要重放已执行命令。".to_string()
        );
    }

    sections.join("\n\n")
}

fn tool_surface_mode_line(mode: &str, names: &[&str]) -> String {
    format!("工具面模式: {mode} [{}]", names.join(", "))
}

/// Overwrite only the wire prompt summary, after the bridge has pinned its actual tools.
pub fn apply_bridge_tool_surface(system_layers: &mut [String], tools: &[Value]) {
    let Some(layer) = system_layers.first_mut() else { return };
    let Some((start, line)) = layer.rmatch_indices("工具面模式: ")
        .find(|(i, _)| *i == 0 || layer.as_bytes()[i - 1] == b'\n') else { return };
    let end = layer[start + line.len()..].find('\n')
        .map_or(layer.len(), |end| start + line.len() + end);
    let names: Vec<_> = tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
    let mode = if names.iter().any(|n| matches!(*n, "read" | "bash" | "edit" | "write")) { "classic_tools" } else { "compact_2" };
    layer.replace_range(start..end, &tool_surface_mode_line(mode, &names));
}

#[cfg(test)]
mod bridge_surface_tests {
    use super::*;

    #[test]
    fn bridge_tool_surface_reports_only_pinned_tools() {
        let mut layers = vec!["[Layer 1]\n\n工具面模式: compact_2 [run_code, effort]\n\n[RATIONALE_SPEC]".to_owned()];
        let tools = serde_json::json!([{"name":"read"}, {"name":"run_code"}, {"name":"mcp__fixture__inspect"}]);
        apply_bridge_tool_surface(&mut layers, tools.as_array().unwrap());
        assert_eq!(layers[0], "[Layer 1]\n\n工具面模式: classic_tools [read, run_code, mcp__fixture__inspect]\n\n[RATIONALE_SPEC]");
    }

    #[test]
    fn layer1_asks_for_periodic_concurrent_reports_with_images_when_report_is_exposed() {
        let input: SandwichInput = serde_json::from_value(serde_json::json!({
            "epoch_no": 0, "features": HarnessFeatures::ultra_saver(), "capabilities": RequestCapabilities::native_api(0),
            "model_window": 200000, "max_output_reserve": 8000, "core_discipline": "", "project_instructions": "", "directory_tree": ""
        })).unwrap();
        let with = build_layer1(&input, &serde_json::json!({"mode":"compact_2","tools":[{"name":"run_code"}, {"name":"report"}]}));
        assert!(with.contains("[REPORT_SPEC]") && with.contains("每隔几步调用一次 report") && with.contains("并发调用") && with.contains("images") && with.contains("简体中文"), "{with}");
        let without = build_layer1(&input, &serde_json::json!({"mode":"compact_2","tools":[{"name":"run_code"}]}));
        assert!(!without.contains("[REPORT_SPEC]"));
    }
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
        let mut sorted: Vec<String> = input
            .mcp_skills_index
            .iter()
            .map(|s| normalize_newlines(s))
            .collect();
        sorted.sort();
        sorted.dedup();
        sections.push(format!("已挂载 MCP/Skills:\n{}", sorted.join("\n")));
    }
    if !input.available_tier_models.is_empty() {
        let mut tier_lines = Vec::new();
        for (tier, models) in &input.available_tier_models {
            let tier_name = match tier {
                Tier::Low => "low",
                Tier::Med => "med",
                Tier::High => "high",
                Tier::XHigh => "xhigh",
            };
            let mut sorted_models: Vec<String> =
                models.iter().map(|m| normalize_newlines(m)).collect();
            sorted_models.sort();
            sorted_models.dedup();
            tier_lines.push(format!("- {}: {}", tier_name, sorted_models.join(", ")));
        }
        sections.push(format!("可用四档模型别名:\n{}", tier_lines.join("\n")));
    }

    sections.join("\n\n")
}

fn build_layer3(input: &SandwichInput, tower_budget: TowerBudget) -> Option<String> {
    if !input.features.enable_skeletal_handoff {
        return None;
    }
    if let Some(ref sealed) = input.sealed_layer3_text {
        return Some(normalize_newlines(sealed));
    }
    if let Some(ref tower_input) = input.skeletal_tower {
        let mut scoped_input = tower_input.clone();
        scoped_input.budget = tower_budget;
        let tower = build_skeletal_tower(&scoped_input, &input.features);
        if tower.enabled && !tower.rendered_text.is_empty() {
            return Some(tower.rendered_text);
        }
    }
    None
}

fn build_layer4(input: &SandwichInput) -> Vec<Message> {
    // 0. 跨平台换行符归一化 / Normalize newlines across all input messages.
    let normalized: Vec<Message> = input.window_messages.iter().map(normalize_message).collect();

    // Never mutate cached active-window image prefixes. TTL belongs to tower/window transitions.
    let after_images = normalized;

    // 2. 按 enable_rationale 与 can_strip_thinking_in_window 决定是否剥离历史 thinking
    // 2. Strip historical thinking only when enabled AND backend supports in-window stripping.
    let after_thinking =
        strip_historical_thinking(&after_images, &input.features, &input.capabilities);

    // 3. 按开关裁剪 PrefetchedContext 与 SystemSquash 块，清理失效 canonical_bytes_ref 并移除空消息
    // 3. Crop blocks per feature toggles, invalidate stale canonical_bytes_ref, drop empty messages.
    let mut out: Vec<Message> = after_thinking
        .into_iter()
        .filter_map(|mut msg| {
            let before_len = msg.blocks.len();
            msg.blocks.retain(|b| match b {
                Block::PrefetchedContext { .. } => input.features.enable_prefetch,
                Block::SystemSquash { .. } => input.features.enable_rewind_squash,
                _ => true,
            });
            if msg.blocks.len() != before_len {
                msg.canonical_bytes_ref = None;
            }
            if msg.blocks.is_empty() {
                None
            } else {
                Some(msg)
            }
        })
        .collect();

    let normalized_slices: Vec<PrefetchedSlice> = input
        .prefetched_slices
        .iter()
        .map(|s| {
            let mut c = s.clone();
            c.verbatim_lines = normalize_newlines(&c.verbatim_lines);
            c.reason = normalize_newlines(&c.reason);
            c
        })
        .collect();

    // 4. 严禁原地修改已封口或非末尾的用户消息：仅当末尾为未封口 Role::User 时追加，否则追加新末尾用户消息
    // 4. Never mutate sealed/earlier messages: attach only to trailing incomplete User message, else append.
    if input.features.enable_prefetch && !normalized_slices.is_empty() {
        let slice_block = Block::PrefetchedContext {
            slices: normalized_slices,
        };
        append_to_active_tail_user(&mut out, slice_block);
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

fn append_to_active_tail_user(out: &mut Vec<Message>, block: Block) {
    let can_append_in_place = out
        .last()
        .map(|m| m.role == Role::User && !m.complete)
        .unwrap_or(false);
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

fn compute_bridge_overhead(
    capabilities: &RequestCapabilities,
    is_first_turn_in_session: bool,
    total_prefix_tokens: u64,
) -> BridgeOverheadReport {
    let (first_turn_fixed_tokens, continuation_tail_delta_tokens, counted_overhead_tokens) =
        if capabilities.squash_strategy == SquashStrategy::ResumeSessionAt {
            let counted = if is_first_turn_in_session {
                CLAUDE_BRIDGE_FIRST_TURN_OVERHEAD_TOKENS
            } else {
                CLAUDE_BRIDGE_FIRST_TURN_OVERHEAD_TOKENS
                    .saturating_sub(CLAUDE_BRIDGE_CONTINUATION_DELTA_TOKENS)
            };
            (
                CLAUDE_BRIDGE_FIRST_TURN_OVERHEAD_TOKENS,
                CLAUDE_BRIDGE_CONTINUATION_DELTA_TOKENS,
                counted,
            )
        } else {
            (0, 0, 0)
        };

    let effective_prefix = total_prefix_tokens + counted_overhead_tokens;
    let meets_min_cacheable_prefix = capabilities
        .min_cacheable_prefix_tokens
        .map(|min_tok| effective_prefix >= min_tok as u64)
        .unwrap_or(true);

    BridgeOverheadReport {
        first_turn_fixed_tokens,
        continuation_tail_delta_tokens,
        counted_overhead_tokens,
        min_cacheable_prefix_tokens: capabilities.min_cacheable_prefix_tokens,
        meets_min_cacheable_prefix,
    }
}
