//! Settings that decide what a request contains.

use std::collections::BTreeMap;

use harness_context::DEFAULT_IMAGE_TTL_TURNS;
use harness_types::Tier;
use serde::{Deserialize, Serialize};

/// 会话级上下文拼装与抽骨塔静态配置 / Per-session configuration for sandwich & skeletal tower assembly.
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
        Self::new("遵守最小改动原则，修改前核对符号与边界。")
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
