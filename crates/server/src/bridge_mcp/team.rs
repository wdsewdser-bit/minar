use super::{authorized_session, BridgeMcpInner, McpHttpReply, SessionMcpRegistration};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    Json,
};
use harness_runtime::actor::ToolExecResult;
use harness_store::{team, Store, StoreError};
use serde_json::{json, Value};
use std::sync::Arc;

pub(crate) fn ultra_enabled(store: &Store, sid: &str) -> bool {
    store.read_with(|db| Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND json_type(settings_json,'$.ultra')='true' AND COALESCE(json_extract(features_json,'$.enable_subagents'),1)<>0)",
        [sid], |r| r.get(0),
    )?)).unwrap_or(false)
}

pub(crate) fn card_spec(task: &str, input: &Value, workspace: &std::path::Path) -> Result<team::TeamCardSpec, String> {
    let needs = match input.as_object().ok_or("team_card must be an object")?.get("needs") {
        None => None,
        Some(value) => {
            let name = |field: &str| {
                value[field]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .ok_or("team_card.needs requires a producer and a key")
            };
            let mut paths = Vec::new();
            if let Some(list) = value.get("paths") {
                for path in list.as_array().ok_or("needs.paths must be an array of file paths")? {
                    let path = path.as_str().ok_or("needs.paths must contain file paths")?;
                    let resolved =
                        harness_tools::files::resolve_workspace_path(workspace, path).map_err(|e| e.to_string())?;
                    if resolved.abs.is_dir() {
                        return Err("needs.paths must name files, not directories".into());
                    }
                    paths.push(resolved.display);
                }
            }
            Some(team::TeamNeed { producer: name("producer")?, key: name("key")?, paths })
        }
    };
    let acceptance = match input.get("acceptance") {
        None => None,
        Some(value) => {
            let mut acceptance =
                serde_json::from_value::<team::TeamAcceptance>(value.clone()).map_err(|e| e.to_string())?;
            match &mut acceptance {
                team::TeamAcceptance::NamedTest { command, cwd, exact_pytest } => {
                    let resolved =
                        harness_tools::files::resolve_workspace_path(workspace, cwd).map_err(|e| e.to_string())?;
                    if !resolved.abs.is_dir() {
                        return Err("Named test needs a non-empty command and an existing workspace cwd".into());
                    }
                    *cwd = resolved.display;
                    if let Some(exact) = exact_pytest {
                        if !command.is_empty() || exact.proof_paths.is_empty() || exact.proof_paths.len() > 64 {
                            return Err("Exact pytest requires 1-64 proof_paths and no shell command".into());
                        }
                        for path in &exact.proof_paths {
                            if path.trim().is_empty()
                                || std::path::Path::new(path).has_root()
                                || std::path::Path::new(path)
                                    .components()
                                    .any(|c| matches!(c, std::path::Component::Prefix(_)))
                            {
                                return Err("Exact pytest proof_paths must be workspace-relative".into());
                            }
                            harness_tools::files::resolve_workspace_path(workspace, path).map_err(|e| e.to_string())?;
                        }
                        exact.frozen_fixtures = harness_tools::exact_pytest_fixtures(workspace, cwd, &exact.targets)
                            .map_err(|e| e.to_string())?;
                        // The legacy views display a command label; the exact
                        // profile below, not this label, is authoritative.
                        *command = format!("pytest · {} exact case(s)", exact.targets.len());
                    } else if command.trim().is_empty() {
                        return Err("Named test needs a non-empty command and an existing workspace cwd".into());
                    }
                }
                team::TeamAcceptance::Judgment { criterion } if criterion.trim().is_empty() => {
                    return Err("Judgment needs a non-empty criterion".into());
                }
                _ => {}
            }
            Some(acceptance)
        }
    };
    Ok(team::TeamCardSpec { task: task.to_owned(), needs, acceptance })
}

