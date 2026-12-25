//! A child on the AGY command line. It has no session actor: this file starts its turns and writes its events.

use super::*;

impl SessionToolRunner {
    pub(super) async fn run_agy_child(&self, mut dispatch: api::Dispatch<'_>) -> api::Report {
        let (plan, registry) = (dispatch.plan, dispatch.route.registry.clone());
        let child_id = plan.child_id.as_str();
        let settings = api::ChildSettings { readonly: plan.readonly, max_rollovers: 0, native_claude: false };
        let (runner, features) = self.agy_child_runner(&registry, child_id, settings, dispatch.approvals.take());
        let schema = match &dispatch.route.fork {
            Some(fork) => fork.prefix.1.clone(),
            None => settings.schema_with_mcp(&features, &self.mcp_tools_schema()),
        };
        match self.open_agy_session(&dispatch, &features) {
            Ok((seq, name)) => {
                dispatch.terminal.child_name = name;
                set_dispatch_seq(&registry, child_id, seq);
            }
            Err(error) => return api::Report::error(error),
        }
        let mcp = registry.agy_mcp();
        if let Err(error) = mcp.register_session(child_id, self.workspace_root.clone(), Arc::new(runner)) {
            return api::Report::error(error.to_string());
        }
        let run_id = format!("{child_id}-run-{}", dispatch.run_seq);
        self.record_agy_start(&dispatch, &run_id);

        let vision = registry.get_provider(&dispatch.route.provider_id).is_some_and(|entry| {
            let through_gateway = entry.kind == "agy" && registry.session_agy_gateway_enabled(&self.session_id);
            let model = &dispatch.route.model_id;
            through_gateway || tool_images::visible_with_table(&registry.capability_table(), &entry, model, false)
        });
        mcp.set_image_delivery(child_id, Some(self.store.clone()), vision);
        mcp.set_browser_enabled(child_id, !plan.readonly && self.browser.enabled());
        mcp.set_disable_subagent(child_id, true);
        mcp.set_is_subagent(child_id, true);
        let activity = mcp.tool_activity(child_id);
        let (started, now) = (dispatch.started_event(), auth::now_ms());
        observe_event(&self.dispatcher, &self.session_id, "subagent.started", None, started, None, now);
        if let Some(bg) = dispatch.background.as_deref_mut() {
            let receipt = self.makefun_receipt(dispatch.route.context);
            bg.admit(&dispatch.terminal.child_name, &plan.request.task_summary, receipt);
        }

        let partial = Mutex::new(SubagentPartialState::default());
        let (mut worked, mut resume_fallback_reason) = (0, None);
        let (mut cancelled, mut timed_out) = (false, false);
        let finished = {
            let work = self.agy_turns(&dispatch, &run_id, &schema, &partial, &mut worked, &mut resume_fallback_reason);
            let idle = subagent_timeout(&activity, plan.timeout, plan.request.automatic);
            tokio::pin!(work, idle);
            tokio::select! {
                _ = dispatch.cancel.cancelled() => {
                    cancelled = true;
                    None
                }
                _ = &mut idle => {
                    timed_out = true;
                    None
                }
                outcome = &mut work => Some(outcome),
            }
        };
        // Seal MCP admission, then let in-flight tools stop writing before rewind/delete.
        dispatch.cancel.cancel();
        activity.wait_inactive().await;
        let mut state = partial.into_inner().expect("partial");
        let (mut changes, mut has_partial) = (0, false);
        let output = if let Some(output) = finished {
            changes = worked;
            output
        } else {
            // Work that ends by itself collects its tool results. After an interruption they are still here,
            // including those of tools that ran until a moment ago.
            for (_, name, result) in mcp.take_completed(child_id) {
                changes += result.applied_file_changes;
                state.push_tool_finding(&name, &json!({}), &result.output);
            }
            match state.render_partial().filter(|_| timed_out) {
                Some(text) => {
                    has_partial = true;
                    Ok(text)
                }
                None if timed_out => Err(CHILD_TIMED_OUT.into()),
                None => Err("子代理已取消 / cancelled".into()),
            }
        };
        self.record_agy_end(child_id, &run_id, &output, &state.current_text, cancelled, timed_out);
        api::Report {
            output,
            changes,
            usage: state.total_usage(),
            usage_is_partial: state.usage_is_partial(),
            actual_model: state.actual_model,
            timed_out,
            cancelled,
            raw_error: None,
            partial: has_partial,
            child_session: true,
            resume_fallback_reason,
        }
    }

