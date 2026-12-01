//! Private API child-session admission and completion. Native bridge dispatch does not use this path.
use super::*;
use harness_providers::tool_activity::ToolActivity;

pub(in crate::runtime_bridge) const DEFAULT_MAX_ROLLOVERS: u64 = 2;

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize)]
pub(in crate::runtime_bridge) struct ChildSettings {
    pub readonly: bool,
    pub max_rollovers: u64,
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
        if self.readonly {
            build_readonly_subagent_schema(features.enable_rationale)
        } else {
            let mut schema = tool_surface_for_features(features);
            if let Some(tools) = schema["tools"].as_array_mut() {
                tools.retain(|t| {
                    t["name"].as_str().is_some_and(|name| {
                        is_supported_gateway_tool(name)
                            && !matches!(name, "subagent" | "report" | "effort")
                    })
                });
            }
            schema
        }
    }

    pub fn context(self, window: u64) -> ContextAssemblyConfig {
        ContextAssemblyConfig::new(
            "Handle only the pinned TaskBrief. Return one concise report with evidence and a safe next step. Never repeat approaches marked failed. Follow the parent permission policy. Record important findings as inline notes before a context rollover.",
        ).with_model_window(window).with_max_output_reserve((window / 4).min(16_384))
    }

    pub fn apply_runner(self, runner: &mut SessionToolRunner, parent_id: String) {
        runner.is_subagent = true;
        runner.api_parent_id = Some(parent_id);
        runner.readonly_tool_access = self.readonly.then_some(true);
        runner.subagent_registry = None;
    }
}

#[derive(Default)]
pub(in crate::runtime_bridge) struct Execution {
    pub activity: ToolActivity,
    partial: Mutex<SubagentPartialState>,
}

impl Execution {
    pub fn begin_step(&self) {
        self.activity.touch();
        self.partial.lock().expect("partial").finish_step_text();
    }

    pub fn observe(&self, id: &str, registry: &ProviderRegistry, event: &ModelEvent) {
        self.activity.touch();
        let mut partial = self.partial.lock().expect("partial");
        match event {
            ModelEvent::TextDelta { text } => partial.push_delta(text),
            ModelEvent::NativeItemCaptured { item } if item.kind == "actual_model" => {
                partial.actual_model = item.payload["model"].as_str().map(str::to_owned);
            }
            ModelEvent::Usage { usage } => {
                registry.child_cache_usage(id, usage);
                partial.add_usage(usage.clone());
            }
            _ => {}
        }
    }

    pub fn tool_finding(&self, name: &str, input: &Value, result: &ToolExecResult) {
        self.partial
            .lock()
            .expect("partial")
            .push_tool_finding(name, input, &result.output);
    }
}

pub(super) struct Dispatch<'a> {
    pub registry: Arc<ProviderRegistry>,
    pub child_id: String,
    pub call_id: &'a CallId,
    pub provider_id: String,
    pub model_id: String,
    pub thinking: ThinkingLevel,
    pub tier: Tier,
    pub brief: String,
    pub fork_prefix: Option<(Vec<String>, Value)>,
    pub readonly: bool,
    pub max_rollovers: Option<&'a Value>,
    pub timeout: Duration,
    pub cancel: CancellationToken,
    pub automatic: bool,
    pub trigger: &'a str,
    pub trigger_reason: Option<&'a str>,
    pub context: &'a str,
    pub context_fallback_reason: Option<&'a str>,
}

pub(super) struct Report {
    pub output: std::result::Result<String, String>,
    pub changes: usize,
    pub usage: Option<TokenUsage>,
    pub actual_model: Option<String>,
    pub timed_out: bool,
    pub partial: bool,
}

impl Report {
    fn error(error: impl ToString) -> Self {
        Self {
            output: Err(error.to_string()),
            changes: 0,
            usage: None,
            actual_model: None,
            timed_out: false,
            partial: false,
        }
    }
}

impl SessionToolRunner {
    pub(super) fn api_child_timeout_ms(&self, requested: Option<u64>) -> u64 {
        #[cfg(test)]
        if let Some(value) = *self
            .subagent_timeout_override_ms
            .lock()
            .expect("subagent timeout")
        {
            return value.clamp(100, 3_600_000);
        }
        requested.unwrap_or(600_000).clamp(100, 3_600_000)
    }