fn card_definition() -> Value {
    json!({
        "type":"object",
        "description":"Opt a background fresh Claude SDK or native API child into the team. Copy any producer name from team.read. Freeze a check before dispatch.",
        "properties":{
            "needs":{"type":"object","properties":{"producer":{"type":"string"},"key":{"type":"string"},"paths":{"type":"array","items":{"type":"string"},"description":"Exact workspace-relative contract files this consumer depends on. Applied writes by the named producer trigger a reread notice; use post_fact to explain why."}},"required":["producer","key"],"additionalProperties":false},
            "acceptance":{"oneOf":[
                {"type":"object","properties":{"kind":{"const":"named_test"},"command":{"type":"string"},"cwd":{"type":"string"}},"required":["kind","command","cwd"],"additionalProperties":false},
                {"type":"object","properties":{"kind":{"const":"named_test"},"cwd":{"type":"string"},"exact_pytest":{
                    "type":"object","description":"Optional strict acceptance; use existing owner pytest fixtures and bind implementation/config files. No shell command.",
                    "properties":{"targets":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":64},
                        "proof_paths":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":64}},
                    "required":["targets","proof_paths"],"additionalProperties":false}},"required":["kind","cwd","exact_pytest"],"additionalProperties":false},
                {"type":"object","properties":{"kind":{"const":"judgment"},"criterion":{"type":"string"}},"required":["kind","criterion"],"additionalProperties":false}
            ]}
        },
        "additionalProperties":false
    })
}

fn dispatch_schema(dispatch: &mut Value, schema: &str, lead: bool, active_card: bool) {
    if lead && !active_card {
        dispatch["description"] = json!("Read the completed lead's existing member results. Use action:list; new dispatches require an active lead card.");
        dispatch[schema] = json!({"type":"object","properties":{"action":{"const":"list"}},"required":["action"],"additionalProperties":false});
        return;
    }
    dispatch[schema]["properties"]["team_card"] = card_definition();
    dispatch[schema]["properties"]["kind"] = if lead {
        json!({"type":"string","enum":["one_shot","resident"],
            "description":"Fresh team member kind. Defaults to one_shot. A resident stays attached to your card until acceptance or stop; resume it with a new task, omitting route overrides."})
    } else {
        json!({"type":"string","enum":["lead","one_shot","review"],
            "description":"Optional fresh team card kind. Leads, not the main session, dispatch residents. Omit for resume."})
    };
    if lead {
        dispatch["description"] = json!("Dispatch a fresh background team member with kind one_shot or resident and context fresh. Pass team_card to set acceptance or a dependency. Use list to recover results. Resume your existing member by name or ID without kind. Members cannot dispatch.");
    }
}

pub(super) fn extend_catalog(tools: &mut Vec<Value>, lead: bool, active_card: bool) {
    if lead && !tools.iter().any(|tool| tool["name"] == "subagent") {
        tools.push(super::mcp_definition(&harness_types::features::subagent_tool_schema()));
        super::advertise_subagent_rollover_budget(tools, "inputSchema");
    }
    if let Some(dispatch) = tools.iter_mut().find(|tool| tool["name"] == "subagent") {
        dispatch_schema(dispatch, "inputSchema", lead, active_card);
    }
}

pub(crate) fn extend_native_schema(schema: &mut Value, root: bool, child: bool, lead: bool) {
    let Some(tools) = schema["tools"].as_array_mut() else {
        return;
    };
    if root || lead {
        if lead && !tools.iter().any(|tool| tool["name"] == "subagent") {
            tools.push(harness_types::features::subagent_tool_schema());
            super::advertise_subagent_rollover_budget(tools, "parameters");
        }
        if let Some(dispatch) = tools.iter_mut().find(|tool| tool["name"] == "subagent") {
            dispatch_schema(dispatch, "parameters", lead, child);
        }
    }
    if (root || child) && !tools.iter().any(|tool| tool["name"] == "team") {
        let mut definition = tool_definition(child, child && lead);
        let inputs = definition["inputSchema"].take();
        definition.as_object_mut().unwrap().remove("inputSchema");
        definition["parameters"] = inputs;
        tools.push(definition);
    }
}

pub(super) fn tool_definition(child: bool, lead: bool) -> Value {
    let actions = if lead {
        json!(["read", "post_fact", "ask", "decide", "accept"])
    } else if child {
        json!(["read", "post_fact", "ask", "decide"])
    } else {
        json!(["read", "ask", "decide", "accept"])
    };
    let schema = json!({"type":"object","properties":{
        "action":{"enum":actions},
        "card":{"type":"string","description":"Card name from team.read; ask defaults to your own card."},
        "owner":{"type":"string","description":"For ask, a card name from team.read or 'owner' for the direct owner."},
        "question":{"type":"integer","description":"Question sequence from the board or the delivered question."},
        "key":{"type":"string","description":"For post_fact, omit when there is only one declared contract."},
        "text":{"type":"string","description":"Fact, question or decision text."},
        "evidence":{"type":"string","description":"Exact Evidence handle printed after a successful read. Pass with read to inspect the artifact, or accept to accept a judgment card."}
    },"required":["action"],"additionalProperties":false});
    json!({"name":"team","description":"Read Ultra cards, publish facts, or ask and decide a specific question. Owners can accept judgment deliverables from current-job artifact evidence. Reading never marks updates as delivered.","inputSchema":schema})
}

fn failure(error: impl std::fmt::Display) -> ToolExecResult {
    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(error.to_string()) }
}

