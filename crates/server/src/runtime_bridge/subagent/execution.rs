//! What a running child has done so far, seen from its model stream and its tools.

use super::hot_child::ActorRecipe;
use super::*;
use harness_providers::tool_activity::ToolActivity;

#[derive(Default)]
pub(in crate::runtime_bridge) struct Execution {
    /// It holds a card of an Ultra team.
    pub team_member: bool,
    pub resident: bool,
    pub team_lead: bool,
    pub activity: ToolActivity,
    /// The model lives in a program that calls the tools itself, through the MCP server.
    pub calls_tools_itself: bool,
    pub claude: Option<ClaudeChild>,
    /// Its first window begins with the prompt of its parent.
    pub inherits_prompt: bool,
    pub persistent_account: Option<String>,
    pub(super) partial: Mutex<SubagentPartialState>,
    meter: Option<ChildUsageMeter>,
}

/// Shows the usage of a child that can run for long in its parent, before the child ends.
pub(super) struct ChildUsageMeter {
    store: Store,
    parent: String,
    job: Option<String>,
    identity: Value,
    started_at: i64,
}

impl ChildUsageMeter {
    pub fn new(store: Store, parent: String, job: Option<String>, terminal: &Terminal, started_at: i64) -> Self {
        let identity = json!({
            "call_id": terminal.call_id,
            "usage_request_key": terminal.usage_request_key,
            "trigger": terminal.trigger,
            "tier": terminal.resolved_tier,
            "provider": terminal.resolved_provider,
            "model": terminal.resolved_model,
        });
        Self { store, parent, job, identity, started_at }
    }

    /// Queue the running total without waiting for its commit. The store queue is FIFO:
    /// the final receipt is written later and still wins. Every count is stored, because a
    /// child in a long step sends no further one; the queue merges those that come close together.
    fn checkpoint(&self, usage: Option<TokenUsage>, actual_model: Option<String>) {
        let mut payload = self.identity.clone();
        payload["usage"] = json!(usage);
        payload["actual_model"] = json!(actual_model);
        let now = auth::now_ms();
        payload["duration_ms"] = json!(now.saturating_sub(self.started_at));
        let parent = self.parent.clone();
        let job = self.job.clone();
        let key = self.identity["usage_request_key"].clone();
        let report =
            move |error: harness_store::StoreError| eprintln!("child usage checkpoint failed for {key}: {error}");
        let failed = report.clone();
        let queued = self.store.enqueue_stream_write(
            move |tx| {
                if let Some(job) = &job {
                    let live = tx.execute(
                        "UPDATE job SET spec_json=json_set(spec_json,'$.usage_request_key',?2) WHERE id=?1 AND state='running'",
                        (job, payload["usage_request_key"].as_str()),
                    )?;
                    if live == 0 {
                        return Ok(());
                    }
                }
                harness_store::metering::project_subagent_usage_in_tx(tx, &parent, &payload, now, None)
            },
            move |result| {
                if let Err(error) = result {
                    failed(error);
                }
            },
        );
        if let Err(error) = queued {
            report(error);
        }
    }
}

pub(in crate::runtime_bridge) struct ClaudeChild {
    pub team_resume: bool,
    pub max_rollovers: u64,
    pub fork_catalog: Option<crate::bridge_mcp::PinnedBridgeCatalog>,
    pub readonly: bool,
    pub parent_browser_enabled: bool,
}

impl Execution {
    /// The state of a child at its start, or with the partial work that a hot switch brought over.
    pub(super) fn new(
        recipe: &ActorRecipe,
        resident: bool,
        fork_catalog: Option<crate::bridge_mcp::PinnedBridgeCatalog>,
        meter: Option<ChildUsageMeter>,
        partial: SubagentPartialState,
    ) -> Self {
        let settings = recipe.settings;
        let claude = settings.is_claude().then_some(ClaudeChild {
            team_resume: recipe.team_resume,
            max_rollovers: settings.max_rollovers,
            fork_catalog,
            readonly: settings.readonly,
            parent_browser_enabled: recipe.parent_browser_enabled,
        });
        Self {
            team_member: recipe.team_job.is_some(),
            resident,
            team_lead: recipe.team_lead,
            activity: ToolActivity::default(),
            calls_tools_itself: settings.calls_tools_itself(),
            claude,
            inherits_prompt: recipe.fork_prefix.is_some(),
            persistent_account: recipe.persistent_account.clone(),
            partial: Mutex::new(partial),
            meter,
        }
    }

    pub fn begin_step(&self) {
        self.activity.touch();
        let mut partial = self.partial.lock().expect("partial");
        partial.finish_step_text();
        partial.finish_step_usage();
    }

    pub fn observe(&self, id: &str, registry: &ProviderRegistry, event: &ModelEvent) {
        // The keeper fence is host bookkeeping, not model progress that renews an idle deadline.
        if matches!(event,ModelEvent::NativeItemCaptured{item} if item.backend=="claude-bridge" && item.kind=="keeper_fence")
        {
            return;
        }
        self.activity.touch();
        let mut partial = self.partial.lock().expect("partial");
        let mut store_usage = false;
        match event {
            ModelEvent::TextDelta { text } => partial.push_delta(text),
            ModelEvent::NativeItemCaptured { item } if item.kind == "actual_model" => {
                partial.actual_model = item.payload["model"].as_str().map(str::to_owned);
            }
            ModelEvent::NativeItemCaptured { item }
                if item.backend == "claude-bridge" && item.kind == "window_handoff" =>
            {
                partial.finish_step_text();
                registry.child_cache_new_window(id);
            }
            ModelEvent::RequestCacheUsage { cache_read_tokens, cache_write_tokens } if self.calls_tools_itself => {
                registry.child_cache_request_usage(id, *cache_read_tokens, *cache_write_tokens);
            }
            ModelEvent::PartialUsage { usage } => {
                if self.meter.is_some() {
                    partial.step_usage = Some((usage.clone(), true));
                    store_usage = true;
                }
            }
            ModelEvent::Usage { usage } => {
                registry.child_cache_usage(id, usage);
                if self.meter.is_some() {
                    partial.step_usage = Some((usage.clone(), false));
                    store_usage = true;
                } else {
                    partial.add_usage(usage.clone());
                }
            }
            _ => {}
        }
        if let Some(meter) = self.meter.as_ref().filter(|_| store_usage) {
            let (usage, actual_model) = (partial.total_usage(), partial.actual_model.clone());
            // Tools, the timeout and a hot switch need this state while the queue may be full.
            drop(partial);
            meter.checkpoint(usage, actual_model);
        }
    }

    pub fn tool_finding(&self, name: &str, input: &Value, result: &ToolExecResult) {
        self.partial.lock().expect("partial").push_tool_finding(name, input, &result.output);
    }
}

#[cfg(test)]
mod tests;
