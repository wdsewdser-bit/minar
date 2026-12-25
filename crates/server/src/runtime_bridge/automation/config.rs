//! What an automation is: its schedule, workspace, prompt and model overrides, as stored and as shown in the web UI.

use super::*;

/// Schedule specification for a workflow automation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[derive(Default)]
pub(crate) enum ScheduleSpec {
    Hourly,
    Interval {
        minutes: u32,
    },
    Cron {
        expr: String,
    },
    #[default]
    Manual,
}

/// Persisted workflow automation definition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkflowAutomation {
    pub id: String,
    pub name: String,
    #[serde(default = "default_template")]
    pub template: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub schedule: ScheduleSpec,
    #[serde(default = "default_concurrency_limit")]
    pub concurrency_limit: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    #[serde(default)]
    pub prompt_template: String,
    #[serde(default)]
    pub completion_markers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_effort: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_effort: Option<ThinkingLevel>,
    #[serde(default = "default_subagent_slots")]
    pub subagent_slots: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_hook: Option<String>,
    /// Owner device ID that saved this automation (never stored in public JSON).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_device_id: Option<String>,
}

fn default_template() -> String {
    "generic".to_owned()
}

fn default_concurrency_limit() -> u8 {
    3
}

fn default_subagent_slots() -> Option<u8> {
    Some(2)
}

impl WorkflowAutomation {
    pub(crate) fn from_makefun_settings(cfg: &auto_makefun::Settings, owner: Option<String>) -> Self {
        Self {
            id: AUTO_MAKEFUN_ID.to_owned(),
            name: "Scheduled task".to_owned(),
            template: "auto_makefun".to_owned(),
            enabled: cfg.enabled,
            schedule: ScheduleSpec::Hourly,
            concurrency_limit: cfg.limit(),
            workspace_root: cfg.root().map(str::to_owned),
            prompt_template: auto_makefun::DEFAULT_PROMPT.to_owned(),
            completion_markers: vec!["[auto-makefun:done]".to_owned(), "[auto-makefun:none]".to_owned()],
            main_model: cfg.main_model().map(str::to_owned),
            main_effort: cfg.main_effort(),
            subagent_model: cfg.subagent_model().map(str::to_owned),
            subagent_effort: cfg.subagent_effort(),
            subagent_slots: Some(2),
            delivery_hook: Some("makefun_deliver".to_owned()),
            owner_device_id: owner,
        }
    }

    pub(crate) fn validate(&mut self) -> Result<()> {
        self.id = self.id.trim().to_owned();
        if self.id.is_empty()
            || self.id.len() > 64
            || !self.id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(Error::invalid());
        }
        self.name = self.name.trim().to_owned();
        if self.name.is_empty() || self.name.len() > 128 {
            return Err(Error::invalid());
        }
        if !matches!(self.template.as_str(), "generic" | "auto_makefun") {
            return Err(Error::invalid());
        }
        if !(1..=10).contains(&self.concurrency_limit) {
            return Err(Error::invalid());
        }
        if let Some(slots) = self.subagent_slots {
            if !(1..=8).contains(&slots) {
                return Err(Error::invalid());
            }
        }
        self.workspace_root =
            self.workspace_root.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        if let Some(ref raw) = self.workspace_root {
            let p = Path::new(raw);
            if !p.is_absolute() || raw.contains('\0') || p.components().any(|c| matches!(c, Component::ParentDir)) {
                return Err(Error::rpc(-32602, "WORKSPACE_PATH_INVALID"));
            }
        }
        match &self.schedule {
            ScheduleSpec::Hourly | ScheduleSpec::Manual => {}
            ScheduleSpec::Interval { minutes } => {
                if !(1..=10_080).contains(minutes) {
                    return Err(Error::invalid());
                }
            }
            ScheduleSpec::Cron { expr } => {
                parse_cron(expr).map_err(|_| Error::invalid())?;
            }
        }
        if let Some(ref hook) = self.delivery_hook {
            if !matches!(hook.as_str(), "none" | "makefun_deliver") {
                return Err(Error::invalid());
            }
        }
        if self.prompt_template.trim().is_empty() && self.template == "auto_makefun" {
            self.prompt_template = auto_makefun::DEFAULT_PROMPT.to_owned();
        }
        if self.completion_markers.is_empty() {
            if self.template == "auto_makefun" {
                self.completion_markers = vec!["[auto-makefun:done]".to_owned(), "[auto-makefun:none]".to_owned()];
            } else {
                self.completion_markers = vec!["[automation:done]".to_owned(), "[automation:none]".to_owned()];
            }
        }
        Ok(())
    }

    /// Whether it asks for certain models or thinking levels instead of those of a new session.
    pub(super) fn names_a_route(&self) -> bool {
        self.main_model.is_some()
            || self.main_effort.is_some()
            || self.subagent_model.is_some()
            || self.subagent_effort.is_some()
    }

    pub(crate) fn effective_root(&self) -> Result<PathBuf> {
        if let Some(ref path) = self.workspace_root {
            return Ok(PathBuf::from(path));
        }
        let home = harness_process::harness_home().ok_or_else(|| Error::rpc(-32603, "HARNESS_HOME_UNAVAILABLE"))?;
        let subdir = if self.template == "auto_makefun" {
            home.join("makefun")
        } else {
            home.join("automations").join(&self.id)
        };
        std::path::absolute(subdir).map_err(|_| Error::rpc(-32603, "AUTOMATION_WORKSPACE"))
    }

    pub(crate) fn origin_tag(&self) -> &'static str {
        if self.template == "auto_makefun" {
            "auto_makefun"
        } else {
            "automation"
        }
    }

    /// Resolve `.auto/prompt.md` inside `effective_root()` when present on disk.
    pub(crate) fn workspace_prompt_file(&self) -> Option<(PathBuf, String)> {
        let root = self.effective_root().ok()?;
        let prompt_path = harness_tools::files::resolve_workspace_path(&root, ".auto/prompt.md").ok()?;
        let text = std::fs::read_to_string(&prompt_path.abs).ok()?;
        Some((prompt_path.abs, text))
    }

    pub(crate) fn to_public_json(&self, status: Value) -> Value {
        let disk_prompt = self.workspace_prompt_file();
        let display_prompt =
            disk_prompt.as_ref().map(|(_, text)| text.as_str()).unwrap_or(self.prompt_template.as_str());
        let mut obj = json!({
            "id": self.id,
            "name": self.name,
            "template": self.template,
            "enabled": self.enabled,
            "schedule": self.schedule,
            "concurrency_limit": self.concurrency_limit,
            "prompt_template": display_prompt,
            "completion_markers": self.completion_markers,
            "status": status,
        });
        if let Some((path, _)) = disk_prompt {
            obj["prompt_file"] = json!(path.to_string_lossy());
        }
        if let Some(ref root) = self.workspace_root {
            obj["workspace_root"] = json!(root);
        }
        if let Ok(eff) = self.effective_root() {
            obj["effective_root"] = json!(eff.to_string_lossy());
        }
        if let Some(ref m) = self.main_model {
            obj["main_model"] = json!(m);
        }
        if let Some(e) = self.main_effort {
            obj["main_effort"] = json!(e);
        }
        if let Some(ref m) = self.subagent_model {
            obj["subagent_model"] = json!(m);
        }
        if let Some(e) = self.subagent_effort {
            obj["subagent_effort"] = json!(e);
        }
        if let Some(s) = self.subagent_slots {
            obj["subagent_slots"] = json!(s);
        }
        if let Some(ref h) = self.delivery_hook {
            obj["delivery_hook"] = json!(h);
        }
        obj
    }
}
