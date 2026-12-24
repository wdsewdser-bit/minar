//! 四层三明治确定性上下文拼装管线（SPEC 4.1 & DESIGN 5.3）。
//! 4-layer deterministic sandwich context assembler (SPEC 4.1 & DESIGN 5.3).

use std::collections::BTreeMap;
use std::io::BufWriter;

use harness_types::backend::{RequestCapabilities, SquashStrategy};
use harness_types::events::{BlobRef, Block, Message, PrefetchedSlice, Provenance, Role};
use harness_types::features::{tool_surface_for_features, ContextLimits, HarnessFeatures};
use harness_types::ids::MessageId;
use harness_types::tiers::Tier;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::note_parser::strip_historical_thinking;
use crate::skeletal_tower::{build_skeletal_tower, effective_context_limit, SkeletalTowerInput, TowerBudget};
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
2. 每轮并行安排 5～8 个审查视角（见下方「Ultra 模式 · 审查视角库」：正确性、边界与并发、安全、回归、用户真实流程、简化、文档一致性、对抗式找茬）。派审查子代理时用 subagent 的 perspective 参数指定视角（填视角 id），并使用干净上下文（context: \"fresh\"、allow_write: false）；task 只写共享的任务背景与改动范围且各视角完全一致，视角说明由系统接在任务末尾，以复用共享前缀缓存。
3. 串行修复；也可在独立 worktree 中修复后合并，避免语义冲突。
4. 每条审查意见必须带真实触发场景；没有触发场景的假设性加固一律驳回。
5. 连续两轮没有新的「已复现」级问题就收尾。每轮修复后必须运行全部测试；使测试变红的修复必须回滚。
6. 默认最多 20 轮，可调整上限。达到上限或额度见底时，写台账，停在可恢复点并汇报。
7. 子代理预算沿用现有的「换窗次数」计量，不用 token 数。";

/// Ultra 模式结构化审查视角定义（确定性静态常量，不含动态时间字段，避免破坏前缀缓存）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UltraReviewPerspective {
    pub id: &'static str,
    pub name: &'static str,
    pub task: &'static str,
}

/// 固定的 8 个 Ultra 审查视角库（按确定性顺序排列）。
pub const ULTRA_REVIEW_PERSPECTIVES: [UltraReviewPerspective; 8] = [
    UltraReviewPerspective {
        id: "correctness",
        name: "正确性",
        task: "审查核心逻辑、状态机流转、数据校验、计算口径与错误分支是否满足需求与接口契约。有效意见标准：必须给出真实可到达的输入、状态或调用路径，指明会产生何种错误结果或违反哪条不变量；没有真实触发场景的假设性担忧一律无效。",
    },
    UltraReviewPerspective {
        id: "boundary_concurrency",
        name: "边界与并发",
        task: "审查空集合/极值/超长截断/时钟跳变、锁顺序、异步竞态、重试幂等、部分失败与重启恢复。有效意见标准：必须给出具体的边界输入或交错时序（如两步并发、超时竞态或中途重启），说明如何触发死锁、丢失更新、越界或状态撕裂；没有真实触发场景的推测一律无效。",
    },
    UltraReviewPerspective {
        id: "security",
        name: "安全",
        task: "审查权限校验、输入验证与注入、路径穿越、越权访问、敏感信息泄露与资源耗尽风险。有效意见标准：必须指出可实际到达的输入路径及具体安全后果（越权、泄露、注入或拒绝服务），禁止仅提“建议加强防护”却无真实触发场景的意见。",
    },
    UltraReviewPerspective {
        id: "regression",
        name: "回归",
        task: "审查改动是否破坏既有功能、持久化数据兼容、事件与接口字段约定、其他通道（API/Claude/AGY）行为或现有测试前提。有效意见标准：必须点名具体受影响的调用方、历史存储格式或契约字段，给出新改动导致原有流程退化的真实触发场景。",
    },
    UltraReviewPerspective {
        id: "user_flow",
        name: "用户真实流程",
        task: "站在真实用户端到端使用视角，审查交互入口、状态同步、错误提示、前后端字段衔接以及断线/刷新/重启后的表现。有效意见标准：必须描述从用户操作到界面反馈的完整步骤，指明在哪一步会出现卡死、信息缺失、状态不同步或误导；没有真实触发场景与具体操作路径的泛泛体验建议无效。",
    },
    UltraReviewPerspective {
        id: "simplification",
        name: "简化",
        task: "审查是否存在过度设计、重复逻辑、死代码、冗余抽象或不必要的状态同步，在不损失语义、可靠性与兼容性的前提下识别可简化的实现。有效意见标准：必须指明具体的冗余分支或重复逻辑，给出简化方案，并说明为什么不会破坏任何真实触发场景下的行为。",
    },
    UltraReviewPerspective {
        id: "doc_consistency",
        name: "文档一致性",
        task: "审查实现行为、错误码、注释、工具参数说明、界面文案及项目文档之间是否存在描述漂移或误导。有效意见标准：必须同时指明具体代码位置与不一致的文案/注释/文档内容，并给出真实触发场景说明该不一致会造成什么误判。",
    },
    UltraReviewPerspective {
        id: "adversarial",
        name: "对抗式找茬",
        task: "主动构造反例与极端工况挑战当前实现，专门排查“表面合理但在特定条件下失效”的隐蔽假设（如缓存错用、旧数据残留、跨模块联动漏改、并发关闭）。有效意见标准：必须给出可复现的反例或具体失败场景及直接后果；拿不出真实触发场景的质疑一律驳回。",
    },
];