    /// The tools of the child. In the background it asks for approvals of its own; otherwise it asks as its parent.
    fn agy_child_runner(
        &self,
        registry: &ProviderRegistry,
        child_id: &str,
        settings: api::ChildSettings,
        approvals: Option<Arc<PermissionManager>>,
    ) -> (Self, HarnessFeatures) {
        let mut child = if let Some(approvals) = approvals {
            let mut runner = Self::new(
                child_id.to_owned(),
                self.workspace_id.clone(),
                self.workspace_root.clone(),
                self.store.clone(),
                self.features.clone(),
                self.policy_id.clone(),
                self.dispatcher.clone(),
                approvals,
            );
            registry.configure_keeper_tool_runner(&mut runner);
            runner.gateway.lock().expect("gateway").set_fallback_attachment_session(self.session_id.clone());
            runner.mcp_host = self.mcp_host.clone();
            runner
        } else {
            self.clone()
        };
        child.is_subagent = true;
        child.child_event_session_id = Some(child_id.to_owned());
        // A job table of its own: the end of the child cancels all jobs in it, and those of the parent go on.
        child.jobs = Default::default();
        child.readonly_tool_access = settings.readonly.then_some(true);
        child.subagent_registry = None;
        child.slump_context = Default::default();
        child.observations = Default::default();
        child.behavior_gate = Default::default();
        child.behavior_gate_clock = Default::default();
        child.behavior_gate_context_tokens = Default::default();
        child.behavior_gate_subagent_exposed = Default::default();
        child.behavior_gate_forbids_delegation = Default::default();
        child.behavior_gate_readonly_intent = Default::default();
        let browser = !settings.readonly && self.browser.enabled();
        child.browser = registry.browser_tool_session(child_id, browser, self.workspace_root.clone());
        let mut features = child.features.lock().expect("features").clone();
        settings.restrict(&mut features);
        features.enable_browser = child.browser.enabled();
        child.features = Arc::new(Mutex::new(features.clone()));
        (child, features)
    }

    /// Writes the session row of the child, or refreshes it for a resume. Returns the dispatch number and the name.
    fn open_agy_session(
        &self,
        dispatch: &api::Dispatch<'_>,
        features: &HarnessFeatures,
    ) -> Result<(Option<u64>, String)> {
        let (plan, route) = (dispatch.plan, &dispatch.route);
        let job = dispatch.background.as_ref().and_then(|bg| bg.job.clone());
        if !plan.insert_row {
            return sessions::touch_resumed_child_session(
                &self.dispatcher,
                &plan.child_id,
                &route.provider_id,
                &route.model_id,
                route.tier,
                route.thinking,
                features,
                plan.readonly,
                None,
                &plan.request.task,
                &plan.request.task_summary,
                job,
            );
        }
        sessions::insert_bridge_child_session(
            &self.dispatcher,
            &self.session_id,
            &plan.child_id,
            &route.provider_id,
            &route.model_id,
            route.tier,
            route.thinking,
            features,
            dispatch.session_meta(),
            job,
        )
    }

    fn record_agy_start(&self, dispatch: &api::Dispatch<'_>, run_id: &str) {
        let (child_id, route, now) = (&dispatch.plan.child_id, &dispatch.route, auth::now_ms());
        let message_id = if dispatch.run_seq == 1 { format!("umsg_{child_id}") } else { format!("umsg_{run_id}") };
        let task = json!({
            "message_id": message_id,
            "role": "user",
            "content_ref": self.store.put_blob(route.brief.as_bytes(), "text/plain").ok(),
            "text": route.brief,
            "extracted_notes": [],
            "finish": "stop",
            "complete": true,
        });
        let _ = commit_event(&self.dispatcher, child_id, "message.finalized", None, task, None, now);
        let run = json!({
            "run_id": run_id,
            "input_ids": [],
            "epoch_id": "ep-1",
            "tier": route.tier,
            "backend": route.provider_id,
            "model": route.model_id,
            "thinking": route.thinking,
            "budget_ref": harness_types::BlobRef::from_bytes(b"{}", "application/json"),
            "authorization_ref": "local",
        });
        let _ = commit_event(&self.dispatcher, child_id, "run.started", Some(run_id), run, None, now);
    }

