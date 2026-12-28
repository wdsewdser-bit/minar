//! One tool call of a bridge, from the check of its rights to the reply.

use super::*;
use harness_runtime::OpenToolCall;
use window::WindowTurn;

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
    "ask_parent",
];

const QUEUED_INPUT_REFUSAL: &str = "QUEUED_USER_INPUT_WAITING: A newer user message is queued and waiting. Do not start additional tool calls; conclude your reply concisely now so the queued message can be delivered immediately.";
const QUEUED_INPUT_NOTE: &str = "[Harness] A newer user message is queued and waiting. Do not start additional tool calls; conclude this turn briefly now so the queued message can be delivered immediately.";

fn failed(output: impl Into<String>) -> Json<Value> {
    Json(json!({"ok": false, "is_error": true, "output": output.into()}))
}

fn text_block(text: impl Into<String>) -> Value {
    json!({"type": "text", "text": text.into()})
}

pub(super) async fn execute_mcp_tool(
    inner: &BridgeMcpInner,
    reg: &SessionMcpRegistration,
    headers: &HeaderMap,
    req: McpToolRequest,
    stable_id: Option<CallId>,
) -> McpHttpReply {
    let McpToolRequest { tool, arguments, call_id } = req;
    let open = match open_call(reg) {
        Ok(open) => open,
        Err(reason) => return (StatusCode::OK, failed(reason)),
    };
    let Some(mut rights) = authorize(inner, reg, headers, &tool) else {
        let reason = format!("CAPABILITY_UNSUPPORTED: tool '{tool}' is not exposed by harness MCP");
        return (StatusCode::BAD_REQUEST, failed(reason));
    };
    let Ok(call_id) = stable_id.map_or_else(|| new_call_id(inner, call_id), Ok) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, failed("Could not allocate unique tool call identity"));
    };
    let mut args = if arguments.is_null() { json!({}) } else { arguments };
    let cancel = reg.turn_cancel.lock().expect("turn_cancel").clone();
    let idle = reg.activity.idle_elapsed();
    let active = (tool != "job" || args["action"] == "wait").then(|| reg.activity.start());
    if reg.access.is_subagent && cancel.is_cancelled() {
        return (StatusCode::OK, failed("Subagent cancelled"));
    }
    let window = rights.window.cloned();
    if let Some(window) = &window {
        window.begin_client_call(idle).await;
    }
    let recorded_input = args.clone();
    let asks_for_window = rights.window_tool && tool == "context" && args["action"] == "new";
    let batch = match &window {
        Some(window) => window.hint_batch().await,
        None => None,
    };
    if let Some(batch) = &batch {
        reg.tool_runner.on_behavior_gate_sdk_batch(batch);
    }

    let answer = answer_by_server(inner, reg, &mut rights, &call_id, &tool, &mut args, &cancel).await;
    let (mut result, by_server) = match answer {
        Some(answer) => answer,
        None => (run_tool(reg, &rights, &call_id, &tool, args, cancel).await, false),
    };
    drop(active);
    if !by_server && tool == "run_code" && result.is_error && result.output.contains("TIMEOUT") {
        result.output.push_str(timeout_advice(reg));
    }
    watch_for_a_loop(reg, &tool, &recorded_input, &mut result);

    let window_id = match &window {
        Some(window) => Some(window.window_id().await),
        None => None,
    };
    let batch = window.as_deref().zip(batch.as_ref());
    let mut content = model_content(reg, &tool, &result, window_id.as_deref(), batch).await;
    if let Some(window) = &window {
        let detached = by_server && !rights.window_tool && !rights.team_tool;
        let receipts = window.finish_tool(&tool, recorded_input, &result, detached).await;
        content.extend(receipts.into_iter().map(text_block));
    }
    content.extend(notes_for_model(&result).map(text_block));
    if reg.access.team_child && tool == "read" && !result.is_error {
        content.extend(team::evidence_handle(reg, call_id.as_str()).map(text_block));
    }
    if !by_server || result.reported_stop().is_some() {
        keep_result(reg, call_id, tool, &result);
    }
    if let Some(news) = reg.team_news.clone() {
        content.extend(off_thread(move || news.next()).await.map(text_block));
    }
    if queued_input_waits(reg) {
        content.push(text_block(QUEUED_INPUT_NOTE));
    }
    close_call(reg, open);
    if let Some(window) = window.filter(|_| asks_for_window && !result.is_error) {
        content.extend(window.end_client_step(reg).await.map(text_block));
    }
    let reply =
        json!({"ok": !result.is_error, "is_error": result.is_error, "output": result.output, "content": content});
    (StatusCode::OK, Json(reply))
}