/// 按 id 或中文名称查找结构化审查视角。
pub fn find_ultra_review_perspective(key: &str) -> Option<&'static UltraReviewPerspective> {
    let trimmed = key.trim();
    ULTRA_REVIEW_PERSPECTIVES.iter().find(|p| p.id.eq_ignore_ascii_case(trimmed) || p.name == trimmed)
}

/// 渲染确定性审查视角库文本（固定顺序，不含时间等动态值）。
pub fn render_ultra_review_perspectives() -> String {
    let mut out = String::from("Ultra 模式 · 审查视角库");
    for (idx, p) in ULTRA_REVIEW_PERSPECTIVES.iter().enumerate() {
        out.push_str(&format!(
            "
{}. {}（{}）：{}",
            idx + 1,
            p.name,
            p.id,
            p.task
        ));
    }
    out
}

/// 组装开启 Ultra 时注入主会话的系统后缀（编排规则 + 审查视角库，内容完全确定）。
pub fn ultra_system_suffix() -> String {
    format!("{ULTRA_ORCHESTRATION_RULES}\n\n{}", render_ultra_review_perspectives())
}

/// 组装审查子代理提示词：共享前缀原样置前，视角差异只追加在末尾。
pub fn build_review_subagent_brief(shared_prefix: &str, perspective: &UltraReviewPerspective) -> String {
    let prefix = shared_prefix.trim_end();
    if prefix.is_empty() {
        format!("[审查视角：{}（{}）]\n{}", perspective.name, perspective.id, perspective.task)
    } else {
        format!("{prefix}\n\n[审查视角：{}（{}）]\n{}", perspective.name, perspective.id, perspective.task)
    }
}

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
    /// Always empty. Releases before 1.0 kept the serialized request here and still expect the field when
    /// they take over a running turn.
    #[serde(skip_deserializing)]
    canonical_bytes: [u8; 0],
    /// Hash of the whole request as JSON ([`CanonicalEnvelope`]).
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

/// Preserve a previously sent prefix verbatim while rebuilding only the active tail.
pub fn retain_epoch_prefix(assembled: &mut AssembledContext, system_layers: Vec<String>, tools_schema: Value) {
    assembled.budget.refresh_prefix(&system_layers, &tools_schema);
    assembled.system_layers = system_layers;
    assembled.tools_schema = tools_schema;
    (assembled.canonical_blob, assembled.prefix_blob) =
        canonical_blobs(assembled.epoch_no, &assembled.system_layers, &assembled.tools_schema, &assembled.messages);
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
        split_mcp_sort_key(an).cmp(&split_mcp_sort_key(bn)).then_with(|| an.cmp(bn))
    });
    if let Some(arr) = tools_schema.get_mut("tools").and_then(Value::as_array_mut) {
        arr.extend(sorted);
    }
}

/// Assemble the four layers of one request. The same input always gives the same bytes.
pub fn assemble_sandwich(input: &SandwichInput) -> AssembledContext {
    assemble_sandwich_with_prefix_and_patch(input.clone(), None, None, |_| {})
}

