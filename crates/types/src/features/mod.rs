//! The settings a session runs with, and their presets.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use self::limits::{
    ContextLimits, ContextLimitsError, ContextThresholds, HANDOFF_RESERVE_TOKENS, MAX_HANDOFF_FORCE_PERCENT,
    MAX_HANDOFF_SOFT_REMIND_PERCENT, MIN_HANDOFF_FORCE_PERCENT, MIN_HANDOFF_SOFT_REMIND_PERCENT,
};
pub use self::patch::HarnessFeaturesPatch;
// The server, the providers and the tools still use these by their old path.
pub use crate::tool_schema::{
    apply_rationale_schema, bridge_tool_definitions, effort_tool_schema, readonly_tool_allowed, run_code_feature_notes,
    run_code_tool_schema, subagent_tool_schema, tool_surface, tool_surface_for_features, RUN_CODE_DESCRIPTION,
    RUN_CODE_HOST_NOTE,
};

mod limits;
mod patch;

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
#[serde(rename_all = "snake_case")]
pub enum AntiSlumpMode {
    #[default]
    Subagent,
    Borrow,
}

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

/// 默认图片保留轮数 / Default image retention turns on window transitions.
pub const DEFAULT_IMAGE_TTL_TURNS: u64 = 3;
pub fn default_image_ttl_turns() -> u64 {
    DEFAULT_IMAGE_TTL_TURNS
}

pub fn default_chat_image_preview() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_json_without_the_field_keeps_subagents_enabled() {
        let mut v = serde_json::to_value(HarnessFeatures::ultra_saver()).unwrap();
        v.as_object_mut().unwrap().remove("enable_subagents");
        assert!(serde_json::from_value::<HarnessFeatures>(v).unwrap().enable_subagents);
    }
}