    pub(super) async fn run_api_child(&self, mut dispatch: Dispatch<'_>) -> Report {
        let max_rollovers = match dispatch.max_rollovers.filter(|v| !v.is_null()) {
            None => DEFAULT_MAX_ROLLOVERS,
            Some(value) => match value.as_u64() {
                Some(limit) => limit,
                None => return Report::error("max_rollovers must be a non-negative integer"),
            },
        };
        let settings = ChildSettings {
            readonly: dispatch.readonly,
            max_rollovers,
        };
        let child_id = &dispatch.child_id;
        let registry = &dispatch.registry;
        let Some(submissions) = registry
            .pending_submissions
            .lock()
            .expect("pending submissions host")
            .upgrade()
        else {
            return Report::error("subagent session host unavailable");
        };
        let _parent_pending =
            turns::PendingSubmission::new(Arc::clone(&submissions), self.session_id.clone());
        let pending = turns::PendingSubmission::new(submissions, child_id.clone());
        let mut features = self.features.lock().expect("features").clone();
        settings.restrict(&mut features);
        if dispatch.provider_id == "agy"
            || registry
                .get_provider(&dispatch.provider_id)
                .is_some_and(|e| e.kind == "agy")
        {
            features.agy_gateway = true;
        }
        if let Err(error) = sessions::insert_api_child_session(
            &self.dispatcher,
            &self.session_id,
            child_id,
            &dispatch.provider_id,
            &dispatch.model_id,
            dispatch.tier,
            dispatch.thinking,
            &features,
            settings,
        ) {
            return Report::error(error);
        }
        let window = registry
            .resolve_context_window(&dispatch.provider_id, &dispatch.model_id)
            .tokens;
        let target = TierBindingTarget {
            provider_id: ProviderId::new(&dispatch.provider_id),
            model_id: dispatch.model_id.clone(),
            default_thinking: dispatch.thinking,
        };
        let cfg = SessionActorConfig::new(
            SessionId::new(child_id),
            features.clone(),
            TierRouterConfig {
                session_id: SessionId::new(child_id),
                baseline_tier: dispatch.tier,
                tier_bindings: vec![TierBindingInfo {
                    tier: dispatch.tier,
                    primary: target,
                    fallback: None,
                }],
                enabled_pool: Vec::new(),
            },
        )
        .with_clock(Arc::clone(&registry.clock))
        .with_store(Arc::new(self.store.clone()))
        .with_workspace(
            WorkspaceId::new(&self.workspace_id),
            self.workspace_root.clone(),
        )
        .with_context_config(settings.context(window))
        .with_in_turn_rollovers(
            settings.max_rollovers,
            dispatch.fork_prefix.take(),
            settings.schema(&features),
        );
        let execution = Arc::new(Execution::default());
        let mut runner = SessionToolRunner::new(
            child_id.clone(),
            self.workspace_id.clone(),
            self.workspace_root.clone(),
            self.store.clone(),
            Arc::new(Mutex::new(features.clone())),
            Arc::clone(&self.policy_id),
            self.dispatcher.clone(),
            Arc::clone(&self.permissions),
        );
        settings.apply_runner(&mut runner, self.session_id.clone());
        runner.api_child = Some(Arc::clone(&execution));
        let backend = Arc::new(SessionBackend {
            registry: Arc::clone(registry),
            session_id: child_id.clone(),
            provider: Mutex::new(dispatch.provider_id.clone()),
            api_child: Some(Arc::clone(&execution)),
        });
        let handle = match SessionActorHandle::spawn(cfg, backend, Arc::new(runner)) {
            Ok(handle) => handle,
            Err(error) => return Report::error(error),
        };
        let info = json!({
            "call_id": dispatch.call_id, "child_id": child_id, "child_session": true,
            "tier": dispatch.tier, "provider": dispatch.provider_id, "model": dispatch.model_id,
            "thinking": dispatch.thinking, "readonly": dispatch.readonly, "automatic": dispatch.automatic,
            "trigger": dispatch.trigger, "trigger_reason": dispatch.trigger_reason,
            "context": dispatch.context, "context_fallback_reason": dispatch.context_fallback_reason,
        });
        let now = auth::now_ms();
        append_observed_event(
            &self.dispatcher,
            &self.session_id,
            "subagent.started",
            None,
            info,
            None,
            now,
        );
        let mut request = TurnRequest::new(format!(
            "{}\n\n换窗前请用 <note kind=\"progress\">…</note> 保存关键发现。调查完成后只提交一份最终报告。",
            dispatch.brief,
        ));
        request.max_output_tokens = registry
            .get_provider(&dispatch.provider_id)
            .and_then(|e| {
                registry
                    .capability_table()
                    .resolve(&dispatch.provider_id, &e.kind, &dispatch.model_id)
                    .map(|cap| cap.max_output_tokens)
            })
            .filter(|&n| n > 0)
            .unwrap_or(8_192)
            .min((window / 4).clamp(1, 16_384));
        let mut reply = match handle.submit_turn_channel(request).await {
            Ok(reply) => reply,
            Err(error) => return Report::error(error),
        };
        let run_id = RunId::new(format!("{child_id}-run-1"));
        let idle = execution.activity.wait_idle_timeout(dispatch.timeout);
        tokio::pin!(idle);
        let mut timed_out = false;
        let mut stopped = None;
        let outcome = tokio::select! {
            result = &mut reply => result,
            _ = dispatch.cancel.cancelled() => {
                stopped = Some("子代理已取消 / cancelled");
                let _ = handle.cancel_run(run_id.clone()).await;
                reply.await
            }
            _ = &mut idle => {
                timed_out = true;
                stopped = Some("未完成：子代理超时 / deadline exceeded");
                let _ = handle.cancel_run(run_id.clone()).await;
                reply.await
            }
        };
        let _ = handle.shutdown().await;
        let outcome = outcome
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
        let mut outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => return Report::error(error),
        };
        let partial = execution.partial.lock().expect("partial");
        // Completed steps are already written by the actor. Only salvage text from
        // an interrupted provider stream here, otherwise its ledger would be duplicated.
        let raw = partial.current_text.as_str();
        let uncommitted_text = if outcome.assistant_text.ends_with(raw) {
            ""
        } else {
            raw
        };
        let finalized = turns::finalize_turn_outcome(
            &self.dispatcher,
            &self.store,
            registry,
            child_id,
            run_id.as_str(),
            &features,
            &mut outcome,
            pending,
            false,
            Some(uncommitted_text),
        );
        let clean =
            |text: &str| extract_notes_with_seqs(text, &features, &BTreeSet::new()).cleaned_text;
        let report = clean(&partial.current_text);
        let error = stopped
            .map(str::to_owned)
            .or_else(|| finalized.err().map(|e| e.to_string()))
            .or_else(|| {
                if outcome.status != RunStatus::Succeeded {
                    Some(
                        outcome
                            .error
                            .clone()
                            .unwrap_or_else(|| "子代理回合未完成".into()),
                    )
                } else if report.trim().is_empty() {
                    Some("subagent returned no public answer".into())
                } else {
                    None
                }
            });
        let mut has_partial = false;
        let output = if let Some(error) = error {
            let ledger = self.store.read_with(|c| {
                let mut stmt = c.prepare("SELECT content FROM ledger_note WHERE session_id=?1 ORDER BY created_at_ms DESC, rowid DESC LIMIT 40")?;
                let rows = stmt.query_map([child_id], |r| r.get::<_, String>(0))?;
                let notes = rows.collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(notes.join("\n"))
            }).unwrap_or_default();
            let mut sections = Vec::new();
            let last_text = std::iter::once(&partial.current_text)
                .chain(partial.completed_texts.iter().rev())
                .map(|text| clean(text))
                .find(|text| !text.trim().is_empty());
            if let Some(text) = last_text {
                sections.push(format!("最后文本：\n{}", bounded(&text, 6000)));
            }
            if !ledger.trim().is_empty() {
                sections.push(format!("子会话账本：\n{}", bounded(&ledger, 8000)));
            }
            if !partial.tool_findings.is_empty() {
                let label = if dispatch.readonly {
                    "已收集只读工具证据"
                } else {
                    "已收集工具证据"
                };
                sections.push(format!(
                    "{label}：\n{}",
                    bounded(&partial.tool_findings.join("\n\n"), 8000)
                ));
            }
            has_partial = !sections.is_empty();
            if has_partial {
                let header = if timed_out {
                    "未完成：子代理达到时间上限".to_owned()
                } else {
                    error
                };
                Ok(format!("[{header}]\n\n{}", sections.join("\n\n")))
            } else {
                Err(error)
            }
        } else {
            Ok(report)
        };
        Report {
            output,
            changes: outcome.applied_file_changes,
            usage: partial.usage.clone(),
            actual_model: partial.actual_model.clone(),
            timed_out,
            partial: has_partial,
        }
    }
}