/// The command line of AGY has no batch boundary where a waiting message could go in: the server keeps it from
/// starting more tools instead. Bridges with a token per run have such a boundary, and children have no queue.
fn has_no_input_boundary(reg: &SessionMcpRegistration) -> bool {
    reg.scoped_token.is_none() && !reg.access.is_subagent
}

fn queued_input_waits(reg: &SessionMcpRegistration) -> bool {
    has_no_input_boundary(reg)
        && reg.input_control().is_some_and(|control| {
            let state = control.state();
            state.waiting && !state.steer && !state.hard_stopped
        })
}

/// Counts the call as open, so that a steer can tell a run that only generates from one that runs tools. `Err` says why
/// the run takes no more calls.
fn open_call(reg: &SessionMcpRegistration) -> Result<Option<OpenToolCall>, &'static str> {
    let Some(control) = reg.input_control() else { return Ok(None) };
    if queued_input_waits(reg) {
        return Err(QUEUED_INPUT_REFUSAL);
    }
    control.open_tool_call().map(Some).ok_or("NOT_STARTED: original run is no longer admitting tools")
}

fn close_call(reg: &SessionMcpRegistration, open: Option<OpenToolCall>) {
    let Some(open) = open.filter(|_| has_no_input_boundary(reg)) else { return };
    if open.finish_and_check_steered() {
        if let Some(turn) = &reg.turn_jobs {
            turn.stop_provider_step();
        }
    }
}

/// What a call may use besides the tools that every bridge has.
struct Rights<'a> {
    effort: Option<&'a EffortHandler>,
    /// The window of the turn, when the bridge works with the catalog that shows its tools.
    window: Option<&'a Arc<WindowTurn>>,
    window_tool: bool,
    team_tool: bool,
    deployer: Option<hot::Deployer>,
}

/// `None`: this session is not offered the tool. Everything is checked before anything of the call starts.
fn authorize<'a>(
    inner: &BridgeMcpInner,
    reg: &'a SessionMcpRegistration,
    headers: &HeaderMap,
    tool: &str,
) -> Option<Rights<'a>> {
    let access = &reg.access;
    let readonly = reg.tool_runner.readonly_tool_access();
    let catalog = headers.get("x-harness-mcp-catalog").and_then(|id| id.to_str().ok());
    let lists_effort = |id| {
        let mut catalogs = reg.catalogs.lock().expect("mcp catalogs");
        catalogs.get(id).is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "effort"))
    };
    let effort = reg
        .effort_handler
        .as_ref()
        .filter(|_| tool == "effort" && !access.is_subagent && readonly.is_none() && catalog.is_some_and(lists_effort));
    let external = readonly.is_none()
        && harness_tools::mcp::is_mcp_tool_name(tool)
        && reg.tool_runner.mcp_tools_schema().iter().any(|known| known["name"] == tool);
    let job = tool == "job" && readonly.is_none() && reg.turn_jobs.is_some();
    let window = reg.window.as_ref().filter(|window| catalog == Some(window.catalog.as_str()));
    let window_tool = window::tool(tool)
        && window.is_some_and(|turn| tool != window::MISTAKE_TOOL || reg.mistake_trial_allowed(turn.mistake_trial()));
    let team_tool = tool == "team" && (access.team_root || access.team_child);
    let deployer = hot::deployer_for(inner, reg, tool, headers);

    let known = ALLOWED_MCP_TOOLS.contains(&tool)
        || external
        || effort.is_some()
        || job
        || window_tool
        || team_tool
        || deployer.is_some();
    let switched_off = match tool {
        "browser" => !access.browser_enabled,
        "session_logs" => readonly != Some(true),
        "subagent" => access.disable_subagent || access.subagents_off,
        _ => false,
    };
    // A session that only reads may still use its window and its team, and a lead may start members.
    let closed_to_readers = !(team_tool || window_tool || access.team_lead && tool == "subagent")
        && readonly.is_some_and(|logs| {
            !matches!(tool, "run_code" | "report_blocker" | "report_safety_block" | "ask_parent")
                && !readonly_tool_allowed(tool, logs)
        });
    let allowed = known && !switched_off && !closed_to_readers;
    allowed.then_some(Rights { effort, window, window_tool, team_tool, deployer })
}

/// The bridges number their requests from one again after a restart, so their number alone does not name a call.
fn new_call_id(inner: &BridgeMcpInner, request: Option<String>) -> crate::Result<CallId> {
    let seq = inner.call_seq.fetch_add(1, Ordering::Relaxed);
    let nonce = auth::random_secret()?;
    Ok(CallId::new(format!("mcp_{nonce}_{}", request.unwrap_or_else(|| seq.to_string()))))
}

