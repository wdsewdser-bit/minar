//! What a child may use, the same for a child with an actor and for one on the AGY command line.

use super::*;

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
pub(in crate::runtime_bridge) struct ChildSettings {
    pub readonly: bool,
    pub max_rollovers: u64,
    #[serde(default)]
    pub native_claude: bool,
}

impl ChildSettings {
    pub fn restrict(self, features: &mut HarnessFeatures) {
        features.enable_anti_slump = false;
        features.soft_gate = false;
        features.enable_browser &= !self.readonly;
        features.enable_inline_notes = true;
        features.enable_skeletal_handoff = true;
        features.enable_rewind_squash = false;
        features.enable_turn_quota = false;
        features.tool_surface_mode = harness_types::ToolSurfaceMode::ClassicTools;
    }

    pub fn schema(self, features: &HarnessFeatures) -> Value {
        self.schema_with_mcp(features, &[])
    }

    pub fn schema_with_mcp(self, features: &HarnessFeatures, external_mcp_tools: &[Value]) -> Value {
        if self.readonly {
            build_readonly_subagent_schema()
        } else {
            build_writable_subagent_schema(features, external_mcp_tools)
        }
    }

    pub fn context(self, window: u64) -> ContextAssemblyConfig {
        ContextAssemblyConfig::new(
            "Handle only the pinned TaskBrief. Return one concise report with evidence and a safe next step. Never repeat approaches marked failed. Follow the parent permission policy. Record important findings as inline notes before a context rollover.",
        ).with_model_window(window).with_max_output_reserve((window / 4).min(16_384))
    }

    pub fn apply_runner(self, runner: &mut SessionToolRunner, parent_id: String) {
        runner.gateway.lock().expect("gateway").set_fallback_attachment_session(parent_id.clone());
        runner.is_subagent = true;
        runner.api_parent_id = Some(parent_id);
        runner.readonly_tool_access = self.readonly.then_some(true);
        runner.subagent_registry = None;
    }
}
