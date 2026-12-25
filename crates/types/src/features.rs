//! 特性模块化开关、预设、上下文上限阈值与双工具面 Schema（SPEC 3.1 & 5.1）。
//! Feature flags, presets, context limits/thresholds, and dual tool surface schemas (SPEC 3.1 & 5.1).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

/// 顶层工具面模式（默认 compact_2 节省上下文）/ Top-level tool surface mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSurfaceMode {
    /// 顶层仅暴露 run_code + effort（默认节省上下文）/ Expose only run_code + effort.
    #[serde(rename = "compact_2")]
    Compact2,
    /// 顶层展开传统工具 / Classic tool surface.
    ClassicTools,
}

/// 特性开关组合预设（对应 RPC features.get / features.set）/ Feature flag preset names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeaturePreset {
    /// 节省上下文（compact_2，预取默认关闭）/ Context Saver preset.
    UltraSaver,
    /// 均衡模式（保留后台折叠与安全护栏，关闭强门禁与前置预取，classic_tools）/ Balanced preset.
    Balanced,
    /// 原生经典模式（全部优化关闭 + classic_tools）/ Vanilla classic client parity preset.
    VanillaClassic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all="snake_case")]
pub enum AntiSlumpMode { #[default] Subagent, Borrow }

/// 全功能模块化开关（支持预设一键切换或独立开关）/ Modular feature flags.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessFeatures {
    /// Browser tool availability is fixed when the session is created.
    #[serde(default = "crate::browser::default_enabled")]
    pub enable_browser: bool,
    /// 聊天内图片预览（摘要缩略图、悬停预览、灯箱）；仅影响界面 / Chat image preview (UI only).
    #[serde(default = "default_chat_image_preview")]
    pub enable_chat_image_preview: bool,
    /// Persist account-level subscription quota readings for user turns.
    #[serde(default = "crate::browser::default_enabled")]
    pub enable_turn_quota: bool,
    /// 前置源码切片预取 / Low-tier pre-turn source slice prefetching.
    pub enable_prefetch: bool,
    /// Session can dispatch subagents/teams. When false the `subagent` and `team` tools are absent
    /// from the tool surface and MCP catalog and are rejected at execution time.
    #[serde(default = "crate::browser::default_enabled")]
    pub enable_subagents: bool,
    /// 剥离已封口的历史思考（后端支持时）/ Strip sealed historical thinking on supported backends.
    pub enable_rationale: bool,
    /// 微事务检查点闪回折叠 / Checkpoint-based Rewind-Squash compaction.
    pub enable_rewind_squash: bool,
    /// Idle 边界尾部剥离同会话转写中的思考块（仅支持该能力的桥接生效）/ Tail-strip assistant thinking in transcript at Idle boundary.
    pub enable_thinking_tail_strip: bool,
    /// 批次级双层静默语法预检 / Batch two-tier silent preflight gate.
    pub enable_silent_preflight: bool,
    /// 15k 抽骨换窗与三级章节塔 / 15k skeletal handoff and 3-level chapter tower.
    pub enable_skeletal_handoff: bool,
    /// In-turn SDK tool-boundary context handoff (independent of the legacy idle schedule).
    #[serde(default = "crate::browser::default_enabled")]
    pub enable_claude_in_turn_handoff: bool,
    /// Opt-in executor-written corrections for the same Claude SDK run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enable_mistake_notes: bool,
    /// 正文 <note> 流式顺手记 / Code-fence-aware inline <note> extraction.
    pub enable_inline_notes: bool,
    /// low 档连续报错自动提档熔断 / Anti-slump auto-escalation from low to med.
    pub enable_anti_slump: bool,
    #[serde(default)]
    pub anti_slump_mode: AntiSlumpMode,
    /// bash exit 0 日志静默折叠 / Silent folding of clean bash exit-0 output.
    pub enable_bash_compress: bool,
    /// 写后受控定向验证工具（默认关闭）/ Controlled post-write targeted verification (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_targeted_verify")]
    pub targeted_verify: bool,
    /// 失败堆栈帧源码上下文自动抽取（默认关闭）/ Automatic source context bundling for failure stack frames (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_trace_bundling")]
    pub trace_bundling: bool,
    /// 补丁与验证证据版本绑定（默认关闭）/ Version-bound proof-carrying patch verification (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_proof_carrying_patch")]
    pub proof_carrying_patch: bool,
    /// P1b 事实验证回执投影（默认关闭）/ P1b fact-backed receipt projection (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_receipt_facts")]
    pub receipt_facts: bool,
    /// D4 动态软闸门（默认开启；long4 对照 flat 中位数降 24.9%）/ D4 dynamic soft behavior gate (default on).
    #[serde(default = "crate::browser::default_enabled", alias = "enable_soft_gate")]
    pub soft_gate: bool,
    /// AGY 后台常驻交互模式（默认开启，异常自动回退单次模式）/ AGY background resident interactive mode (default on, falls back to -p).
    #[serde(default = "crate::browser::default_enabled", alias = "enable_agy_resident")]
    pub agy_resident: bool,
    /// AGY 本地 Gemini 原生网关模式（默认关闭）/ AGY local Gemini native gateway mode (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_agy_gateway")]
    pub agy_gateway: bool,
    /// 精简模型可见的文件写入回执；不改变写入日志或回滚数据（默认关闭：long4 p14 实测开启后轮数均值 73→108，分数无差异）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_compact_edit_ack")]
    pub compact_edit_ack: bool,
    /// run_code 日志反复出现 [object Object] 时向模型提示（默认关闭，与 compact_edit_ack 同批实验未见收益）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_object_object_hint")]
    pub object_object_hint: bool,
    /// h.edit 接受 {old, new} 唯一字符串替换并可省略 expected_rev，宿主自己定位行号和取 rev（默认关闭，A/B 实验用）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_edit_by_string")]
    pub edit_by_string: bool,
    /// 换窗经验逐条编号保存：程序原样保管，模型按编号增删，代替整段重写的 work_style（默认关闭，A/B 实验用）。
    /// Keep window experience as numbered notes instead of a rewritten work_style paragraph (default off).
    #[serde(default, skip_serializing_if = "std::ops::Not::not", alias = "enable_numbered_experience")]
    pub numbered_experience: bool,
    /// 批量双层静默预检启用 Tier 2 编译/类型检查（需同时开启 enable_silent_preflight，默认关闭）。
    /// Enable Tier 2 compile/typecheck silent preflight (requires enable_silent_preflight, default off).
    #[serde(default)]
    pub enable_tier2_preflight: bool,
    /// 窗口切换/压缩时非 Pin 图片保留轮数（默认 3；绝不在活跃窗口内原地改写以免击穿 KV 缓存）。
    /// Non-pinned image retention turns on window transitions/compaction (default 3; never mutates active-window prefix).
    #[serde(default = "default_image_ttl_turns")]
    pub image_ttl_turns: u64,
    /// 上下文换窗软提醒阈值百分比（None 使用默认策略；配置 10..=95 时覆盖默认催促线）。
    /// Optional soft-remind/urge handoff threshold percent (None = auto default; 10..=95 overrides urge ratio).
    #[serde(default)]
    pub handoff_soft_remind_percent: Option<u8>,
    /// 上下文强制换窗阈值百分比（None 使用默认策略；配置 15..=99 且大于软提醒线时覆盖默认强制线）。
    /// Optional force handoff threshold percent (None = auto default; 15..=99 > soft_remind overrides force ratio).
    #[serde(default)]
    pub handoff_force_percent: Option<u8>,
    /// 顶层暴露的工具面模式 / Exposed top-level tool surface mode.
    pub tool_surface_mode: ToolSurfaceMode,
}