/// The calls that the server answers itself, and shells and scripts, which may go on as jobs. The flag is true when the
/// answer is not the result of a tool: such a call is not handed to the provider step as completed.
async fn answer_by_server(
    inner: &BridgeMcpInner,
    reg: &SessionMcpRegistration,
    rights: &mut Rights<'_>,
    call_id: &CallId,
    tool: &str,
    args: &mut Value,
    cancel: &CancellationToken,
) -> Option<(ToolExecResult, bool)> {
    if let Some(deployer) = rights.deployer.take() {
        return Some((hot::enqueue_deploy(deployer, &reg.session_id, args).await, true));
    }
    if rights.team_tool {
        let (reg, args) = (reg.clone(), args.clone());
        return Some((off_thread(move || team::execute(&reg, args)).await, true));
    }
    if let Some(window) = rights.window.filter(|_| rights.window_tool) {
        return Some((window.execute(reg, tool, args.clone()).await, true));
    }
    if tool == "job" {
        let Some(registry) = reg.tool_runner.bridge_job_registry() else {
            return Some((jobs::failure("Background jobs are unavailable"), true));
        };
        let (store, control) = (reg.image_store.as_ref(), reg.input_control().map(Arc::as_ref));
        let sid = &reg.session_id;
        let result =
            jobs::control_keyed_in_turn(store, sid, &registry, args, cancel.clone(), control, Some(call_id)).await;
        return Some((result, true));
    }
    let (runner, turn) = (reg.tool_runner.clone(), reg.turn_jobs.as_deref());
    jobs::dispatch(runner, turn, call_id, tool, args, cancel.clone(), inner.auto_after).await
}

async fn run_tool(
    reg: &SessionMcpRegistration,
    rights: &Rights<'_>,
    call_id: &CallId,
    tool: &str,
    args: Value,
    cancel: CancellationToken,
) -> ToolExecResult {
    if let Some(set_effort) = rights.effort {
        if cancel.is_cancelled() {
            return ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly("Turn cancelled") };
        }
        return set_effort(args).await;
    }
    // A shell or script of a child runs as a job of its turn, so that a hot switch can take it over.
    let owned = tool == "subagent" || (reg.access.is_subagent && matches!(tool, "bash" | "run_code"));
    match reg.turn_jobs.as_deref().filter(|_| owned) {
        Some(turn) => {
            reg.tool_runner.execute_in_turn(&turn.run_id(), call_id.clone(), tool.to_owned(), args, cancel).await
        }
        None => reg.tool_runner.execute(call_id.clone(), tool.to_owned(), args, cancel).await,
    }
}

/// The client runs its own tool loop, so nobody else sees that it repeats a call that fails.
fn watch_for_a_loop(reg: &SessionMcpRegistration, tool: &str, input: &Value, result: &mut ToolExecResult) {
    let mut failures = reg.failures.lock().expect("failed calls");
    harness_runtime::ToolFailureStreak::advise(&mut failures, tool, input, result);
}

fn timeout_advice(reg: &SessionMcpRegistration) -> &'static str {
    let can_background =
        reg.turn_jobs.is_some() && reg.tool_runner.bridge_job_registry().is_some_and(|jobs| jobs.has_durable_owner());
    if can_background {
        "\nThis is the hard timeout. For a shorter foreground wait without stopping execution, use foreground_wait_ms."
    } else {
        "\nThis is the hard timeout. Split longer work into shorter foreground calls."
    }
}

/// The result as the model reads it. Only this copy is changed: `output`, the history and a replay keep the original.
pub(super) async fn model_content(
    reg: &SessionMcpRegistration,
    tool: &str,
    result: &ToolExecResult,
    window_id: Option<&str>,
    batch: Option<(&WindowTurn, &(String, String))>,
) -> Vec<Value> {
    let (store, vision) = (reg.image_store.clone(), reg.vision);
    let content = if vision && !result.images.is_empty() {
        let result = result.clone();
        off_thread(move || crate::runtime_bridge::tool_images::mcp_content(store.as_ref(), &result, vision)).await
    } else {
        crate::runtime_bridge::tool_images::mcp_content(store.as_ref(), result, vision)
    };
    let mut content = content.unwrap_or_else(|error| vec![text_block(format!("TOOL_IMAGE_DELIVERY_FAILED: {error}"))]);
    if let Some((window, batch)) = batch {
        window.dedup_high_context_hint(batch, result, &mut content).await;
    }
    if tool == "run_code" {
        let text =
            content.first().and_then(|block| block["text"].as_str()).and_then(harness_tools::run_code_model_text);
        if let Some(text) = text {
            content[0]["text"] = json!(text);
        }
    }
    let shown = || reg.shown.lock().expect("shown lines");
    shown().enter(window_id);
    let text = content.first().and_then(|block| block["text"].as_str());
    let repeated = text.filter(|_| window_id.is_some() && !result.is_error).and_then(|text| shown().repeated(text));
    // These tools give what was drawn before word for word.
    let is_exact = window::tool(tool);
    let mut from_memory = false;
    if reg.text_pictures && !result.is_error && !is_exact {
        let rules;
        (content, rules) = off_thread(move || as_pictures(content)).await;
        if rules.is_empty() {
            from_memory = tool == "run_code" && shown().pictures;
        } else {
            let rules = shown().new_rules(rules);
            let pieces = content[0]["text"].as_str().unwrap_or_default();
            content[0]["text"] = json!([&[PICTURES_NOTE], &rules[..]].concat().join(" ") + pieces);
        }
    }
    if let Some(lines) = repeated.filter(|_| tool == "run_code") {
        content.push(text_block(already_shown(lines)));
    }
    if from_memory {
        content.push(text_block(WORK_FROM_MEMORY.to_owned()));
    }
    content
}