    fn record_agy_end(
        &self,
        child_id: &str,
        run_id: &str,
        output: &std::result::Result<String, String>,
        streamed: &str,
        cancelled: bool,
        timed_out: bool,
    ) {
        let now = auth::now_ms();
        let complete = output.is_ok() && !timed_out;
        let record = |kind: &str, payload: Value| {
            let _ = commit_event(&self.dispatcher, child_id, kind, Some(run_id), payload, None, now);
        };
        let text = output.as_deref().unwrap_or(streamed);
        if !text.trim().is_empty() {
            let body = json!({
                "message_id": format!("msg_{run_id}"),
                "role": "assistant",
                "content_ref": self.store.put_blob(text.as_bytes(), "text/plain").ok(),
                "text": text,
                "extracted_notes": [],
                "finish": if cancelled { "cancelled" } else if !complete { "error" } else { "stop" },
                "complete": complete,
            });
            record("message.finalized", body);
        }
        let failure = output.as_ref().err().map(String::as_str);
        // The model stopped itself: that is the reason of the run, not an error.
        let blocker = failure.filter(|reason| {
            reason.starts_with(harness_runtime::RUN_FINISHED_REASON_BLOCKER_PREFIX)
                || reason.starts_with(harness_runtime::RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX)
        });
        let error = failure.filter(|_| blocker.is_none()).or(timed_out.then_some(CHILD_TIMED_OUT));
        if let Some(error) = error {
            let code = match (cancelled, timed_out) {
                (true, _) => "CANCELLED",
                (_, true) => "TIMEOUT",
                _ => "SUBAGENT_FAILED",
            };
            let error = json!({
                "code": code,
                "scope": "subagent",
                "session_id": child_id,
                "run_id": run_id,
                "message_key": error,
                "retryable": false,
                "terminal": true,
            });
            record("error.recorded", error);
        }
        let reason = match blocker {
            Some(reason) => reason,
            None if cancelled => "cancelled",
            None if timed_out => "timeout",
            None if failure.is_some() => "error",
            None => "completed",
        };
        let status = if cancelled {
            "cancelled"
        } else if !complete {
            "failed"
        } else {
            "succeeded"
        };
        let end = json!({"run_id": run_id, "status": status, "reason": reason, "pending_input_ids": []});
        let _ = persistence::commit_run_finished(&self.dispatcher, child_id, run_id, end, now);
    }