impl HarnessFeatures {
    /// 预设一：节省上下文（compact_2，预取默认关闭）/ Context Saver preset: ultra_saver.
    pub fn ultra_saver() -> Self {
        Self {
            enable_browser: true,
            enable_chat_image_preview: true,
            enable_turn_quota: true,
            enable_prefetch: false,
            enable_subagents: true,
            enable_rationale: true,
            enable_rewind_squash: true,
            enable_thinking_tail_strip: true,
            enable_silent_preflight: true,
            enable_skeletal_handoff: true,
            enable_mistake_notes: false,
            enable_claude_in_turn_handoff: true,
            enable_inline_notes: true,
            enable_anti_slump: true,
            anti_slump_mode: AntiSlumpMode::Subagent,
            enable_bash_compress: true,
            targeted_verify: false,
            trace_bundling: false,
            proof_carrying_patch: false,
            receipt_facts: false,
            soft_gate: true,
            agy_resident: true,
            agy_gateway: false,
            compact_edit_ack: false,
            object_object_hint: false,
            edit_by_string: false,
            numbered_experience: false,
            enable_tier2_preflight: false,
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            handoff_soft_remind_percent: None,
            handoff_force_percent: None,
            tool_surface_mode: ToolSurfaceMode::Compact2,
        }
    }

    /// 预设二：均衡模式（开启核心自动压缩与安全护栏，关闭强约束与额外预取）/ Preset: balanced.
    pub fn balanced() -> Self {
        Self {
            enable_browser: true,
            enable_chat_image_preview: true,
            enable_turn_quota: true,
            enable_prefetch: false,
            enable_subagents: true,
            enable_rationale: false,
            enable_rewind_squash: true,
            enable_thinking_tail_strip: true,
            enable_silent_preflight: true,
            enable_skeletal_handoff: true,
            enable_mistake_notes: false,
            enable_claude_in_turn_handoff: true,
            enable_inline_notes: true,
            enable_anti_slump: true,
            anti_slump_mode: AntiSlumpMode::Subagent,
            enable_bash_compress: true,
            targeted_verify: false,
            trace_bundling: false,
            proof_carrying_patch: false,
            receipt_facts: false,
            soft_gate: false,
            agy_resident: true,
            agy_gateway: false,
            compact_edit_ack: false,
            object_object_hint: false,
            edit_by_string: false,
            numbered_experience: false,
            enable_tier2_preflight: false,
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            handoff_soft_remind_percent: None,
            handoff_force_percent: None,
            tool_surface_mode: ToolSurfaceMode::ClassicTools,
        }
    }

    /// 预设三：原生经典（全部优化关闭 + classic_tools）/ Preset: vanilla_classic.
    pub fn vanilla_classic() -> Self {
        Self {
            enable_browser: true,
            enable_chat_image_preview: true,
            enable_turn_quota: true,
            enable_prefetch: false,
            enable_subagents: true,
            enable_rationale: false,
            enable_rewind_squash: false,
            enable_thinking_tail_strip: false,
            enable_silent_preflight: false,
            enable_skeletal_handoff: false,
            enable_mistake_notes: false,
            enable_claude_in_turn_handoff: true,
            enable_inline_notes: false,
            enable_anti_slump: false,
            anti_slump_mode: AntiSlumpMode::Subagent,
            enable_bash_compress: false,
            targeted_verify: false,
            trace_bundling: false,
            proof_carrying_patch: false,
            receipt_facts: false,
            soft_gate: false,
            agy_resident: false,
            agy_gateway: false,
            compact_edit_ack: false,
            object_object_hint: false,
            edit_by_string: false,
            numbered_experience: false,
            enable_tier2_preflight: false,
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            handoff_soft_remind_percent: None,
            handoff_force_percent: None,
            tool_surface_mode: ToolSurfaceMode::ClassicTools,
        }
    }

    /// 按预设枚举构造 / Construct from a FeaturePreset.
    pub fn from_preset(preset: FeaturePreset) -> Self {
        match preset {
            FeaturePreset::UltraSaver => Self::ultra_saver(),
            FeaturePreset::Balanced => Self::balanced(),
            FeaturePreset::VanillaClassic => Self::vanilla_classic(),
        }
    }

    /// 若与已知预设完全一致则返回对应预设名 / Match against known presets if exact.
    pub fn matching_preset(&self) -> Option<FeaturePreset> {
        if *self == Self::ultra_saver() {
            Some(FeaturePreset::UltraSaver)
        } else if *self == Self::balanced() {
            Some(FeaturePreset::Balanced)
        } else if *self == Self::vanilla_classic() {
            Some(FeaturePreset::VanillaClassic)
        } else {
            None
        }
    }

    /// 应用部分开关补丁 / Apply a partial feature patch.
    pub fn apply_patch(&mut self, patch: &HarnessFeaturesPatch) {
        if let Some(v) = patch.enable_browser { self.enable_browser = v; }
        if let Some(v) = patch.enable_chat_image_preview { self.enable_chat_image_preview = v; }
        if let Some(v) = patch.enable_turn_quota {
            self.enable_turn_quota = v;
        }
        if let Some(v) = patch.enable_prefetch {
            self.enable_prefetch = v;
        }
        if let Some(v) = patch.enable_subagents {
            self.enable_subagents = v;
        }
        if let Some(v) = patch.enable_mistake_notes { self.enable_mistake_notes = v; }
        if let Some(v) = patch.enable_rationale {
            self.enable_rationale = v;
        }
        if let Some(v) = patch.enable_rewind_squash {
            self.enable_rewind_squash = v;
        }
        if let Some(v) = patch.enable_thinking_tail_strip {
            self.enable_thinking_tail_strip = v;
        }
        if let Some(v) = patch.enable_silent_preflight {
            self.enable_silent_preflight = v;
        }
        if let Some(v) = patch.enable_skeletal_handoff {
            self.enable_skeletal_handoff = v;
        }
        if let Some(v) = patch.enable_claude_in_turn_handoff {
            self.enable_claude_in_turn_handoff = v;
        }
        if let Some(v) = patch.enable_inline_notes {
            self.enable_inline_notes = v;
        }
        if let Some(v) = patch.enable_anti_slump {
            self.enable_anti_slump = v;
        }
        if let Some(v) = patch.anti_slump_mode { self.anti_slump_mode=v; }
        if let Some(v) = patch.enable_bash_compress {
            self.enable_bash_compress = v;
        }
        if let Some(v) = patch.targeted_verify {
            self.targeted_verify = v;
        }
        if let Some(v) = patch.trace_bundling {
            self.trace_bundling = v;
        }
        if let Some(v) = patch.proof_carrying_patch {
            self.proof_carrying_patch = v;
        }
        if let Some(v) = patch.receipt_facts {
            self.receipt_facts = v;
        }
        if let Some(v) = patch.soft_gate {
            self.soft_gate = v;
        }
        if let Some(v) = patch.agy_resident {
            self.agy_resident = v;
        }
        if let Some(v) = patch.agy_gateway {
            self.agy_gateway = v;
        }
        if let Some(v) = patch.compact_edit_ack {
            self.compact_edit_ack = v;
        }
        if let Some(v) = patch.object_object_hint {
            self.object_object_hint = v;
        }
        if let Some(v) = patch.edit_by_string {
            self.edit_by_string = v;
        }
        if let Some(v) = patch.numbered_experience {
            self.numbered_experience = v;
        }
        if let Some(v) = patch.enable_tier2_preflight {
            self.enable_tier2_preflight = v;
        }
        if let Some(v) = patch.image_ttl_turns {
            self.image_ttl_turns = v;
        }
        if let Some(v) = patch.handoff_soft_remind_percent {
            self.handoff_soft_remind_percent = v;
        }
        if let Some(v) = patch.handoff_force_percent {
            self.handoff_force_percent = v;
        }
        if let Some(v) = patch.tool_surface_mode {
            self.tool_surface_mode = v;
        }
    }