/// The text is there all the same: a model that has to ask for it once more pays more than the text costs.
fn already_shown(lines: usize) -> String {
    format!(
        "[harness] {lines} lines above were already shown in this window and have not changed since. What you have seen, \
         code and documents alike, you can work from; print only what is new to you."
    )
}

/// The first text of a result as pictures, if that is much cheaper, and the rules for reading them. Before the pictures
/// stand the pieces that go along as text. What the host says about a program stays text.
fn as_pictures(mut content: Vec<Value>) -> (Vec<Value>, Vec<&'static str>) {
    let Some(text) = content.first().and_then(|block| block["text"].as_str()) else { return (content, Vec::new()) };
    let is_note = |line: &str| line.starts_with("[run_code]") || line.starts_with("[harness_hint:");
    let body: usize = text.split_inclusive('\n').take_while(|line| !is_note(line)).map(str::len).sum();
    let Some(drawn) = crate::text_picture::draw(&text[..body]) else { return (content, Vec::new()) };
    let notes = text[body..].to_owned();
    let mut blocks = vec![text_block(drawn.pieces)];
    blocks.extend(
        drawn
            .pages
            .iter()
            .map(|page| json!({"type":"image","mimeType":"image/png","data":harness_providers::encode_base64(page)})),
    );
    if !notes.is_empty() {
        blocks.push(text_block(notes));
    }
    content.splice(..1, blocks);
    let mut rules = vec![WORK_FROM_PICTURES];
    rules.extend(drawn.rules);
    (content, rules)
}

const PICTURES_NOTE: &str = "The pictures below are the text of this result.";

/// The tool description says that an edit may be written from a picture seen long ago.
const WORK_FROM_PICTURES: &str = "Work from them as from text, also many steps later.";

/// The model recalls code from old pictures exactly, but out of habit it reads the file again before it edits, and stops
/// after a change to look at a result that its checks already passed. It leaves both only if it is told so right before
/// its next step, not beside the picture or in the tool description.
const WORK_FROM_MEMORY: &str = "[harness] Files shown earlier in this window, also as pictures, can be quoted exactly \
    from memory. Write the next edits from them now, without reading them again: if a file has changed, an old text \
    that no longer fits writes nothing, and the error shows the current lines. Let the same program run the checks \
    and, once they pass, take the step after them; a check that fails stops it there.";

/// What the host has to say about a result. The model wrote the reason of its own stop itself, and the output of a soft
/// reject says everything already.
fn notes_for_model(result: &ToolExecResult) -> impl Iterator<Item = String> + '_ {
    let says_it_all = result.is_behavior_soft_reject() || result.reported_stop().is_some();
    let notes = result.harness_notes.iter().filter(move |_| !says_it_all);
    notes.map(|(source, text)| harness_types::format_harness_note(source, text))
}

/// Hands the result to the provider step. A result that stops the run also ends the step.
fn keep_result(reg: &SessionMcpRegistration, call_id: CallId, tool: String, result: &ToolExecResult) {
    reg.completed.lock().expect("completed tools").push((call_id, tool, result.clone()));
    if result.reported_stop().is_none() {
        return;
    }
    let Some(turn) = &reg.turn_jobs else {
        reg.turn_cancel.lock().expect("turn_cancel").cancel();
        return;
    };
    match turn.input_control.as_ref().filter(|_| !reg.access.is_subagent && reg.scoped_token.is_some()) {
        // The Claude SDK reads this after it has the results of the tools, and yields at the end of the batch.
        Some(control) => {
            control.enqueue(false);
        }
        // The other bridges end the provider step; the turn of the session goes on.
        None => turn.stop_provider_step(),
    }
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
