//! One tool call of a bridge, from the check of its rights to the reply.

use super::*;

const ALLOWED_MCP_TOOLS: &[&str] = &[
    "read",
    "write",
    "edit",
    "glob",
    "grep",
    "bash",
    "subagent",
    "session_logs",
    "browser",
    "run_code",
    "report",
    "evidence_slice",
    "verify_targets",
    "patch_proof",
    "report_blocker",
    "report_safety_block",
];

pub(super) async fn execute_mcp_tool(
    inner: &BridgeMcpInner,
    reg: &SessionMcpRegistration,
    headers: &HeaderMap,
    req: McpToolRequest,
    stable_id: Option<CallId>,
) -> McpHttpReply {
    // Counted while open, so a steer can tell a run that is only generating from one that is running tools.
    // On non-scoped native bridges (AGY CLI), a queued user input also stops starting new tool calls cleanly.
    let agy_native_boundary = reg.scoped_token.is_none() && !reg.is_subagent;
    let open_call = match reg.turn_jobs.as_ref().and_then(|turn| turn.input_control.as_ref()) {
        Some(control) => {
            if agy_native_boundary {
                let state = control.state();
                if state.waiting && !state.steer && !state.hard_stopped {
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "ok": false,
                            "is_error": true,
                            "output": "QUEUED_USER_INPUT_WAITING: A newer user message is queued and waiting. Do not start additional tool calls; conclude your reply concisely now so the queued message can be delivered immediately."
                        })),
                    );
                }
            }
            match control.open_tool_call() {
                Some(open) => Some(open),
                None => {
                    return (
                        StatusCode::OK,
                        Json(
                            json!({"ok":false,"is_error":true,"output":"NOT_STARTED: original run is no longer admitting tools"}),
                        ),
                    )
                }
            }
        }
        None => None,
    };
    let readonly = reg.tool_runner.readonly_tool_access();
    let external_tool = readonly.is_none()
        && harness_tools::mcp::is_mcp_tool_name(&req.tool)
        && reg.tool_runner.mcp_tools_schema().iter().any(|tool| tool["name"] == req.tool);
    let effort = reg.effort_handler.as_ref().filter(|_| {
        req.tool == "effort"
            && !reg.is_subagent
            && readonly.is_none()
            && headers.get("x-harness-mcp-catalog").and_then(|id| id.to_str().ok()).is_some_and(|id| {
                reg.catalogs
                    .lock()
                    .expect("mcp catalogs")
                    .get(id)
                    .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "effort"))
            })
    });
    let job_control = req.tool == "job" && readonly.is_none() && reg.turn_jobs.is_some();
    let window = reg
        .window
        .as_ref()
        .filter(|w| headers.get("x-harness-mcp-catalog").and_then(|v| v.to_str().ok()) == Some(w.catalog.as_str()));
    let window_tool = window.filter(|turn| {
        window::tool(&req.tool) && (req.tool != window::MISTAKE_TOOL || reg.mistake_trial_allowed(turn.mistake_trial()))
    });
    let team_tool = req.tool == "team" && (reg.team_root || reg.team_child);
    let deploy = hot::deployer_for(inner, reg, &req.tool, headers);
    if !(ALLOWED_MCP_TOOLS.contains(&req.tool.as_str())
        || external_tool
        || effort.is_some()
        || job_control
        || window_tool.is_some()
        || team_tool
        || deploy.is_some())
        || (req.tool == "browser" && !reg.browser_enabled)
        || (req.tool == "session_logs" && readonly != Some(true))
        || (!team_tool
            && !(reg.team_lead && req.tool == "subagent")
            && window_tool.is_none()
            && readonly.is_some_and(|logs| {
                !matches!(req.tool.as_str(), "run_code" | "report_blocker" | "report_safety_block")
                    && !readonly_tool_allowed(&req.tool, logs)
            }))
        || ((reg.disable_subagent || reg.subagents_off) && req.tool == "subagent")
    // 子代理也可调用 report / Subagents may call report as well.
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "is_error": true,
                "output": format!("CAPABILITY_UNSUPPORTED: tool '{}' is not exposed by harness MCP", req.tool)
            })),
        );
    }

    let call_id = if let Some(id) = stable_id {
        id
    } else {
        // Legacy/ordinary adapters use short-lived JSON-RPC ids, which are not call identities.
        let seq = inner.call_seq.fetch_add(1, Ordering::Relaxed);
        let nonce = match auth::random_secret() {
            Ok(nonce) => nonce,
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"ok":false,"is_error":true,"output":"Could not allocate unique tool call identity"})),
                )
            }
        };
        CallId::new(format!("mcp_{nonce}_{}", req.call_id.unwrap_or_else(|| seq.to_string())))
    };
    let mut args = if req.arguments.is_null() { json!({}) } else { req.arguments };
    let cancel = reg.turn_cancel.lock().expect("turn_cancel").clone();
    let active = (req.tool != "job" || args["action"] == "wait").then(|| reg.activity.start());
    if reg.is_subagent && cancel.is_cancelled() {
        return (StatusCode::OK, Json(json!({"ok":false,"is_error":true,"output":"Subagent cancelled"})));
    }
    let history_input = window.map(|_| args.clone());
    let hint_batch = match window {
        Some(w) => w.hint_batch().await,
        None => None,
    };
    if let Some(batch) = &hint_batch {
        reg.tool_runner.on_behavior_gate_sdk_batch(batch);
    }
    let special = if let Some(deploy) = deploy {
        Some((hot::enqueue_deploy(deploy, &reg.session_id, &args).await, true))
    } else if team_tool {
        Some((team::execute(reg, args.clone()), true))
    } else if let Some(window) = window_tool {
        Some((window.execute(reg, &req.tool, args.clone()).await, true))
    } else if req.tool == "job" {
        let result = match reg.tool_runner.bridge_job_registry() {
            Some(registry) => {
                jobs::control_keyed_in_turn(
                    reg.image_store.as_ref(),
                    &reg.session_id,
                    &registry,
                    &args,
                    cancel.clone(),
                    reg.turn_jobs.as_ref().and_then(|turn| turn.input_control.as_deref()),
                    Some(&call_id),
                )
                .await
            }
            None => jobs::failure("Background jobs are unavailable"),
        };
        Some((result, true))
    } else {
        jobs::dispatch(
            reg.tool_runner.clone(),
            reg.turn_jobs.as_deref(),
            &call_id,
            &req.tool,
            &mut args,
            cancel.clone(),
            inner.auto_after,
        )
        .await
    };
    let was_special = special.as_ref().is_some_and(|(_, detached)| *detached);
    let mut exec_res = if let Some((result, _)) = special {
        result
    } else if let Some(set_effort) = effort {
        if cancel.is_cancelled() {
            ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly("Turn cancelled") }
        } else {
            set_effort(args).await
        }
    } else {
        // A shell or script of a child runs as a job of its turn, so that a hot switch can take it over.
        let owned = req.tool == "subagent" || (reg.is_subagent && matches!(req.tool.as_str(), "bash" | "run_code"));
        match reg.turn_jobs.as_deref().filter(|_| owned) {
            Some(turn) => {
                reg.tool_runner.execute_in_turn(&turn.run_id(), call_id.clone(), req.tool.clone(), args, cancel).await
            }
            None => reg.tool_runner.execute(call_id.clone(), req.tool.clone(), args, cancel).await,
        }
    };
    drop(active);
    if !was_special && req.tool == "run_code" && exec_res.is_error && exec_res.output.contains("TIMEOUT") {
        let can_background = reg.turn_jobs.is_some()
            && reg.tool_runner.bridge_job_registry().is_some_and(|jobs| jobs.has_durable_owner());
        exec_res.output.push_str(if can_background {
            "\nThis is the hard timeout. For a shorter foreground wait without stopping execution, use foreground_wait_ms."
        } else {
            "\nThis is the hard timeout. Split longer work into shorter foreground calls."
        });
    }
    let mut content =
        match crate::runtime_bridge::tool_images::mcp_content(reg.image_store.as_ref(), &exec_res, reg.vision) {
            Ok(content) => content,
            Err(error) => vec![json!({"type":"text","text":format!("TOOL_IMAGE_DELIVERY_FAILED: {error}")})],
        };
    if let (Some(window), Some(batch)) = (window, hint_batch.as_ref()) {
        window.dedup_high_context_hint(batch, &exec_res, &mut content).await;
    }
    // Only the model's copy changes; `output`, history and replay keep the JSON.
    if req.tool == "run_code" {
        if let Some(text) =
            content.first().and_then(|block| block["text"].as_str()).and_then(harness_tools::run_code_model_text)
        {
            content[0]["text"] = json!(text);
        }
    }
    if let (Some(window), Some(input)) = (window, history_input) {
        for line in
            window.finish_tool(&req.tool, input, &exec_res, was_special && window_tool.is_none() && !team_tool).await
        {
            content.push(json!({"type":"text","text":line}));
        }
    }
    if reg.team_child && req.tool == "read" && !exec_res.is_error {
        if let Some(handle) = team::evidence_handle(reg, call_id.as_str()) {
            content.push(json!({"type":"text","text":handle}));
        }
    }
    if !was_special {
        reg.completed.lock().expect("completed tools").push((call_id, req.tool, exec_res.clone()));
        if exec_res.reported_stop().is_some() {
            if let Some(turn) = &reg.turn_jobs {
                if let Some(control) =
                    turn.input_control.as_ref().filter(|_| !reg.is_subagent && reg.scoped_token.is_some())
                {
                    // The Claude SDK reads this after receiving the tool results and yields at the batch boundary.
                    control.enqueue(false);
                } else {
                    // Legacy / AGY bridges stop the provider step without cancelling the owning actor turn.
                    turn.stop_provider_step();
                }
            } else {
                reg.turn_cancel.lock().expect("turn_cancel").cancel();
            }
        }
    }
    if agy_native_boundary {
        if let Some(turn) = &reg.turn_jobs {
            if let Some(control) = turn.input_control.as_ref() {
                let state = control.state();
                if state.waiting && !state.steer && !state.hard_stopped {
                    content.push(json!({
                        "type": "text",
                        "text": "[Harness] A newer user message is queued and waiting. Do not start additional tool calls; conclude this turn briefly now so the queued message can be delivered immediately."
                    }));
                }
            }
        }
        if let Some(open) = open_call {
            if open.finish_and_check_steered() {
                if let Some(turn) = &reg.turn_jobs {
                    turn.stop_provider_step();
                }
            }
        }
    } else {
        drop(open_call);
    }

    (
        StatusCode::OK,
        Json(json!({
            "ok": !exec_res.is_error,
            "is_error": exec_res.is_error,
            "output": exec_res.output,
            "content": content,
        })),
    )
}

pub(crate) fn command_summary(name: &str, args: &Value) -> Option<String> {
    let text = match name {
        "bash" | "h.bash" => args["cmd"].as_str(),
        "run_code" => args["code"].as_str(),
        _ => args["path"].as_str(),
    }?;
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut chars = line.chars().filter(|c| !c.is_control());
    let mut summary: String = chars.by_ref().take(120).collect();
    if chars.next().is_some() || text.lines().count() > 1 {
        summary.push('…');
    }
    Some(summary)
}