pub(super) fn execute(reg: &SessionMcpRegistration, args: Value) -> ToolExecResult {
    let Some(store) = reg.image_store.as_ref() else {
        return failure("Team store unavailable");
    };
    let run = reg.turn_jobs.as_ref().map(|turn| turn.run_id().to_string()).unwrap_or_default();
    execute_action(
        store,
        reg.team_dispatcher.as_ref(),
        &reg.session_id,
        &run,
        reg.access.team_root,
        reg.access.team_child,
        reg.access.team_lead,
        args,
    )
}

pub(crate) fn execute_for_actor(
    store: &Store,
    dispatcher: &crate::Dispatcher,
    sid: &str,
    run: &str,
    args: Value,
) -> ToolExecResult {
    let child = store.read_with(|db| team::team_for_child(db, sid)).ok().flatten().is_some();
    let root = !child && ultra_enabled(store, sid);
    let lead = child && store.read_with(|db| team::kind_for_card(db, sid)).ok().flatten() == Some(team::TeamKind::Lead);
    execute_action(store, Some(dispatcher), sid, run, root, child, lead, args)
}

fn execute_action(
    store: &Store,
    dispatcher: Option<&crate::Dispatcher>,
    sid: &str,
    run: &str,
    root: bool,
    child: bool,
    lead: bool,
    args: Value,
) -> ToolExecResult {
    if !root && !child {
        return failure("No active Ultra card or board");
    }
    let action = args["action"].as_str().unwrap_or("").to_owned();
    if action == "read" {
        let result = store.read_with(|db| {
            if let Some(handle) = args["evidence"].as_str() {
                let id = team::resolve_for_actor(db, sid, root, args["card"].as_str())?;
                return team::read_artifact(db, sid, &id, handle);
            }
            if child {
                let team_id = team::team_for_child(db, sid)?
                    .ok_or_else(|| StoreError::InvalidArgument("No Ultra card".into()))?;
                team::read_board(db, &team_id, sid)
            } else {
                team::read_root(db, sid, run)
            }
        });
        return match result {
            Ok(v) => ToolExecResult::ok_readonly(v.to_string()),
            Err(e) => failure(e),
        };
    }

    let actor = sid.to_owned();
    let result = store.write_with(move |tx, _| {
        let bad = |text: &str| StoreError::InvalidArgument(text.into());
        let text = || {
            args["text"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| bad("This action requires text"))
        };
        let card = || team::resolve_for_actor(tx, &actor, root, args["card"].as_str());
        let (value, card_id) = match action.as_str() {
            "post_fact" if child => {
                let key = args["key"].as_str().map(str::trim).filter(|s| !s.is_empty());
                let evidence = match args.get("evidence") {
                    None => None,
                    Some(value) => {
                        let seq = value
                            .as_str()
                            .and_then(|handle| {
                                let (seq, _) = handle.strip_prefix('e')?.split_once('-')?;
                                let seq = seq.parse::<i64>().ok()?;
                                (handle == team::evidence_handle(&actor, seq)).then_some(seq)
                            })
                            .ok_or_else(|| bad("Use the exact Evidence handle printed after read, or omit evidence"))?;
                        let valid: bool = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq=?2 AND type='tool.state'
                             AND json_extract(payload_json,'$.name')='read'
                             AND json_extract(payload_json,'$.state')='completed')",
                            (&actor, seq),
                            |r| r.get(0),
                        )?;
                        if !valid {
                            return Err(bad("Evidence handle is not a successful read from this child"));
                        }
                        Some(seq)
                    }
                };
                (team::post_fact(tx, &actor, key, text()?, evidence)?, actor.clone())
            }
            "ask" => {
                let id = card()?;
                let owner =
                    args["owner"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad("Name a question owner"))?;
                let direct = team::owner_for_card(tx, &id)?.ok_or_else(|| bad("No direct owner for this card"))?;
                let owner = if owner == "owner" || owner == direct {
                    direct
                } else {
                    let board: String =
                        tx.query_row("SELECT team FROM team_cards WHERE child=?1", [&id], |row| row.get(0))?;
                    team::resolve_card(tx, &board, owner, &actor)?
                        .ok_or_else(|| bad("Choose a question owner from team.read"))?
                };
                (team::ask(tx, &actor, &id, &owner, text()?)?, id)
            }
            "decide" => {
                let question = args["question"].as_i64().ok_or_else(|| bad("Choose a question from team.read"))?;
                let value = team::decide(tx, &actor, question, text()?)?;
                let id = value["card"].as_str().unwrap_or(&actor).to_owned();
                (value, id)
            }
            "accept" if root || lead => {
                let id = team::resolve_for_actor(tx, &actor, true, args["card"].as_str())?;
                (team::accept(tx, &actor, &id, args["evidence"].as_str().unwrap_or(""))?, id)
            }
            _ => return Err(bad("Unsupported team action for this session")),
        };
        let owner = if root { Some(actor) } else { team::owner_for_card(tx, &card_id)? };
        Ok((value, owner))
    });
    match result {
        Ok((value, owner)) => {
            if let (Some(dispatcher), Some(owner)) = (dispatcher, owner) {
                crate::runtime_bridge::observe_event(
                    dispatcher,
                    &owner,
                    "team.changed",
                    None,
                    json!({}),
                    None,
                    crate::auth::now_ms(),
                );
            }
            ToolExecResult::ok_readonly(value.to_string())
        }
        Err(error) => failure(error),
    }
}

