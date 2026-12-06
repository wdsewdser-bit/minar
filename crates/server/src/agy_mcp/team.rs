use super::{authorized_session, AgyMcpInner, McpHttpReply, SessionMcpRegistration};
use axum::{extract::State, http::{HeaderMap, StatusCode}, Json};
use harness_runtime::actor::ToolExecResult;
use harness_store::{team, Store, StoreError};
use serde_json::{json, Value};
use std::sync::Arc;

pub(crate) fn ultra_enabled(store: &Store, sid: &str) -> bool {
    store.read_with(|db| Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND json_type(settings_json,'$.ultra')='true')",
        [sid], |r| r.get(0),
    )?)).unwrap_or(false)
}

pub(crate) fn card_spec(task: &str, input: &Value) -> Result<team::TeamCardSpec, &'static str> {
    let needs = match input.as_object().ok_or("team_card must be an object")?.get("needs") {
        None => None,
        Some(value) => {
            let name = |field: &str| value[field].as_str().map(str::trim).filter(|s| !s.is_empty())
                .map(str::to_owned).ok_or("team_card.needs requires a producer and a key");
            Some(team::TeamNeed { producer: name("producer")?, key: name("key")? })
        }
    };
    Ok(team::TeamCardSpec { task: task.to_owned(), needs })
}

pub(super) fn extend_catalog(tools: &mut [Value]) {
    if let Some(dispatch) = tools.iter_mut().find(|tool| tool["name"] == "subagent") {
        dispatch["inputSchema"]["properties"]["team_card"] = json!({
            "type":"object",
            "description":"Opt this background fresh Claude child into the Ultra team's cards. Use {} for a producer. For a consumer, set needs once from naming on team.read.",
            "properties":{"needs":{"type":"object","properties":{"producer":{"type":"string"},"key":{"type":"string"}},"required":["producer","key"],"additionalProperties":false}},
            "additionalProperties":false
        });
    }
}

pub(super) fn tool_definition(child: bool) -> Value {
    let mut schema = json!({"type":"object","properties":{"action":{"enum":["read"]}},"required":["action"],"additionalProperties":false});
    if child {
        schema["properties"] = json!({
            "action":{"enum":["read","post_fact"]},
            "key":{"type":"string","description":"Omit for a uniquely declared contract; otherwise copy its key from team.read."},
            "text":{"type":"string","description":"The interface change or decision the dependent needs (post_fact only)."},
            "evidence":{"type":"string","description":"Optional exact Evidence handle printed after a successful read. Omit if unavailable."}
        });
    }
    json!({"name":"team","description":"Read this Ultra team's cards or publish a fact to a dependent. Read does not acknowledge pending delivery.","inputSchema":schema})
}

fn failure(error: impl std::fmt::Display) -> ToolExecResult {
    ToolExecResult { is_error: true, ..ToolExecResult::ok_readonly(error.to_string()) }
}

pub(super) fn execute(reg: &SessionMcpRegistration, args: Value) -> ToolExecResult {
    let Some(store) = reg.image_store.as_ref() else { return failure("Team store unavailable"); };
    let sid = &reg.session_id;
    let result = match args["action"].as_str() {
        Some("read") if reg.team_child => store.read_with(|db| {
            let run = team::team_for_child(db, sid)?.ok_or_else(|| StoreError::InvalidArgument("No Ultra card".into()))?;
            team::read_board(db, &run, sid)
        }),
        Some("read") if reg.team_root => {
            let Some(turn) = &reg.turn_jobs else { return failure("No active Ultra turn"); };
            store.read_with(|db| team::read_root(db, sid, turn.run_id().as_str()))
        }
        Some("post_fact") if reg.team_child => {
            let Some(text) = args["text"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return failure("post_fact requires text");
            };
            let key = args["key"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            let evidence = match args.get("evidence") {
                None => None,
                Some(value) => match value.as_str().and_then(|handle| {
                    let (seq, _) = handle.strip_prefix('e')?.split_once('-')?;
                    let seq = seq.parse::<i64>().ok()?;
                    (handle == team::evidence_handle(sid, seq)).then_some(seq)
                }) {
                    Some(seq) => Some(seq),
                    None => return failure("Use the exact Evidence handle printed after read, or omit evidence"),
                }
            };
            let sid = sid.clone();
            let text = text.to_owned();
            store.write_with(move |tx, _| {
                if let Some(seq) = evidence {
                    let valid: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq=?2 AND type='tool.state'
                         AND json_extract(payload_json,'$.name')='read'
                         AND json_extract(payload_json,'$.state')='completed')",
                        (&sid, seq), |r| r.get(0),
                    )?;
                    if !valid { return Err(StoreError::InvalidArgument("Evidence handle is not a successful read from this child".into())); }
                }
                team::post_fact(tx, &sid, key.as_deref(), &text, evidence)
            })
        }
        _ => return failure("Unsupported team action for this session"),
    };
    match result {
        Ok(value) => ToolExecResult::ok_readonly(value.to_string()),
        Err(error) => failure(error),
    }
}

pub(super) fn evidence_handle(reg: &SessionMcpRegistration, call_id: &str) -> Option<String> {
    let store = reg.image_store.as_ref()?;
    store.read_with(|db| {
        Ok(db.query_row(
            "SELECT (SELECT seq FROM event WHERE stream_id=?1 AND type='tool.state'
             AND json_extract(payload_json,'$.call_id')=?2 AND json_extract(payload_json,'$.name')='read'
             AND json_extract(payload_json,'$.state')='completed' ORDER BY seq DESC LIMIT 1)",
            (&reg.session_id, call_id), |r| r.get::<_, Option<i64>>(0),
        )?)
    }).ok().flatten().map(|seq| format!("Evidence handle: {}", team::evidence_handle(&reg.session_id, seq)))
}

pub(super) async fn delivery(State(inner): State<Arc<AgyMcpInner>>, headers: HeaderMap, Json(args): Json<Value>) -> McpHttpReply {
    let reg = match authorized_session(&inner, &headers) { Ok(reg) => reg, Err(reply) => return reply };
    let Some(store) = reg.image_store.filter(|_| reg.team_child) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error":"No active Ultra child"})));
    };
    let sid = reg.session_id;
    let result = match (args["op"].as_str(), args["through"].as_i64()) {
        (Some("offer"), _) => store.read_with(|db| team::offer(db, &sid))
            .map(|offer| offer.map_or_else(|| json!({"through":null,"text":""}), |o| json!({"through":o.through,"text":o.text}))),
        (Some("sent"), Some(through)) if through > 0 => store.write_with(move |tx, _| team::advance(tx, &sid, through))
            .map(|()| json!({})),
        _ => return (StatusCode::BAD_REQUEST, Json(json!({"error":"Expected offer or sent with through"}))),
    };
    match result {
        Ok(data) => (StatusCode::OK, Json(data)),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":error.to_string()}))),
    }
}