    /// 机器级设置改动后让已有会话跟上：只动这次改过、且会话仍是旧值的项。
    /// 浏览器在建会话时固定，回合额度实时读机器级，两项都不跟随。
    /// Follow a saved machine-level change: only fields that changed, and only where the session still has the old value.
    pub fn follow_machine(&mut self, old: &Self, new: &Self) {
        let fields = |features: &Self| match serde_json::to_value(features) {
            Ok(Value::Object(map)) => map,
            _ => unreachable!("features serialize to an object"),
        };
        let (mut mine, old, new) = (fields(self), fields(old), fields(new));
        for key in old.keys().chain(new.keys()) {
            let fixed = matches!(key.as_str(), "enable_browser" | "enable_turn_quota");
            if fixed || old.get(key) == new.get(key) || mine.get(key) != old.get(key) {
                continue;
            }
            match new.get(key) {
                Some(value) => mine.insert(key.clone(), value.clone()),
                None => mine.remove(key),
            };
        }
        *self = serde_json::from_value(Value::Object(mine)).expect("merged features stay valid");
    }

    /// 是否显式配置了自定义上下文换窗阈值 / Whether user-configured handoff thresholds are active.
    pub fn has_custom_handoff_thresholds(&self) -> bool {
        self.handoff_soft_remind_percent.is_some() || self.handoff_force_percent.is_some()
    }

    /// 按用户配置的软提醒 / 强制换窗百分比解析安全的 `ContextThresholds`（始终满足 `0 < hint < urge < force < 1`）。
    /// Apply user-configured soft-remind and force handoff percentages onto `base` while preserving `0 < hint < urge < force < 1`.
    pub fn apply_handoff_thresholds(&self, base: ContextThresholds) -> ContextThresholds {
        if !self.has_custom_handoff_thresholds() {
            return base;
        }
        let base_urge = ((base.urge * 100.0).round() as u8)
            .clamp(MIN_HANDOFF_SOFT_REMIND_PERCENT, MAX_HANDOFF_SOFT_REMIND_PERCENT);
        let base_force = ((base.force * 100.0).round() as u8)
            .clamp(MIN_HANDOFF_FORCE_PERCENT, MAX_HANDOFF_FORCE_PERCENT);
        let mut urge_pct = self
            .handoff_soft_remind_percent
            .unwrap_or(base_urge)
            .clamp(MIN_HANDOFF_SOFT_REMIND_PERCENT, MAX_HANDOFF_SOFT_REMIND_PERCENT);
        let mut force_pct = self
            .handoff_force_percent
            .unwrap_or(base_force)
            .clamp(MIN_HANDOFF_FORCE_PERCENT, MAX_HANDOFF_FORCE_PERCENT);
        if urge_pct >= force_pct {
            match (self.handoff_soft_remind_percent, self.handoff_force_percent) {
                (Some(_), None) => {
                    force_pct = urge_pct
                        .saturating_add(10)
                        .min(MAX_HANDOFF_FORCE_PERCENT);
                    if urge_pct >= force_pct {
                        urge_pct = force_pct.saturating_sub(1).max(MIN_HANDOFF_SOFT_REMIND_PERCENT);
                    }
                }
                (None, Some(_)) => {
                    urge_pct = force_pct
                        .saturating_sub(10)
                        .max(MIN_HANDOFF_SOFT_REMIND_PERCENT);
                    if urge_pct >= force_pct {
                        urge_pct = force_pct.saturating_sub(1).max(MIN_HANDOFF_SOFT_REMIND_PERCENT);
                    }
                }
                _ => {
                    force_pct = urge_pct.saturating_add(1).min(MAX_HANDOFF_FORCE_PERCENT);
                    urge_pct = urge_pct.min(force_pct.saturating_sub(1));
                }
            }
        }
        let urge = (urge_pct as f32) / 100.0;
        let force = (force_pct as f32) / 100.0;
        let hint = base.hint.min((urge - 0.05).max(0.05));
        ContextThresholds { hint, urge, force }
    }

    /// 结合静态配置与用户特性设置解析生效的图片保留轮数 / Resolve effective image TTL turns.
    pub fn effective_image_ttl_turns(&self, config_ttl: u64) -> u64 {
        if self.image_ttl_turns != DEFAULT_IMAGE_TTL_TURNS {
            self.image_ttl_turns
        } else {
            config_ttl
        }
    }
}

impl Default for HarnessFeatures {
    fn default() -> Self {
        Self::ultra_saver()
    }
}

/// 特性开关部分补丁（对应 features.set / session.update）/ Partial feature flags patch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessFeaturesPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_browser: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_chat_image_preview: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_turn_quota: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_prefetch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_subagents: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_rationale: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_rewind_squash: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_thinking_tail_strip: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_silent_preflight: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_skeletal_handoff: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_claude_in_turn_handoff: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_mistake_notes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_inline_notes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_anti_slump: Option<bool>,
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub anti_slump_mode: Option<AntiSlumpMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_bash_compress: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_targeted_verify")]
    pub targeted_verify: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_trace_bundling")]
    pub trace_bundling: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_proof_carrying_patch")]
    pub proof_carrying_patch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_receipt_facts")]
    pub receipt_facts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_soft_gate")]
    pub soft_gate: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_agy_resident")]
    pub agy_resident: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_agy_gateway")]
    pub agy_gateway: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_compact_edit_ack")]
    pub compact_edit_ack: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_object_object_hint")]
    pub object_object_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_edit_by_string")]
    pub edit_by_string: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "enable_numbered_experience")]
    pub numbered_experience: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_tier2_preflight: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_ttl_turns: Option<u64>,
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_u8",
        skip_serializing_if = "Option::is_none"
    )]
    pub handoff_soft_remind_percent: Option<Option<u8>>,
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_u8",
        skip_serializing_if = "Option::is_none"
    )]
    pub handoff_force_percent: Option<Option<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_surface_mode: Option<ToolSurfaceMode>,
}

/// 默认图片保留轮数 / Default image retention turns on window transitions.
pub const DEFAULT_IMAGE_TTL_TURNS: u64 = 3;
/// 换窗软提醒百分比允许范围 / Allowed range for soft-remind handoff threshold percentage.
pub const MIN_HANDOFF_SOFT_REMIND_PERCENT: u8 = 10;
pub const MAX_HANDOFF_SOFT_REMIND_PERCENT: u8 = 95;
/// 强制换窗百分比允许范围 / Allowed range for force handoff threshold percentage.
pub const MIN_HANDOFF_FORCE_PERCENT: u8 = 15;
pub const MAX_HANDOFF_FORCE_PERCENT: u8 = 99;

pub fn default_image_ttl_turns() -> u64 {
    DEFAULT_IMAGE_TTL_TURNS
}

fn deserialize_nullable_u8<'de, D>(deserializer: D) -> Result<Option<Option<u8>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<u8>::deserialize(deserializer)?))
}

/// 换窗安全预留 Token 数 / Reserved token headroom for skeletal handoff execution.
pub const HANDOFF_RESERVE_TOKENS: u64 = 20_000;