/// Like [`assemble_sandwich`], but keeps the locked system layers or tool catalog of the epoch and lets the
/// caller change the catalog before it is measured and hashed. The window moves into the result.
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

    // 附带工具面摘要（按 tool_surface_mode 切换）/ Include active tool surface mode & tool names.
    let mode_name = tools_schema.get("mode").and_then(|v| v.as_str()).unwrap_or("unknown");
    let tool_names: Vec<&str> = tools_schema
        .get("tools")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|t| t.get("name").and_then(|n| n.as_str())).collect())
        .unwrap_or_default();
    sections.push(tool_surface_mode_line(mode_name, &tool_names));
    if tool_names.contains(&"report") {
        sections.push("[REPORT_SPEC] 多步任务中每隔几步调用一次 report，用 1-2 句说明已完成什么、下一步做什么，使用用户的语言（不确定时用简体中文）；与其他工具在同一批里并发调用，不单独占一个回合。有可视成果（截图、渲染页面、图表、生成的图片）时，在 images 里附上工作区内的图片路径。".to_string());
    }

    // 按 HarnessFeatures 开关注入或裁剪 <note> 规范 / Inline note spec is feature-gated.
    if features.enable_inline_notes {
        sections.push(
            "[INLINE_NOTES_SPEC] 可在非代码正文末尾附带 <note kind=\"decision|progress|constraint\" task=\"...\" status=\"todo|active|done|blocked\" evidence=\"<seq>\">...</note> 记录阶段结论与证据序号。".to_string()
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
    let Some((start, line)) =
        layer.rmatch_indices("工具面模式: ").find(|(i, _)| *i == 0 || layer.as_bytes()[i - 1] == b'\n')
    else {
        return;
    };
    let end = layer[start + line.len()..].find('\n').map_or(layer.len(), |end| start + line.len() + end);
    let names: Vec<_> = tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
    let mode = if names.iter().any(|n| matches!(*n, "read" | "bash" | "edit" | "write")) {
        "classic_tools"
    } else {
        "compact_2"
    };
    layer.replace_range(start..end, &tool_surface_mode_line(mode, &names));
}

#[cfg(test)]
mod bridge_surface_tests {
    use super::*;

    #[test]
    fn bridge_tool_surface_reports_only_pinned_tools() {
        let mut layers =
            vec!["[Layer 1]\n\n工具面模式: compact_2 [run_code, effort]\n\n[INLINE_NOTES_SPEC]".to_owned()];
        let tools = serde_json::json!([{"name":"read"}, {"name":"run_code"}, {"name":"mcp__fixture__inspect"}]);
        apply_bridge_tool_surface(&mut layers, tools.as_array().unwrap());
        assert_eq!(
            layers[0],
            "[Layer 1]\n\n工具面模式: classic_tools [read, run_code, mcp__fixture__inspect]\n\n[INLINE_NOTES_SPEC]"
        );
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
                && with.contains("每隔几步调用一次 report")
                && with.contains("并发调用")
                && with.contains("images")
                && with.contains("简体中文"),
            "{with}"
        );
        let without = layer1(serde_json::json!([{"name":"run_code"}]));
        assert!(!without.contains("[REPORT_SPEC]"));
    }
}

#[cfg(test)]
mod ultra_perspective_tests {
    use super::*;

    #[test]
    fn subagent_schema_advertises_every_review_perspective() {
        let schema = harness_types::features::subagent_tool_schema();
        let listed: Vec<&str> = schema["parameters"]["properties"]["perspective"]["enum"]
            .as_array()
            .expect("perspective enum")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        let ids: Vec<&str> = ULTRA_REVIEW_PERSPECTIVES.iter().map(|p| p.id).collect();
        assert_eq!(listed, ids);
    }

    #[test]
    fn ultra_review_perspectives_are_structured_complete_and_deterministic() {
        assert_eq!(ULTRA_REVIEW_PERSPECTIVES.len(), 8);
        let names: Vec<&str> = ULTRA_REVIEW_PERSPECTIVES.iter().map(|p| p.name).collect();
        assert_eq!(
            names,
            vec!["正确性", "边界与并发", "安全", "回归", "用户真实流程", "简化", "文档一致性", "对抗式找茬",]
        );
        for p in ULTRA_REVIEW_PERSPECTIVES {
            assert!(!p.id.trim().is_empty());
            assert!(!p.task.trim().is_empty());
            assert!(p.task.contains("有效意见标准"), "perspective {} must define validity bar", p.name);
            assert!(
                p.task.contains("触发场景") || p.task.contains("反例"),
                "perspective {} must require concrete trigger",
                p.name
            );
            assert_eq!(find_ultra_review_perspective(p.id), Some(&p));
            assert_eq!(find_ultra_review_perspective(p.name), Some(&p));
        }

        let first = ultra_system_suffix();
        let second = ultra_system_suffix();
        assert_eq!(first, second, "ultra system suffix must be byte-deterministic");
        assert!(first.contains(ULTRA_ORCHESTRATION_RULES));
        assert!(first.contains("Ultra 模式 · 审查视角库"));
        assert!(first.contains("context: \"fresh\""));
    }

    #[test]
    fn review_subagent_brief_keeps_shared_prefix_identical_and_appends_perspective_at_tail() {
        let shared = "请审查本次改动\n改动文件：crates/server/src/usage.rs";
        let sec = find_ultra_review_perspective("安全").unwrap();
        let reg = find_ultra_review_perspective("regression").unwrap();
        let brief_sec = build_review_subagent_brief(shared, sec);
        let brief_reg = build_review_subagent_brief(shared, reg);

        assert!(brief_sec.starts_with(shared));
        assert!(brief_reg.starts_with(shared));
        assert_eq!(&brief_sec[..shared.len()], &brief_reg[..shared.len()]);
        assert!(brief_sec.ends_with(sec.task));
        assert!(brief_reg.ends_with(reg.task));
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
        let mut sorted: Vec<String> = input.mcp_skills_index.iter().map(|s| normalize_newlines(s)).collect();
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
            let mut sorted_models: Vec<String> = models.iter().map(|m| normalize_newlines(m)).collect();
            sorted_models.sort();
            sorted_models.dedup();
            tier_lines.push(format!("- {}: {}", tier_name, sorted_models.join(", ")));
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
