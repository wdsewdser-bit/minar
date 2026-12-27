//! Settings that decide what a request contains.

use std::collections::BTreeMap;

use harness_context::DEFAULT_IMAGE_TTL_TURNS;
use harness_types::Tier;
use serde::{Deserialize, Serialize};

/// What a model that changes code hears about the size of a change, the same on every channel.
pub const CHANGE_DISCIPLINE: &str = "\
[CHANGE_SPEC] 改代码时，改动的大小由要求决定：要求的每一点都做到并验证过，没要求的不加。项目规则写明的照规则。修改前核对符号与边界。
- 代码：用满足要求的最短的直接写法。只用一次的步骤写在原处，几种情况在一个函数里分支处理，不为每一步、每种情况另建函数或类。没要求的功能、开关、抽象和保护不加，觉得该有就在回答里提一句。不顺手重构。
- 测试：要求或项目规则写明时才加进仓库；没写明时，只给出了错也没人会发现的行为加。每种行为一个用例，相近的输入合成一张表。
- 验证：自己检查用一次性的命令或程序，边界情况照样要覆盖，但不留在仓库。
- 注释：默认不写，函数和文件开头的说明也算，旁边的代码有也不跟着写。只有代码看不出来的原因才写，一句说完。";

/// Per-session configuration for sandwich & skeletal tower assembly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextAssemblyConfig {
    pub model_window: u64,
    pub max_output_reserve: u64,
    pub limits: harness_types::features::ContextLimits,
    pub core_discipline: String,
    pub project_instructions: String,
    pub directory_tree: String,
    #[serde(default)]
    pub mcp_skills_index: Vec<String>,
    #[serde(default)]
    pub available_tier_models: BTreeMap<Tier, Vec<String>>,
    #[serde(default = "default_image_ttl")]
    pub image_ttl_turns: u64,
    #[serde(default = "default_auto_handoff_on_force")]
    pub auto_handoff_on_force: bool,
}

fn default_image_ttl() -> u64 {
    DEFAULT_IMAGE_TTL_TURNS
}

fn default_auto_handoff_on_force() -> bool {
    true
}

impl Default for ContextAssemblyConfig {
    fn default() -> Self {
        Self::new(CHANGE_DISCIPLINE)
    }
}

impl ContextAssemblyConfig {
    pub fn new(core_discipline: impl Into<String>) -> Self {
        Self {
            model_window: 200_000,
            max_output_reserve: 16_384,
            limits: harness_types::features::ContextLimits::default(),
            core_discipline: core_discipline.into(),
            project_instructions: String::new(),
            directory_tree: String::new(),
            mcp_skills_index: Vec::new(),
            available_tier_models: BTreeMap::new(),
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            auto_handoff_on_force: true,
        }
    }

    pub fn with_model_window(mut self, model_window: u64) -> Self {
        self.model_window = model_window;
        self
    }

    pub fn with_max_output_reserve(mut self, max_output_reserve: u64) -> Self {
        self.max_output_reserve = max_output_reserve;
        self
    }

    pub fn with_limits(mut self, limits: harness_types::features::ContextLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn with_directory_tree(mut self, tree: impl Into<String>) -> Self {
        self.directory_tree = tree.into();
        self
    }

    pub fn with_mcp_skills_index(mut self, entries: Vec<String>) -> Self {
        self.mcp_skills_index = entries;
        self
    }

    pub fn with_image_ttl_turns(mut self, turns: u64) -> Self {
        self.image_ttl_turns = turns;
        self
    }

    pub fn with_auto_handoff_on_force(mut self, enabled: bool) -> Self {
        self.auto_handoff_on_force = enabled;
        self
    }
}