/// 上下文换窗比例阈值（相对有效上限）/ Relative context handoff thresholds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextThresholds {
    /// 默认 0.50：Idle 边界提示“可以换窗” / Hint threshold (default 0.50).
    pub hint: f32,
    /// 默认 0.75：每个 Idle 边界提示并要求下一断点换窗 / Urge threshold (default 0.75).
    pub urge: f32,
    /// 默认 0.90：回合内要求补账的线；强制换窗只在达到上限时 / Final warning (default 0.90); forcing happens at the limit.
    pub force: f32,
}

impl Default for ContextThresholds {
    fn default() -> Self {
        Self {
            hint: 0.50,
            urge: 0.75,
            force: 0.90,
        }
    }
}

/// 上下文上限与换窗阈值配置（SPEC 3.1）/ Context limits and handoff ratios (SPEC 3.1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextLimits {
    /// 全局软上限 Token 数，默认 256_000 / Configured context ceiling (default 256_000).
    pub limit_tokens: u64,
    /// hint / urge / force 三级比例阈值 / Three-stage handoff thresholds.
    pub thresholds: ContextThresholds,
    /// 默认 0.25：闲置超过缓存 TTL 且用量超该比例时换窗 / Cache-expiry handoff ratio.
    pub cache_expiry_handoff_ratio: f32,
    /// 默认 None（关闭）：显式配置 (0, 1) 时启用 agy-bridge 微窗口重建 / Optional agy-bridge micro-window rebuild ratio (default None).
    pub agy_micro_window_ratio: Option<f32>,
}

impl Default for ContextLimits {
    fn default() -> Self {
        Self {
            limit_tokens: 256_000,
            thresholds: ContextThresholds::default(),
            cache_expiry_handoff_ratio: 0.25,
            agy_micro_window_ratio: None,
        }
    }
}

/// ContextLimits 校验错误 / Validation error for ContextLimits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("invalid context limits: {reason}")]
pub struct ContextLimitsError {
    pub reason: String,
}

impl ContextLimits {
    /// 校验阈值与比例合法性：要求 0 < hint < urge < force < 1 且各比例在 (0, 1)。
    /// Validate thresholds (0 < hint < urge < force < 1) and ratios in (0, 1).
    pub fn validate(&self) -> Result<(), ContextLimitsError> {
        if self.limit_tokens == 0 {
            return Err(ContextLimitsError {
                reason: "limit_tokens must be greater than 0".into(),
            });
        }

        let ContextThresholds { hint, urge, force } = self.thresholds;
        if !(hint.is_finite() && urge.is_finite() && force.is_finite()) {
            return Err(ContextLimitsError {
                reason: "thresholds must be finite floats".into(),
            });
        }
        if !(0.0 < hint && hint < urge && urge < force && force < 1.0) {
            return Err(ContextLimitsError {
                reason: "thresholds must satisfy 0 < hint < urge < force < 1".into(),
            });
        }

        let r1 = self.cache_expiry_handoff_ratio;
        if !r1.is_finite() || !(0.0 < r1 && r1 < 1.0) {
            return Err(ContextLimitsError {
                reason: "cache_expiry_handoff_ratio must be in (0, 1)".into(),
            });
        }

        if let Some(r2) = self.agy_micro_window_ratio {
            if !r2.is_finite() || !(0.0 < r2 && r2 < 1.0) {
                return Err(ContextLimitsError {
                    reason: "agy_micro_window_ratio must be in (0, 1)".into(),
                });
            }
        }

        Ok(())
    }

    /// 计算模型有效上下文上限：min(limit_tokens, model_window - max_output_reserve - 20_000)。
    /// Compute effective limit using saturating subtraction to prevent underflow.
    pub fn effective_limit(&self, model_window: u64, max_output_reserve: u64) -> u64 {
        let window_budget = model_window
            .saturating_sub(max_output_reserve)
            .saturating_sub(HANDOFF_RESERVE_TOKENS);
        self.limit_tokens.min(window_budget)
    }
}

pub fn effort_tool_schema() -> Value {
    json!({
        "name": "effort",
        "description": "Adjust the model tier, explicit model alias, or processing intensity for the next request, current turn, or pinned baseline.",
        "parameters": {
            "type": "object",
            "properties": {
                "tier": {
                    "type": "string",
                    "enum": ["low", "med", "high", "xhigh"]
                },
                "model": {
                    "type": "string"
                },
                "thinking": {
                    "type": "string",
                    "enum": ["off", "low", "medium", "high", "xhigh", "max"]
                },
                "duration": {
                    "type": "string",
                    "enum": ["once", "turn", "pinned"]
                },
                "reason": {
                    "type": "string"
                }
            },
            "required": ["reason"],
            "additionalProperties": false
        }
    })
}

/// Feature-aware schema: validation remains authoritative for non-whitespace length.
pub fn tool_surface_for_features(features: &HarnessFeatures) -> Value {
    let mut surface = tool_surface(features.tool_surface_mode);
    if !features.enable_subagents {
        surface["tools"].as_array_mut().unwrap().retain(|t| t["name"] != "subagent");
    }
    if features.enable_browser && features.tool_surface_mode == ToolSurfaceMode::ClassicTools {
        surface["tools"].as_array_mut().unwrap().push(crate::browser::tool_schema());
    }
    if features.targeted_verify && features.tool_surface_mode == ToolSurfaceMode::ClassicTools {
        surface["tools"].as_array_mut().unwrap().push(verify_targets_tool_schema());
    }
    if features.proof_carrying_patch && features.tool_surface_mode == ToolSurfaceMode::ClassicTools {
        surface["tools"].as_array_mut().unwrap().push(patch_proof_tool_schema());
    }
    surface["tools"].as_array_mut().unwrap().push(report_tool_schema());
    let notes = run_code_feature_notes(features);
    if !notes.is_empty() {
        if let Some(rc) = surface["tools"]
            .as_array_mut()
            .and_then(|arr| arr.iter_mut().find(|t| t["name"] == "run_code"))
        {
            let base = rc["description"].as_str().unwrap_or_default().to_owned();
            rc["description"] = json!(format!("{base}{notes}"));
        }
    }
    for tool in surface["tools"].as_array_mut().expect("tool list") {
        apply_rationale_schema(tool);
    }
    surface
}

/// 开关打开时追加到 run_code 说明末尾的字段与 helper 说明；全关时返回空串，说明逐字节不变。
/// 这些字段只挂在脚本拿到的返回对象上，不写进说明模型就不会去读（p13 实测 0 次使用）。
/// Notes appended to the run_code description for enabled extras; empty (byte-identical) when all are off.
pub fn run_code_feature_notes(features: &HarnessFeatures) -> String {
    let mut lines: Vec<&str> = Vec::new();
    if features.trace_bundling {
        lines.push("- When a failed h.bash prints a stack trace, the result carries trace_bundle {frames, folded_external_frames, truncated, evidence_ref}: workspace source snippets around each frame, so you need not re-read those files.");
    }
    if features.receipt_facts {
        lines.push("- h.bash results carry receipt_facts {file_changes, verified_coverage, unknowns, ...}: objective facts about what the command changed and verified; print and cite them instead of re-checking.");
    }
    if features.targeted_verify {
        lines.push("- h.verify_targets(['tests/test_x.py::test_y', ...], timeout_ms?) or h.verify_targets({targets, cwd?, timeout_ms?, baseline_failures?, require_exact?}) runs targeted pytest. Set require_exact:true for exact node IDs that must each explicitly pass; skipped/missing/incomplete results are not passes. A targeted pass is not a full-suite pass.");
    }
    if features.proof_carrying_patch {
        lines.push("- Before creating a proof, run h.verify_targets({targets, require_exact:true, proof_paths:[changed source/config paths]}); the host also binds test files and workspace ancestor pytest configuration. h.patch_proof({paths, receipt_id?, diff_summary?}) uses the bound receipt (default: latest in this gateway). h.patch_proof({action:'verify', patch_id}) rechecks all bound bytes. No inline proofs or full-suite claim.");
    }
    if features.edit_by_string {
        lines.push("- h.edit(path, [{old, new}]) also works: old must occur exactly once in the file and is replaced by new; no line numbers or expected_rev needed (the host reads the current revision). Line-number hunks still work and can be mixed in the same call.");
    }
    if lines.is_empty() {
        return String::new();
    }
    format!("\n\nEnabled extras:\n{}", lines.join("\n"))
}