pub(super) fn evidence_handle(reg: &SessionMcpRegistration, call_id: &str) -> Option<String> {
    evidence_for_actor(reg.image_store.as_ref()?, &reg.session_id, reg.team_job.as_deref()?, call_id)
}

pub(crate) fn evidence_for_actor(store: &Store, sid: &str, job: &str, call_id: &str) -> Option<String> {
    let seq = store
        .read_with(|db| {
            Ok(db.query_row(
                "SELECT (SELECT seq FROM event WHERE stream_id=?1 AND type='tool.state'
             AND json_extract(payload_json,'$.call_id')=?2 AND json_extract(payload_json,'$.name')='read'
             AND json_extract(payload_json,'$.state')='completed' ORDER BY seq DESC LIMIT 1)",
                (sid, call_id),
                |r| r.get::<_, Option<i64>>(0),
            )?)
        })
        .ok()
        .flatten()?;
    let handle = team::evidence_handle(sid, seq);
    let (sid, job) = (sid.to_owned(), job.to_owned());
    store
        .write_with(move |tx, _| team::register_read(tx, &sid, &job, seq))
        .ok()?
        .then(|| format!("Evidence handle: {handle}"))
}

pub(super) async fn delivery(
    State(inner): State<Arc<BridgeMcpInner>>,
    headers: HeaderMap,
    Json(args): Json<Value>,
) -> McpHttpReply {
    let reg = match authorized_session(&inner, &headers) {
        Ok(reg) => reg,
        Err(reply) => return reply,
    };
    let Some(store) = reg.image_store.filter(|_| reg.access.team_child || reg.access.team_root) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error":"No active Ultra child"})));
    };
    let sid = reg.session_id;
    let result = match (args["op"].as_str(), args["through"].as_i64()) {
        (Some(op @ ("offer" | "offer_window")), _) => store
            .read_with(|db| if op == "offer_window" { team::offer_window(db, &sid) } else { team::offer(db, &sid) })
            .map(|offer| {
                offer.map_or_else(|| json!({"through":null,"text":""}), |o| json!({"through":o.through,"text":o.text}))
            }),
        (Some("sent"), Some(through)) if through > 0 => {
            store.write_with(move |tx, _| team::advance(tx, &sid, through)).map(|()| json!({}))
        }
        _ => return (StatusCode::BAD_REQUEST, Json(json!({"error":"Expected offer or sent with through"}))),
    };
    match result {
        Ok(data) => (StatusCode::OK, Json(data)),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":error.to_string()}))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ultra_contract_paths_bind_as_workspace_relative_journal_paths() {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("types.ts"), "").unwrap();
        let absolute = workspace.path().join("types.ts");
        let input = json!({"needs":{"producer":"ui","key":"ui-shell","paths":[absolute,"./settings.ts"]}});
        let card = card_spec("Use contract", &input, workspace.path()).unwrap();
        assert_eq!(card.needs.unwrap().paths, ["types.ts", "settings.ts"]);
        assert!(card_spec(
            "Use contract",
            &json!({"needs":{"producer":"ui","key":"ui-shell","paths":["../elsewhere.ts"]}}),
            workspace.path()
        )
        .is_err());
        assert!(card_spec(
            "Use contract",
            &json!({"needs":{"producer":"ui","key":"ui-shell","paths":["."]}}),
            workspace.path()
        )
        .is_err());
    }
}
