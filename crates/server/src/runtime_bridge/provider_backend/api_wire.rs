//! What the API channels share: the tools of a request, how it is sent, and the record of its system prompt.

use super::*;
use harness_providers::keeper_http::{with_native_stream_context, NativeStreamContext};

/// The tools of a channel whose tool loop runs in the actor. A child keeps the prefix it inherited.
pub(super) async fn prepare_tools(
    step: &Step,
    request: &mut PreparedRequest,
    stable_prefix: &mut Option<StableDeveloperPrefix>,
) {
    let (sid, bridge_mcp) = (&step.ids.session, &step.plan.bridge_mcp);
    if step.child.is_none() {
        prepare_native_tools(request, bridge_mcp.supports_native_jobs(sid));
    }
    if let Some(store) = step.store() {
        let turn = crate::bridge_mcp::window::WindowTurn::automatic(
            String::new(),
            sid.clone(),
            step.ids.run.clone(),
            store.clone(),
            step.plan.dispatcher.clone(),
            step.context_window(),
        )
        .with_mistake_trial(machine_mistake_notes_enabled(store));
        let features = session_features(store, sid).ok().flatten();
        bridge_mcp.bind_api_window(sid, &mut request.tools_schema, turn, features.as_ref());
    }
    if step.plan.channel != ChannelKind::AgyGateway {
        join_team(step, request);
    }
    if step.child.is_none() {
        let kept = match request.tools_schema["tools"].as_array() {
            Some(made) => step.keep_tools(made).await,
            None => None,
        };
        if let Some(tools) = kept {
            request.tools_schema["tools"] = Value::Array(tools);
        }
        sync_native_tool_surface(request, stable_prefix);
    }
}

/// Gives a member of an Ultra team its tools. An Ultra session may start on an API tier on purpose.
fn join_team(step: &Step, request: &mut PreparedRequest) {
    let root = step.ultra_root;
    let member = step.child.as_ref().is_some_and(|child| child.native_team);
    let lead = step.child.as_ref().is_some_and(|child| child.team_lead);
    step.plan.bridge_mcp.update_access(&step.ids.session, |access| {
        (access.team_root, access.team_child, access.team_lead) = (root, member, lead)
    });
    crate::bridge_mcp::team::extend_native_schema(&mut request.tools_schema, root, member, lead);
}

/// Names the tools that were bound after the prompt was assembled (window, jobs, team), as the bridges do.
/// The stable developer prefix is verified by its content, so it is captured again over the same layers.
fn sync_native_tool_surface(request: &mut PreparedRequest, stable_prefix: &mut Option<StableDeveloperPrefix>) {
    let Some(tools) = request.tools_schema["tools"].as_array() else { return };
    let standing = stable_prefix
        .as_ref()
        .and_then(|prefix| prefix.split_verified(&request.system_layers))
        .map(|(standing, _)| standing.len());
    harness_context::apply_bridge_tool_surface(&mut request.system_layers, tools);
    if let Some(count) = standing {
        *stable_prefix = StableDeveloperPrefix::capture(&request.system_layers[..count]);
    }
}

fn prepare_native_tools(request: &mut PreparedRequest, jobs_available: bool) {
    let classic = request.tools_schema["mode"] == "classic_tools";
    if let Some(tools) = request.tools_schema["tools"].as_array_mut() {
        if classic {
            // Drop legacy stubs; the session window installs the executable history schema below.
            tools.retain(|tool| {
                tool["name"].as_str().is_some_and(|name| {
                    matches!(
                        name,
                        "effort" | "subagent" | "report" | "report_blocker" | "report_safety_block" | "ask_parent"
                    ) || is_supported_gateway_tool(name)
                        || harness_tools::mcp::is_mcp_tool_name(name)
                })
            });
        }
        crate::bridge_mcp::advertise_subagent_rollover_budget(tools, "parameters");
        if jobs_available {
            crate::bridge_mcp::jobs::extend_catalog(tools, "parameters");
        }
    }
}

impl Step {
    /// Sends a prepared request. With a keeper the answer runs through it and survives a hot switch.
    pub(super) async fn send(
        &self,
        provider: Arc<dyn RequestProvider>,
        wire: harness_types::WireRequest,
        cancel: CancellationToken,
    ) -> StepResult<ModelStream> {
        let retries = make_retry_observer(
            self.plan.dispatcher.clone(),
            self.ids.session.clone(),
            self.ids.run.clone(),
            self.ids.step.clone(),
            self.identity.provider_id.clone(),
            self.identity.model_id.clone(),
        );
        let answer = harness_providers::stream::with_retry_observer(retries, provider.start(wire, cancel));
        let Some(client) = self.plan.keeper_http.clone().filter(|_| !self.plan.persistent) else {
            return answer.await;
        };
        let context = NativeStreamContext {
            session_id: self.ids.session.clone(),
            run_id: self.ids.run.clone(),
            client,
            tracker: Arc::clone(&self.plan.native_streams),
            agy_gen_id: None,
        };
        with_native_stream_context(context, answer).await
    }

    /// Stores the system prompt that a request carried, unless the last stored one is the same.
    pub(super) async fn record_prompt(&self, prompt: Option<String>) -> StepResult<()> {
        let (Some(store), Some(prompt)) = (self.store(), prompt) else {
            return Ok(());
        };
        let (reader, sid) = (store.clone(), self.ids.session.clone());
        let changed = crate::blocking(move || {
            let hash = harness_types::BlobRef::from_bytes(prompt.as_bytes(), "text/plain").blake3;
            let previous: Option<String> = reader.read_with(|db| {
                use rusqlite::OptionalExtension;
                Ok(db.query_row("SELECT json_extract(payload_json,'$.prompt_hash') FROM event WHERE stream_id=?1 AND type='system.prompt' ORDER BY seq DESC LIMIT 1", [sid], |r| r.get(0)).optional()?)
            })?;
            if previous.as_deref() == Some(hash.as_str()) {
                return Ok(None);
            }
            Ok(Some(reader.put_blob(prompt.as_bytes(), "text/plain")?))
        });
        let saved = match changed.await {
            Ok(Some(blob)) => {
                let payload = json!({"prompt_hash":blob.blake3,"output_ref":blob,"step_id":self.ids.step});
                let (dispatcher, ids) = (&self.plan.dispatcher, &self.ids);
                persistence::commit_stream_event(dispatcher, &ids.session, "system.prompt", &ids.run, payload).await
            }
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        saved.map_err(|e| ProviderError::Protocol { message: format!("system prompt was sent but not saved: {e}") })
    }
}