pub fn apply_rationale_schema(tool: &mut Value) {
    if matches!(tool["name"].as_str(), Some("effort" | "report" | "report_blocker" | "report_safety_block")) { return; }
    let params = &mut tool["parameters"];
    params["properties"]["rationale"] = json!({
        "type": "string",
        "description": "Purpose of this operation."
    });
    if let Some(required) = params.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|field| field != "rationale");
    }
}

/// Allowed host helpers (and direct tools) for a readonly session. This does not
/// authorize the outer run_code call; each helper is checked independently.
pub fn readonly_tool_allowed(name: &str, allow_session_logs: bool) -> bool {
    matches!(name, "read" | "grep" | "glob" | "evidence_slice")
        || (allow_session_logs && name == "session_logs")
}

/// Bridge surface is always classic + run_code, without actor-only effort/history.
/// Also used by native readonly subagents, which enforce the same helper policy.
pub fn bridge_tool_definitions(
    readonly: bool,
    browser_enabled: bool,
    disable_subagent: bool,
    allow_session_logs: bool,
) -> Vec<Value> {
    let mut surface = tool_surface(ToolSurfaceMode::ClassicTools);
    let mut tools = std::mem::take(surface["tools"].as_array_mut().expect("tool list"));
    tools.retain(|tool| {
        let name = tool["name"].as_str().expect("tool name");
        if readonly {
            matches!(name, "report_blocker" | "report_safety_block") || readonly_tool_allowed(name, allow_session_logs)
        } else {
            !matches!(name, "effort" | "history") && !(name == "subagent" && disable_subagent)
        }
    });
    if browser_enabled && !readonly {
        tools.push(crate::browser::tool_schema());
    }
    if allow_session_logs {
        tools.push(session_logs_tool_schema());
    }
    let mut run_code = run_code_tool_schema();
    if readonly {
        let logs = if allow_session_logs { ", and h.session_logs({limit?, only_errors?, keyword?})" } else { "" };
        run_code["description"] = json!(format!(
            "Run an async JavaScript body in a readonly sandbox. Only h.read(path, {{start?, end?, outline_only?, force?}}) (force: true returns a long file whole), h.read_many(['file', {{path,start?,end?,outline_only?}}]) for ordered parallel workspace text reads (64 files, 8 MiB source and 1 MiB response total), h.grep(regex, {{path?, glob?, context_lines?, max_matches?}}), h.glob(pattern, {{path?, max_files?}}), h.evidence_slice({{ref?, handle?, anchor?, offset?, limit?}}){logs} are allowed. Always await h.* helpers. All other helpers are denied. Only console.log lines and the return value are returned."
        ));
        run_code["parameters"]["properties"].as_object_mut().unwrap().remove("squash_transaction");
    }
    tools.push(run_code);
    if !readonly {
        tools.push(report_tool_schema());
    }
    for tool in &mut tools {
        apply_rationale_schema(tool);
    }
    tools
}

// Keep the shared examples executable and the host-specific suffix static:
// no runtime string replacement or per-request platform probing.
macro_rules! command_help {
    ($host:literal) => {
        pub const RUN_CODE_HOST_NOTE: &str = $host;
        pub const RUN_CODE_DESCRIPTION: &str = concat!(include_str!("run_code_desc.md"), "\n", $host);
    };
}

#[cfg(windows)]
command_help!("Host: Windows. Default shell: cmd.exe; shell:'power_shell' for PowerShell. Do not assume Unix tools. With persistent storage, h.daemon_start accepts persist:true to survive shutdown until stopped or expired (1h).");
#[cfg(target_os = "linux")]
command_help!("Host: Linux. Default shell: Bash. For verification pipelines use {pipefail:true} with the default shell to retain failures before tail; leave it off for intentional early closes (head). Only for explicitly requested foreground services, persist:true with a stored session and GNU /usr/bin/timeout survives shutdown up to 1h; use h.daemon_stop(id).");
#[cfg(not(any(windows, target_os = "linux")))]
command_help!("Host: Unix. Default shell: Bash. For verification pipelines use {pipefail:true} with the default shell to retain failures before tail; leave it off for intentional early closes (head). Daemons are session-only: omit persist.");

pub fn subagent_tool_schema() -> Value {
    json!({
        "name": "subagent",
        "description": "Dispatch isolated or parallel work, resume a child in this session, or inspect children with action: list. Dispatch and resume require a non-empty task (or legacy brief) with the goal and acceptance criteria. Background dispatch (default) immediately reports name, child_id and task_summary. Results will arrive after you end this turn. If you have no other work, end the turn immediately; do not sleep or poll. For results within this turn use action: wait or run_code h.subagent_wait({names, mode, timeout_ms}). Do not write the same files in parallel. Use background: false only when your next step requires the result. Prefer resume by name or ID to reuse history and inherit model/tier/permissions; task becomes the follow-up message. Do simple local lookups or edits yourself.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string","enum": ["list","wait"],"description": "Omit to dispatch or resume. list returns children with status and reports; wait returns selected children when any/all finish or timeout_ms expires (default 30000), without stopping them. Both acknowledge returned reports."},
                "names": {"type": "array","items": {"type": "string"},"description": "Child names or IDs to wait for. Omit for running children and unread results."},
                "mode": {"type": "string","enum": ["any","all"],"default": "any"},
                "name": { "type": "string", "description": "Optional short name for a new child. Defaults to a short name from the first task sentence; duplicates receive a suffix." },
                "task": { "type": "string", "description": "Non-empty task prompt or follow-up message. Required unless action is list or wait." },
                "brief": { "type": "string", "description": "Legacy alias for task." },
                "background": { "type": "boolean", "default": true },
                "resume": {
                    "type": "string",
                    "description": "Existing child name or ID from this parent session. Unknown, cross-parent, or still-running children are rejected."
                },
                "context": {
                    "type": "string",
                    "enum": ["fork", "fresh"],
                    "default": "fork",
                    "description": "fork (default) inherits parent system layers, tools, and post-seal ledger notes for prefix cache reuse; fresh uses a minimal stateless system prompt."
                },
                "perspective": {
                    "type": "string",
                    "enum": ["correctness", "boundary_concurrency", "security", "regression", "user_flow", "simplification", "doc_consistency", "adversarial"],
                    "description": "Review lens. Appends that lens's review instructions to the end of the task and defaults context to fresh. Keep the task text identical across lenses so reviewers share a cached prefix."
                },
                "preset": { "type": "string" },
                "tier": {
                    "type": "string",
                    "enum": ["low", "med", "high", "xhigh"]
                },
                "model": {
                    "type": "string",
                    "description": "For context=fresh, prefer provider/model. A bare model uses the tier provider if supported, otherwise it must match exactly one available provider."
                },
                "thinking": {
                    "type": "string",
                    "enum": ["off", "low", "medium", "high", "xhigh", "max"]
                },
                "files": {
                    "type": "array",
                    "items": { "type": "string" }
                },
                "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 3600000 },
                "allow_write": { "type": "boolean", "description": "Permission requests still follow the parent session policy." }
            },
            "additionalProperties": false
        }
    })
}