    /// Talks to the CLI until the child has its report. An input that arrives meanwhile starts another turn.
    async fn agy_turns(
        &self,
        dispatch: &api::Dispatch<'_>,
        run_id: &str,
        schema: &Value,
        partial_state: &Mutex<SubagentPartialState>,
        total_changes: &mut usize,
        resume_fallback_reason: &mut Option<String>,
    ) -> std::result::Result<String, String> {
        let (plan, route, cancel) = (dispatch.plan, &dispatch.route, &dispatch.cancel);
        let (registry, brief, thinking) = (&route.registry, &route.brief, route.thinking);
        let (child_id, provider_id, model_id) = (plan.child_id.as_str(), &route.provider_id, &route.model_id);
        let entry = registry.get_provider(provider_id).ok_or("subagent provider not registered")?;
        if entry.kind != "agy" {
            return Err("subagent provider route changed; retry the dispatch".into());
        }
        let system = match &route.fork {
            Some(fork) => fork.prefix.0.clone(),
            None => vec![
            "Handle only the self-contained TaskBrief. Return concise findings, evidence and a safe next step. Never repeat operations marked failed. Follow the parent session permission policy. Tool rationale is optional; use it to describe the purpose of the operation."
                .to_owned(),
            ],
        };
        let child_msg_id = format!("msg_{run_id}");
        registry.child_cache_start(PreparedRequest {
            session_id: SessionId::new(child_id),
            run_id: RunId::new(child_id),
            step_id: StepId::new("subagent-last"),
            provider_id: ProviderId::new(provider_id),
            model_id: model_id.clone(),
            tier: route.tier,
            thinking,
            quota_bucket_id: QuotaBucketId::new("subagent"),
            system_layers: system.clone(),
            messages: Vec::new(),
            tools_schema: schema.clone(),
            max_output_tokens: 2048,
        });
        let activity = registry.agy_mcp().tool_activity(child_id);
        let agy = registry.agy_bridge().ok_or("AGY bridge unavailable")?;
        let (endpoint, token, _) = registry.agy_mcp().session_env(child_id)?;
        let agy_model = registry.expand_wire_model(provider_id, &entry.kind, model_id, thinking);
        let catalog = match &route.fork {
            Some(fork) => registry.agy_mcp().pin_turn_tools(child_id, schema, fork.supports_effort)?,
            None => registry.agy_mcp().pin_tools(child_id, schema)?,
        };
        let (catalog, window) = registry.agy_mcp().pin_agy_window(
            child_id,
            catalog,
            run_id.to_owned(),
            self.store.clone(),
            self.dispatcher.clone(),
            registry.model_window(provider_id, model_id),
            false,
        );
        registry.agy_mcp().set_bridge_window(child_id, window.clone());
        // Interrupting a turn cancels its token, so every turn gets its own.
        let turn_env = |tool_cancel: CancellationToken| {
            registry.agy_mcp().set_turn_cancel(child_id, tool_cancel.clone());
            AgyMcpSessionEnv {
                catalog_id: Some(catalog.id.clone()),
                tool_definitions: catalog.tools.clone(),
                endpoint: endpoint.clone(),
                token: token.clone(),
                tool_cancel: Some(tool_cancel),
                on_turn_tool_cancel: None,
                tool_activity: registry.agy_mcp().tool_activity(child_id),
            }
        };

        let mut prompt_to_send = brief.clone();
        if let Some(resumed) = &plan.resumed {
            let has_live = agy.session_conversation_id(child_id).is_some();
            let restored = if has_live {
                true
            } else if let Some(persisted) =
                load_backend_resume(&self.store, &entry.kind, child_id).map_err(|e| e.to_string())?
            {
                agy.restore_conversation(child_id, &persisted)
            } else {
                false
            };
            if !restored {
                let summary = build_child_history_fallback_summary(&self.store, child_id, &resumed.legacy_events);
                if let Some(prompt) =
                    window.as_ref().map(|w| w.child_resume_prompt(brief, &summary)).transpose()?.flatten()
                {
                    prompt_to_send = prompt;
                } else if !summary.is_empty() {
                    prompt_to_send =
                        format!("[Resumed Subagent Context Fallback]\n{summary}\n\n[Follow-up Task]\n{brief}");
                }
                *resume_fallback_reason =
                    Some("native_agy_conversation_unavailable_reconstructed_from_history".to_owned());
            }
        }
        let (next_turn, mut inputs) = tokio::sync::mpsc::unbounded_channel();
        if let Some(run) = registry.subagent_runs.lock().expect("subagent runs").get_mut(child_id) {
            run.next_turn = Some(next_turn);
        }
        let part_failure = Arc::new(Mutex::new(None));
        let store_part = |kind: &str, text: &str| {
            let note = |failure: &Mutex<Option<String>>, error: String| {
                failure.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(error);
            };
            let failure = part_failure.clone();
            let payload = json!({"message_id": child_msg_id, "step_id": "step-1", "kind": kind, "text": text});
            let done = move |result: std::result::Result<(), harness_store::StoreError>| {
                if let Err(error) = result {
                    note(&failure, error.to_string());
                }
            };
            let queued = persistence::queue_event(&self.dispatcher, child_id, "message.part", run_id, payload, done);
            if let Err(error) = queued {
                note(&part_failure, error.to_string());
            }
        };
        let mut text = String::new();
        let mut persisted_resume_ref = false;
        // The CLI reads input only when a turn starts. An input that arrives meanwhile ends the turn
        // between two tool calls, and the next turn of the same conversation begins with it.
        let mut input: Option<quota_automation::child::NextTurnInput> = None;
        let stream_error = loop {
            let turn_cancel = cancel.child_token();
            let stream = agy
                .run_subagent_turn(
                    child_id,
                    child_id,
                    &agy_model,
                    self.workspace_root.to_string_lossy().into_owned(),
                    system.clone(),
                    &prompt_to_send,
                    Some(turn_env(turn_cancel.clone())),
                    turn_cancel,
                )
                .await
                .map_err(|e| e.to_string())?;
            if let Some(input) = input.take() {
                let _ = input.started.send(());
            }
            // The writer serves every session: merge waiting fragments and share their commits.
            let mut stream = ready_deltas::backend(stream);
            // Until the model answers, the conversation may not hold the task yet.
            let mut answering = false;
            let mut interrupted = false;
            let mut stream_error = None;
            loop {
                let event = tokio::select! {
                    event = stream.next() => match event {
                        Some(event) => event,
                        None => break,
                    },
                    Some(next) = inputs.recv(), if input.is_none() => {
                        input = Some(next);
                        continue;
                    }
                    _ = activity.wait_inactive(), if input.is_some() && answering && !interrupted => {
                        interrupted = true;
                        let run_id = RunId::new(child_id);
                        let _ = harness_providers::BackendControl::command(&*agy, harness_types::BackendCommand::Steer { run_id, text: String::new() }).await;
                        continue;
                    }
                };
                activity.touch();
                if !persisted_resume_ref {
                    if let Some(conv_id) = agy.session_conversation_id(child_id) {
                        checkpoints::persist_backend_resume(&self.store, &entry.kind, child_id, &conv_id, run_id);
                        persisted_resume_ref = true;
                    }
                }
                let event = match event {
                    Ok(event) => event,
                    Err(error) => {
                        stream_error = Some(error);
                        break;
                    }
                };
                answering |= matches!(event, BackendEvent::Model(_) | BackendEvent::AgyUsage { .. });
                match event {
                    BackendEvent::Model(ModelEvent::TextDelta { text: delta }) => {
                        // Stream the full answer; parent_report bounds the result and archives omitted bytes.
                        text.push_str(&delta);
                        partial_state.lock().expect("partial").push_delta(&delta);
                        store_part("text", &delta);
                    }
                    BackendEvent::Model(ModelEvent::ReasoningDelta { text: delta }) => store_part("reasoning", &delta),
                    BackendEvent::Model(ModelEvent::NativeItemCaptured { item }) if item.kind == "actual_model" => {
                        partial_state.lock().expect("partial").actual_model =
                            item.payload["model"].as_str().map(str::to_owned);
                    }
                    BackendEvent::AgyUsage { usage, turn_total } => {
                        let accepted = partial_state.lock().expect("partial").record_agy_usage(&usage, turn_total);
                        if accepted {
                            registry.child_cache_usage(child_id, &usage);
                        }
                    }
                    _ => {}
                }
            }
            let cut_for_input =
                interrupted && !cancel.is_cancelled() && matches!(stream_error, Some(ProviderError::Cancelled));
            let Some(next) = input.as_ref().filter(|_| cut_for_input) else { break stream_error };
            prompt_to_send = next.text.clone();
            partial_state.lock().expect("partial").next_turn();
            if !text.is_empty() {
                text.push_str("\n\n");
            }
        };
        let flushed = persistence::flush_queued_events(&self.dispatcher).await;
        let lost = part_failure.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(error) = lost.or_else(|| flushed.err().map(|e| e.to_string())) {
            persistence::record_stream_error(&self.dispatcher, child_id, run_id, "message.part", error).await;
        }
        if let Some(conv_id) = agy.session_conversation_id(child_id) {
            checkpoints::persist_backend_resume(&self.store, &entry.kind, child_id, &conv_id, run_id);
        }
        let mut blocker = None;
        for (_, _, result) in registry.agy_mcp().take_completed(child_id) {
            *total_changes += result.applied_file_changes;
            if blocker.is_none() {
                blocker = result.reported_stop().map(|(_, _, reason)| reason);
            }
        }
        if let Some(reason) = blocker {
            return Err(reason);
        }
        if let Some(error) = stream_error {
            return Err(error.to_string());
        }
        if text.is_empty() {
            Err("subagent returned no public answer".into())
        } else {
            Ok(text)
        }
    }
}
