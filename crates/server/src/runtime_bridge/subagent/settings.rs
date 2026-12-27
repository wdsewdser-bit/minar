//! What a child may use, the same on every channel.

use super::*;
use harness_types::ChannelKind;

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
#[serde(from = "StoredSettings", into = "StoredSettings")]
pub(in crate::runtime_bridge) struct ChildSettings {
    pub readonly: bool,
    pub max_rollovers: u64,
    /// The channel at the last dispatch. `None`: an older version stored a child whose actor calls the tools.
    pub channel: Option<ChannelKind>,
}

/// The form in the row of the child and in a hot switch. An older version knows `native_claude` only.
#[derive(serde::Deserialize, serde::Serialize)]
struct StoredSettings {
    readonly: bool,
    max_rollovers: u64,
    #[serde(default)]
    native_claude: bool,
    #[serde(default)]
    channel: Option<ChannelKind>,
}

impl From<StoredSettings> for ChildSettings {
    fn from(stored: StoredSettings) -> Self {
        let StoredSettings { readonly, max_rollovers, native_claude, channel } = stored;
        Self { readonly, max_rollovers, channel: channel.or(native_claude.then_some(ChannelKind::ClaudeSdk)) }
    }
}

impl From<ChildSettings> for StoredSettings {
    fn from(settings: ChildSettings) -> Self {
        let ChildSettings { readonly, max_rollovers, channel } = settings;
        Self { readonly, max_rollovers, native_claude: settings.is_claude(), channel }
    }
}

impl ChildSettings {
    pub fn is_claude(self) -> bool {
        self.channel.is_some_and(ChannelKind::is_claude)
    }

    /// Whether the model lives in a program that calls the tools itself.
    pub fn calls_tools_itself(self) -> bool {
        self.channel.is_some_and(ChannelKind::calls_tools_itself)
    }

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
        const BRIEF: &str = "Handle only the pinned TaskBrief. Return one concise report with evidence and a safe next step. Never repeat approaches marked failed. Follow the parent permission policy. Record important findings as inline notes before a context rollover.";
        let discipline =
            if self.readonly { BRIEF.to_owned() } else { format!("{BRIEF}\n\n{}", harness_runtime::CHANGE_DISCIPLINE) };
        ContextAssemblyConfig::new(discipline)
            .with_model_window(window)
            .with_max_output_reserve((window / 4).min(16_384))
    }

    pub fn apply_runner(self, runner: &mut SessionToolRunner, parent_id: String) {
        runner.gateway.lock().expect("gateway").set_fallback_attachment_session(parent_id.clone());
        runner.is_subagent = true;
        runner.api_parent_id = Some(parent_id);
        runner.readonly_tool_access = self.readonly.then_some(true);
        runner.subagent_registry = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_that_writes_hears_the_same_about_changes_as_the_main_session() {
        let main = ContextAssemblyConfig::default().core_discipline;
        for (readonly, hears) in [(false, true), (true, false)] {
            let child = ChildSettings { readonly, max_rollovers: 0, channel: None }.context(200_000).core_discipline;
            assert_eq!(child.contains(&main), hears, "readonly: {readonly}");
        }
    }

    #[test]
    fn this_version_and_an_older_one_read_the_settings_of_a_child_that_the_other_stored() {
        let read = |stored: Value| serde_json::from_value::<ChildSettings>(stored).unwrap().channel;
        assert_eq!(read(json!({"readonly":true,"max_rollovers":0})), None);
        assert_eq!(read(json!({"readonly":true,"max_rollovers":0,"native_claude":false})), None);
        let claude = json!({"readonly":true,"max_rollovers":0,"native_claude":true});
        assert_eq!(read(claude), Some(ChannelKind::ClaudeSdk));
        for (channel, native_claude) in [
            (ChannelKind::ClaudeSdk, true),
            (ChannelKind::ClaudeInteractive, true),
            (ChannelKind::AgyCli, false),
            (ChannelKind::Responses, false),
        ] {
            let settings = ChildSettings { readonly: false, max_rollovers: 3, channel: Some(channel) };
            let stored = serde_json::to_value(settings).unwrap();
            assert_eq!(stored["native_claude"], native_claude, "{channel:?} for an older version");
            assert_eq!(read(stored), Some(channel));
        }
    }
}