pub fn report_tool_schema() -> Value {
    json!({
        "name": "report",
        "description": "Emit a brief 1-2 sentence progress update (what was completed or found, and what comes next). Write it in the user's language; when unsure (e.g. as a subagent), use Simplified Chinese. Always call concurrently alongside other tool calls—never spend a turn on report alone. Report roughly every few steps on multi-step work, never every step (tool rationale already conveys per-step intent); skip for one- or two-step tasks. When there is a visible result (screenshot, rendered page, chart, generated image), attach the image files via images so the user sees the latest state.",
        "parameters": {
            "type": "object",
            "properties": {
                "text": {
                    "type": "string",
                    "description": "1-2 sentences summarizing what was completed/found and what comes next."
                },
                "images": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional image files inside the session workspace (png/jpg/webp/gif, each up to 20 MiB) showing the current visible result. They are copied when reported, so later edits to the files do not change what the user sees."
                }
            },
            "required": ["text"],
            "additionalProperties": false
        }
    })
}

pub fn run_code_tool_schema() -> Value {
    json!({
        "name": "run_code",
        "description": RUN_CODE_DESCRIPTION.trim_end(),
        "parameters": {
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "Async JavaScript body using await h.* host primitives."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1000,
                    "maximum": 600000,
                    "description": "Hard whole-program watchdog in milliseconds (default 30000). This terminates execution; it is not a foreground wait budget. Where advertised, use foreground_wait_ms to return early without stopping execution."
                },
                "maxChars": {
                    "type": "integer",
                    "minimum": 1000,
                    "maximum": 50000,
                    "description": "Output cap in chars (default 8000)."
                },
                "rationale": {
                    "type": "string",
                    "description": "Operation note: purpose of this step, approaches not being used, and expected result. At least 15 non-whitespace characters when enabled."
                },
                "squash_transaction": {
                    "type": "boolean",
                    "description": "Explicitly request transaction rewind-squash at Idle boundary."
                }
            },
            "required": ["code"],
            "additionalProperties": false
        }
    })
}

fn glob_tool_schema() -> Value {
    json!({
        "name": "glob",
        "description": "Find workspace files matching a glob pattern.",
        "parameters": {
            "type": "object",
            "properties": {
                "pattern": { "type": "string" },
                "path": { "type": "string" },
                "max_files": { "type": "integer", "minimum": 1 }
            },
            "required": ["pattern"],
            "additionalProperties": false
        }
    })
}

fn verify_targets_tool_schema() -> Value {
    json!({
        "name": "verify_targets",
        "description": "Run controlled targeted pytest verification on specific test selectors after a write batch. Returns subset results (scope='targeted') and baseline comparison without claiming full-suite 0 regression.",
        "parameters": {
            "type": "object",
            "properties": {
                "targets": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 1,
                    "description": "Pytest node IDs or file/test selectors to execute."
                },
                "require_exact": {
                    "type": "boolean",
                    "description": "Opt in: use up to 64 distinct exact pytest node IDs. All must explicitly pass in a complete report; skipped, missing or incomplete results do not pass."
                },
                "proof_paths": {
                    "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 64,
                    "description": "With require_exact:true, bind these workspace-relative source/config files and the selected test files at verification time. Returns a session receipt ID."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 600000,
                    "description": "Execution timeout in milliseconds (default 30000)."
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional working directory relative to workspace root."
                },
                "baseline_failures": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional known baseline failing test IDs for comparison."
                }
            },
            "required": ["targets"],
            "additionalProperties": false
        }
    })
}

fn patch_proof_tool_schema() -> Value {
    json!({
        "name": "patch_proof",
        "description": "Create or verify a patch proof from an exact, revision-bound pytest receipt issued by the current session.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "verify"],
                    "description": "Whether to create a new proof or verify an existing proof against current file versions."
                },
                "paths": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Covered workspace-relative files (required for create). All files bound at verification remain in scope."
                },
                "diff_summary": {
                    "type": "string",
                    "description": "Optional summary of changes covered by this proof."
                },
                "receipt_id": {
                    "type": "string",
                    "description": "Opaque revision.receipt_id from verify_targets (create only; defaults to the latest gateway result)."
                },
                "patch_id": {
                    "type": "string",
                    "description": "Proof ID to verify against current workspace files (for action='verify')."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        }
    })
}

fn session_logs_tool_schema() -> Value {
    json!({
        "name": "session_logs",
        "description": "Read recent tool outputs, errors, and runtime logs from the current session.",
        "parameters": {
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "minimum": 1, "maximum": 50 },
                "only_errors": { "type": "boolean" },
                "keyword": { "type": "string" }
            },
            "additionalProperties": false
        }
    })
}

fn report_safety_block_tool_schema() -> Value {
    json!({
        "name": "report_safety_block",
        "description": "Call only after a safety-classifier block notice, when you judge the blocked action really should not be done: state why and end the turn. If the block was a false positive, do not call this; just continue the original work.",
        "parameters": {
            "type": "object",
            "properties": {
                "reason": { "type": "string", "description": "Why the blocked action should not be done." }
            },
            "required": ["reason"],
            "additionalProperties": false
        }
    })
}

fn report_blocker_tool_schema() -> Value {
    json!({
        "name": "report_blocker",
        "description": "Report a blocker and end the turn for human help. Try another approach first; use only when repeated errors, missing input, or a broken environment cannot be resolved on your own.",
        "parameters": {
            "type": "object",
            "properties": {
                "summary": { "type": "string", "description": "What is blocking you and what you already tried." },
                "kind": { "type": "string", "enum": ["missing_input", "broken_tool", "environment", "other"] }
            },
            "required": ["summary"],
            "additionalProperties": false
        }
    })
}

/// 根据工具面模式生成顶层工具清单 Schema（SPEC 5.1）。
/// Build the top-level tool surface schema for the selected ToolSurfaceMode (SPEC 5.1).
pub fn tool_surface(mode: ToolSurfaceMode) -> Value {
    match mode {
        ToolSurfaceMode::Compact2 => json!({
            "mode": "compact_2",
            "tools": [
                run_code_tool_schema(),
                effort_tool_schema(),
                subagent_tool_schema(),
                report_blocker_tool_schema(),
                report_safety_block_tool_schema()
            ]
        }),
        ToolSurfaceMode::ClassicTools => json!({
            "mode": "classic_tools",
            "tools": [
                {
                    "name": "read",
                    "description": "Read file lines or symbol outline with BLAKE3 short revision.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "start": { "type": "integer", "minimum": 1 },
                            "end": { "type": "integer", "minimum": 1 },
                            "outline_only": { "type": "boolean" }
                        },
                        "required": ["path"],
                        "additionalProperties": false
                    }
                },
                {
                    "name": "edit",
                    "description": "Apply line-anchored edits guarded by expected_rev (BLAKE3[0..8]).",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "edits": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "start": { "type": "integer", "minimum": 1 },
                                        "end": { "type": "integer", "minimum": 1 },
                                        "old_anchor": { "type": "string" },
                                        "new_text": { "type": "string" }
                                    },
                                    "required": ["start", "end", "old_anchor", "new_text"],
                                    "additionalProperties": false
                                }
                            },
                            "expected_rev": { "type": "string" }
                        },
                        "required": ["path", "edits", "expected_rev"],
                        "additionalProperties": false
                    }
                },
                {
                    "name": "write",
                    "description": "Write file contents with optional expected_rev CAS guard.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "content": { "type": "string" },
                            "expected_rev": { "type": "string" },
                            "force": { "type": "boolean" }
                        },
                        "required": ["path", "content"],
                        "additionalProperties": false
                    }
                },
                {
                    "name": "grep",
                    "description": "Search workspace files with regex pattern and optional glob filter.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "pattern": { "type": "string" },
                            "path": { "type": "string" },
                            "glob": { "type": "string" },
                            "context_lines": { "type": "integer", "minimum": 0 },
                            "max_matches": { "type": "integer", "minimum": 1 }
                        },
                        "required": ["pattern"],
                        "additionalProperties": false
                    }
                },
                {
                    "name": "bash",
                    "description": "Execute a shell command in the workspace.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "cmd": { "type": "string" },
                            "cwd": { "type": "string" },
                            "timeout_ms": { "type": "integer", "minimum": 1 }
                        },
                        "required": ["cmd"],
                        "additionalProperties": false
                    }
                },
                subagent_tool_schema(),
                glob_tool_schema(),
                effort_tool_schema(),
                {
                    "name": "history",
                    "description": "Query session event history by sequence range or keyword.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "seq": { "type": "integer", "minimum": 0 },
                            "from_seq": { "type": "integer", "minimum": 0 },
                            "to_seq": { "type": "integer", "minimum": 0 },
                            "keyword": { "type": "string" }
                        },
                        "additionalProperties": false
                    }
                },
                report_blocker_tool_schema(),
                report_safety_block_tool_schema()
            ]
        }),
    }
}

#[cfg(test)]
mod patch_completeness_tests {
    use super::*;

    /// 每个布尔开关都必须能被补丁翻转：字段名从源码的 struct 定义解析，新增开关漏写 apply_patch 时这里失败。
    /// Every bool switch must be flippable via patch; field names are parsed from the struct source.
    #[test]
    fn every_bool_field_is_applied_by_patch() {
        let src = include_str!("features.rs");
        let start = src.find("pub struct HarnessFeatures {").expect("struct");
        let body = &src[start..start + src[start..].find("\n}").expect("struct end")];
        let names: Vec<&str> = body
            .lines()
            .filter_map(|l| l.trim().strip_prefix("pub "))
            .filter_map(|l| l.strip_suffix(": bool,"))
            .collect();
        assert!(names.len() >= 15, "parsed too few bool fields: {names:?}");
        for base in [HarnessFeatures::vanilla_classic(), HarnessFeatures::ultra_saver()] {
            let before = serde_json::to_value(&base).unwrap();
            for name in &names {
                let cur = before.get(*name).and_then(|v| v.as_bool()).unwrap_or(false);
                let patch: HarnessFeaturesPatch =
                    serde_json::from_value(serde_json::json!({ *name: !cur })).unwrap();
                let mut f = base.clone();
                f.apply_patch(&patch);
                let after = serde_json::to_value(&f).unwrap();
                let now = after.get(*name).and_then(|v| v.as_bool()).unwrap_or(false);
                assert_eq!(now, !cur, "patch field {name} is not applied by apply_patch");
            }
        }
    }
    #[test]
    fn run_code_feature_notes_off_is_byte_identical_and_on_documents_fields() {
        for f in [HarnessFeatures::default(), HarnessFeatures::ultra_saver(), HarnessFeatures::balanced(), HarnessFeatures::vanilla_classic()] {
            assert_eq!(run_code_feature_notes(&f), "");
        }
        let base = HarnessFeatures::ultra_saver();
        let desc = |f: &HarnessFeatures| tool_surface_for_features(f)["tools"].as_array().unwrap().iter()
            .find(|t| t["name"] == "run_code").map(|t| t["description"].as_str().unwrap().to_owned());
        let off = desc(&base).expect("run_code present");
        assert_eq!(off, RUN_CODE_DESCRIPTION.trim_end());
        assert_eq!(off.contains("cmd.exe"), cfg!(windows));
        assert_eq!(off.contains("persist:true"), cfg!(any(windows, target_os = "linux")));
        assert_eq!(off.contains("GNU /usr/bin/timeout"), cfg!(target_os = "linux"));
        assert_eq!(off.contains("pipefail:true"), !cfg!(windows));
        assert!(off.contains("30% of the remaining context"));
        assert!(RUN_CODE_DESCRIPTION.contains("accept only workspace paths") && RUN_CODE_DESCRIPTION.contains("./.tmp/"));
        let cases: [(fn(&mut HarnessFeatures), &str); 5] = [
            (|f| f.edit_by_string = true, "h.edit(path, [{old, new}])"),
            (|f| f.trace_bundling = true, "trace_bundle"),
            (|f| f.receipt_facts = true, "receipt_facts"),
            (|f| f.targeted_verify = true, "h.verify_targets("),
            (|f| f.proof_carrying_patch = true, "h.patch_proof("),
        ];
        for (set, needle) in cases {
            let mut f = base.clone();
            set(&mut f);
            let on = desc(&f).unwrap();
            assert!(on.starts_with(&off) && on.contains(needle), "{needle} missing");
        }
    }

    #[test]
    fn removed_features_are_ignored_in_settings_and_patches() {
        let obsolete = json!({
            "delta_read": true,
            "run_code_desc_v2": true,
            "failed_bash_fold": true,
            "compact_grep_view": true,
            "pytest_summary": true,
        });
        let baseline = HarnessFeatures::default();
        let mut settings = serde_json::to_value(&baseline).unwrap();
        settings.as_object_mut().unwrap().extend(obsolete.as_object().unwrap().clone());
        let loaded: HarnessFeatures = serde_json::from_value(settings).unwrap();
        assert_eq!(loaded, baseline);

        let mut patch = obsolete;
        patch["enable_prefetch"] = json!(!baseline.enable_prefetch);
        let loaded: HarnessFeaturesPatch = serde_json::from_value(patch).unwrap();
        assert_eq!(serde_json::to_value(loaded).unwrap(), json!({
            "enable_prefetch": !baseline.enable_prefetch,
        }));
    }

    #[test]
    fn output_features_default_off_and_allow_explicit_toggle() {
        let default = HarnessFeatures::default();
        let mut legacy = serde_json::to_value(default).unwrap();
        legacy.as_object_mut().unwrap().remove("compact_edit_ack");
        legacy.as_object_mut().unwrap().remove("object_object_hint");
        let mut features: HarnessFeatures = serde_json::from_value(legacy).unwrap();
        assert!(!features.compact_edit_ack && !features.object_object_hint);
        let patch: HarnessFeaturesPatch = serde_json::from_value(json!({
            "enable_compact_edit_ack": true, "enable_object_object_hint": true,
        })).unwrap();
        features.apply_patch(&patch);
        assert!(features.compact_edit_ack && features.object_object_hint);
        assert_eq!(serde_json::from_value::<HarnessFeatures>(serde_json::to_value(&features).unwrap()).unwrap(), features);
        let vanilla = HarnessFeatures::vanilla_classic();
        assert!(!vanilla.compact_edit_ack && !vanilla.object_object_hint);
    }

    #[test]
    fn patch_and_presets_handle_agy_resident_default_true() {
        assert!(HarnessFeatures::default().agy_resident);
        assert!(HarnessFeatures::ultra_saver().agy_resident);
        assert!(HarnessFeatures::balanced().agy_resident);
        assert!(!HarnessFeatures::vanilla_classic().agy_resident);
        let patch: HarnessFeaturesPatch = serde_json::from_value(serde_json::json!({"agy_resident": false})).unwrap();
        let mut f = HarnessFeatures::default();
        f.apply_patch(&patch);
        assert!(!f.agy_resident);
        // 显式关闭必须能序列化并读回为关闭 / An explicit off must round-trip.
        let back: HarnessFeatures = serde_json::from_value(serde_json::to_value(&f).unwrap()).unwrap();
        assert!(!back.agy_resident);
        let alias: HarnessFeaturesPatch = serde_json::from_value(serde_json::json!({"enable_agy_resident": true})).unwrap();
        assert_eq!(alias.agy_resident, Some(true));
    }

    #[test]
    fn patch_and_presets_handle_agy_gateway_default_false_and_backward_compat() {
        assert!(!HarnessFeatures::default().agy_gateway);
        assert!(!HarnessFeatures::ultra_saver().agy_gateway);
        assert!(!HarnessFeatures::balanced().agy_gateway);
        assert!(!HarnessFeatures::vanilla_classic().agy_gateway);

        // skip_serializing_if omits agy_gateway when false, preserving preset JSON compat
        let default_json = serde_json::to_value(HarnessFeatures::default()).unwrap();
        assert!(default_json.get("agy_gateway").is_none());
        let roundtrip: HarnessFeatures = serde_json::from_value(default_json.clone()).unwrap();
        assert!(!roundtrip.agy_gateway);

        // alias enable_agy_gateway works on both full struct and patch
        let mut aliased_json = default_json;
        aliased_json["enable_agy_gateway"] = serde_json::json!(true);
        let from_alias: HarnessFeatures = serde_json::from_value(aliased_json).unwrap();
        assert!(from_alias.agy_gateway);

        let patch: HarnessFeaturesPatch = serde_json::from_value(serde_json::json!({"agy_gateway": true})).unwrap();
        let mut f = HarnessFeatures::default();
        f.apply_patch(&patch);
        assert!(f.agy_gateway);
        let serialized_true = serde_json::to_value(&f).unwrap();
        assert_eq!(serialized_true.get("agy_gateway"), Some(&serde_json::json!(true)));

        let alias_patch: HarnessFeaturesPatch = serde_json::from_value(serde_json::json!({"enable_agy_gateway": true})).unwrap();
        assert_eq!(alias_patch.agy_gateway, Some(true));
    }
}

pub fn default_chat_image_preview() -> bool {
    true
}

#[cfg(test)]
mod report_surface_tests {
    use super::*;

    #[test]
    fn main_and_child_surfaces_expose_report_with_optional_images() {
        for mode in [ToolSurfaceMode::ClassicTools, ToolSurfaceMode::Compact2] {
            let mut f = HarnessFeatures::ultra_saver();
            f.tool_surface_mode = mode;
            let surface = tool_surface_for_features(&f);
            let report = surface["tools"].as_array().unwrap().iter().find(|t| t["name"] == "report").expect("main surface has report");
            assert_eq!(report["parameters"]["properties"]["images"]["type"], "array");
            assert_eq!(report["parameters"]["required"], json!(["text"]));
            let desc = report["description"].as_str().unwrap();
            assert!(desc.contains("images") && !desc.contains("at most") && !desc.contains("最多"), "{desc}");
            assert!(desc.contains("user's language") && desc.contains("Simplified Chinese"), "{desc}");
        }
        // 只读桥接面（预取、自动诊断）保持精简，不含 report / Readonly bridge surfaces (prefetch, diagnostics) stay lean.
        assert!(bridge_tool_definitions(false, false, true, true).iter().any(|t| t["name"] == "report"));
        assert!(!bridge_tool_definitions(true, false, true, true).iter().any(|t| t["name"] == "report"));
    }
}

#[cfg(test)]
mod enable_subagents_tests {
    use super::*;

    fn names(f: &HarnessFeatures) -> Vec<String> {
        tool_surface_for_features(f)["tools"].as_array().unwrap().iter()
            .map(|t| t["name"].as_str().unwrap().to_owned()).collect()
    }

    #[test]
    fn disabled_subagents_removes_the_tool_in_every_surface_mode() {
        assert!(HarnessFeatures::default().enable_subagents);
        for mode in [ToolSurfaceMode::ClassicTools, ToolSurfaceMode::Compact2] {
            let mut f = HarnessFeatures::ultra_saver();
            f.tool_surface_mode = mode;
            assert!(names(&f).contains(&"subagent".to_owned()), "{mode:?} enabled");
            f.apply_patch(&serde_json::from_value(json!({"enable_subagents": false})).unwrap());
            assert!(!f.enable_subagents);
            assert!(!names(&f).contains(&"subagent".to_owned()), "{mode:?} disabled");
            assert!(names(&f).contains(&"report".to_owned()));
        }
    }

    #[test]
    fn legacy_json_without_the_field_keeps_subagents_enabled() {
        let mut v = serde_json::to_value(HarnessFeatures::ultra_saver()).unwrap();
        v.as_object_mut().unwrap().remove("enable_subagents");
        assert!(serde_json::from_value::<HarnessFeatures>(v).unwrap().enable_subagents);
    }

    #[test]
    fn configurable_handoff_thresholds_image_ttl_and_tier2_defaults_and_patches() {
        let base = HarnessFeatures::default();
        assert!(!base.enable_tier2_preflight);
        assert_eq!(base.image_ttl_turns, DEFAULT_IMAGE_TTL_TURNS);
        assert_eq!(base.handoff_soft_remind_percent, None);
        assert_eq!(base.handoff_force_percent, None);

        // Legacy JSON missing all 4 fields deserializes with exact defaults.
        let mut legacy = serde_json::to_value(&base).unwrap();
        for key in [
            "enable_tier2_preflight",
            "image_ttl_turns",
            "handoff_soft_remind_percent",
            "handoff_force_percent",
        ] {
            legacy.as_object_mut().unwrap().remove(key);
        }
        let restored: HarnessFeatures = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored, base);

        // Patching sets explicit values, and explicit null resets optional overrides to None.
        let mut f = base.clone();
        let set_patch: HarnessFeaturesPatch = serde_json::from_value(json!({
            "enable_tier2_preflight": true,
            "image_ttl_turns": 6,
            "handoff_soft_remind_percent": 70,
            "handoff_force_percent": 85
        }))
        .unwrap();
        f.apply_patch(&set_patch);
        assert!(f.enable_tier2_preflight);
        assert_eq!(f.image_ttl_turns, 6);
        assert_eq!(f.handoff_soft_remind_percent, Some(70));
        assert_eq!(f.handoff_force_percent, Some(85));
        let resolved = f.apply_handoff_thresholds(ContextThresholds::default());
        assert_eq!(resolved.urge, 0.70);
        assert_eq!(resolved.force, 0.85);
        assert!(resolved.hint < resolved.urge && resolved.urge < resolved.force);

        // Omitting fields leaves them untouched; explicit null resets to auto default.
        let partial: HarnessFeaturesPatch = serde_json::from_value(json!({
            "handoff_soft_remind_percent": null
        }))
        .unwrap();
        f.apply_patch(&partial);
        assert_eq!(f.handoff_soft_remind_percent, None);
        assert_eq!(f.handoff_force_percent, Some(85));

        // Inverted percentages are safely normalized so 0 < hint < urge < force < 1 always holds.
        let mut inverted = base.clone();
        inverted.handoff_soft_remind_percent = Some(92);
        inverted.handoff_force_percent = Some(80);
        let safe = inverted.apply_handoff_thresholds(ContextThresholds::default());
        assert!(0.0 < safe.hint && safe.hint < safe.urge && safe.urge < safe.force && safe.force < 1.0);
    }
}
