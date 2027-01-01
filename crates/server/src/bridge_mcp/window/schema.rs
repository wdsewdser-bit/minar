//! The context tools as a model sees them, and the limits of their fields.

use super::*;

pub(super) const TASK_ID_MAX_BYTES: usize = 100;
pub(super) const TITLE_MAX_BYTES: usize = 240;
// Fixed, not scaled to the window: what must be remembered depends on the task. In real sessions of several days, half of
// these sizes made the model shorten its notes to fit. Chinese text takes three bytes per character.
pub(super) const TEXT_MAX_BYTES: usize = 3_600;
pub(super) const NEXT_STEP_MAX_BYTES: usize = 2_400;
pub(super) const WORK_STYLE_MAX_BYTES: usize = 3_000;
pub(super) const STANDING_MAX_BYTES: usize = 6_000;
/// Shown in the field description and again when a write is refused as too long.
pub(super) const STANDING_FULL_HINT: &str = "near the limit, do not drop any: merge rules that matter only for one kind of work and have a source into one line saying what to read before that work ('before editing X, read A and B'), with a file path or history [#N] as the source. Keep rules for every step, and rules without a source, in full.";
pub(super) const ANCHOR_PATH_MAX_BYTES: usize = 350;
pub(super) const ANCHOR_TEXT_MAX_BYTES: usize = 600;

/// The tools of a window. With `numbered_experience`, numbered notes take the place of the `work_style` paragraph.
pub(super) fn definitions(numbered_experience: bool) -> Vec<Value> {
    let mut definitions = base_definitions();
    if numbered_experience {
        experience::adapt(&mut definitions);
    }
    definitions
}

/// Every enum names its type as well: some services with an API of the OpenAI kind refuse it otherwise.
fn base_definitions() -> Vec<Value> {
    let def = |name, description, properties, required| {
        json!({"name":name,"description":description,
        "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
    };
    // JSON Schema maxLength counts characters, not UTF-8 bytes.
    let byte_string = |limit: usize| {
        json!({
            "type": "string", "description": format!("Maximum {limit} UTF-8 bytes.")
        })
    };
    vec![
        def(
            "context",
            "Inspect the current native context window or request a fresh one. For new, record current progress in ledger_append; both calls can go in one reply, decided after all of that reply's tools finish, and rejected if any ledger_append in it fails (except at the hard limit). At a phase boundary where the next step will not fit, do not spend separate replies deciding, recording and switching: send both with the window's last work calls if those only finish or check something with short output (their full output is not read before the switch, so next_step says what to verify). Results you still need to read come first. If usage can be estimated, skip the status call.",
            json!({"action":{"type":"string","enum":["status","new"]}}),
            json!(["action"]),
        ),
        def(
            "ledger_append",
            "Append a durable task update. in_progress requires next_step; done requires successful tool evidence numbers from [#N]. For a pending edit give workspace-relative anchors (path and unique exact text). To record a settled decision prefix text with 'Decision: '. For a checkpoint in the middle of a window, set add: true and send only what is new. Before a window switch, record in work_style what the next window would otherwise have to relearn; carry forward what still applies. Rules that later work must keep go in standing, not only in work_style: before a switch, check that it holds every lasting rule you read in this window. Size limits are ceilings, not targets: write only what a later window will use.",
            json!({
                "task_id": byte_string(TASK_ID_MAX_BYTES),
                "title": byte_string(TITLE_MAX_BYTES),
                "status": {"type":"string","enum":["in_progress","done","blocked","superseded"]},
                "text": byte_string(TEXT_MAX_BYTES),
                "add": {"type":"boolean","description":"true: text, work_style and standing hold only new lines, which are added below what this task already has; do not repeat it. Omit it to replace those fields, for example to condense them or drop outdated lines. Omitted work_style and standing are always kept."},
                "next_step": byte_string(NEXT_STEP_MAX_BYTES),
                "continue_after_turn": {"type":"boolean","description":"Only for an unfinished, already authorized next_step: request a fresh window after this turn if context is high. It is honored only when context is already high at call time; otherwise the reply says continue_after_turn_not_armed and no wake will follow, so keep working on next_step in this same turn and do not stop early. Never use when done, blocked or awaiting a decision. Each further wake requires a new checkpoint and concrete progress."},
                "work_style": {"type":"string","description":format!("Optional notes for the next window, which will not remember this one: reusable experience it would otherwise relearn. Include the working method that worked (what can be batched or run in parallel, what needs ordered execution or its own result) and the observations behind it, such as typical output sizes, pitfalls hit and checks that proved reliable. Record facts and reasons, not a fixed batch size. Also note what upcoming work needs from code and documents already read (key signatures, data shapes, where they are, the gist of finished documents): a new window starts blank and pays for every reread. Keep it brief, without large code excerpts. Maximum {WORK_STYLE_MAX_BYTES} UTF-8 bytes.")},
                "standing": {"type":"string","description":format!("Optional. In your own words, record the rules that later work must keep and that a fresh window would not know, plus the self-check commands to run at every step. The user's request is carried into fresh windows by itself (whole up to 8 KB), so do not copy its rules here, or write that they always apply, unless it is longer: a later instruction or assigned work item may replace one of them. What gets lost is what you learn on the way: conventions and decisions stated in documents, discussions, tickets, code comments or tool output. Whenever you read one that also binds later work, add it, even if the current step does not touch it: one line each, the concrete rule and its source path. Never write progress. For a long task, start it the first time you record progress. It is carried forward unchanged when you omit it, and shown to you verbatim at the start of every fresh window; writing a new value replaces the old one, so keep every item that still applies and drop what was revoked. Write rules out in full while they fit; {STANDING_FULL_HINT} Maximum {STANDING_MAX_BYTES} UTF-8 bytes.")},
                "anchors": {"type":"array","items":{"type":"object","properties":{
                    "path": byte_string(ANCHOR_PATH_MAX_BYTES),
                    "text": byte_string(ANCHOR_TEXT_MAX_BYTES),
                    "rev": {"type":"string","description":"Optional BLAKE3 or rev_short from read. If the file changed, the anchor asks for a fresh read instead of reusing the excerpt.","pattern":"^(?:[0-9a-fA-F]{8}|[0-9a-fA-F]{64})$"}
                },"required":["path","text"],"additionalProperties":false}},
                "progress_seq": {"type":"integer","minimum":1,"description":"Optional [#N] of a successful read-only progress check in this run. A handoff can carry its recorded output excerpt as historical data; it never reruns the command."},
                "evidence": {"type":"array","items":{"type":"integer","minimum":1}}
            }),
            json!(["task_id", "title", "status", "text"]),
        ),
        def(
            "ledger_read",
            "Read the latest durable task update per task, or the history for one task_id.",
            json!({"task_id":{"type":"string"}}),
            json!([]),
        ),
        def(
            "history",
            "Read this session's original messages or tool records by seq [#N] (not consecutive). For large records, set max_bytes or offset_bytes for a text-only page. Search uses a case-insensitive literal substring, not regex. If search_truncated, repeat with the same query and before_seq=next_before_seq even on an empty page.",
            json!({
                "action":{"type":"string","enum":["read","search"]},
                "seq":{"type":"integer","minimum":1},
                "query":byte_string(HISTORY_QUERY_BYTES),
                "before_seq":{"type":"integer","minimum":1},
                "max_bytes":{"type":"integer","minimum":4,"maximum":HISTORY_PAGE_BYTES,"description":"Read only: limit excerpt UTF-8 bytes."},
                "offset_bytes":{"type":"integer","minimum":0,"description":"Read only: start at 0, a search hit's offset_bytes near the match, or next_offset_bytes."}
            }),
            json!(["action"]),
        ),
    ]
}

/// Adds the tools of a window that is opened in this `mode` to a list. A fork begins with the list of its parent, which has
/// them: with another order or text it would lose the cache that it shares with the parent. They are replaced only where
/// the notes of the two are not of the same kind.
pub(super) fn extend(
    tools: &mut Vec<Value>,
    schema_key: &str,
    mode: WindowMode,
    include_mistake: bool,
    numbered_experience: bool,
) {
    let inherited = tools.iter().any(|t| t["name"] == "ledger_append")
        && experience::offered(tools, schema_key) == numbered_experience;
    tools.retain(|t| !t["name"].as_str().is_some_and(|name| if inherited { name == MISTAKE_TOOL } else { tool(name) }));
    let mut defs = if inherited { Vec::new() } else { definitions(numbered_experience) };
    if include_mistake {
        defs.push(mistake_definition());
    }
    for mut def in defs {
        if def["name"] == "context" && mode == WindowMode::BetweenTurns {
            def["description"] = json!("Inspect context usage. Window switches are automatic. Keep ledger_append up to date with progress and next_step before the window fills; use ledger_read and history after a switch.");
            def["inputSchema"]["properties"]["action"]["enum"] = json!(["status"]);
        }
        if mode == WindowMode::BetweenTurns {
            def["inputSchema"]["properties"].as_object_mut().unwrap().remove("continue_after_turn");
        }
        if schema_key != "inputSchema" {
            let schema = def.as_object_mut().unwrap().remove("inputSchema").unwrap();
            def[schema_key] = schema;
        }
        tools.push(def);
    }
}

/// Expose exact key discovery only on a route configured for compressed handoffs.
/// ledger_read itself always stays text; do not return key names through a picture-eligible run_code result.
pub(super) fn add_stored_lookup(tools: &mut [Value], schema_key: &str) {
    let Some(read) = tools.iter_mut().find(|tool| tool["name"] == "ledger_read") else { return };
    let Some(fields) = read[schema_key]["properties"].as_object_mut() else { return };
    if fields.contains_key("stored_keys") {
        return;
    }
    fields.insert("stored_keys".into(), json!({"type":"string","description":"Exact, case-sensitive substring of stored key names, or * to list all. Returns keys only; use an exact returned name with load(key)."}));
    fields.insert("stored_after".into(), json!({"type":"string","description":"For next page, the previous next_after key, with the same stored_keys query."}));
}

pub(super) fn mistake_definition() -> Value {
    json!({
        "name": MISTAKE_TOOL,
        "description": "Optional self-written memory for this run only. After you cause a tool/workflow mistake and confirm a reusable correction, record one short note: when the mistake recurs, what to do instead. Call after the verified correction, not before and not at every failure. Use your own tool results, not subagent or team reports; verify a delegated fix yourself. Wrapper success alone is not verification. Do not record intentional negative tests, external outages, speculative fixes, secrets, or copied output. No extra calls to create evidence. Notes are historical suggestions, not user constraints; ignore them if the task or environment changes.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "failure_seq": {"type":"integer", "minimum":1, "description":"Earlier failed tool result [#N] in this run."},
                "repair_seq": {"type":"integer", "minimum":1, "description":"Later verified tool result [#N] in this run."},
                "note": {"type":"string", "description":format!("Your concise note. Maximum {MISTAKE_MAX_BYTES} UTF-8 bytes.")}
            },
            "required": ["failure_seq", "repair_seq", "note"],
            "additionalProperties": false
        }
    })
}

pub(crate) fn tool(name: &str) -> bool {
    matches!(name, "context" | "ledger_append" | "ledger_read" | "history" | MISTAKE_TOOL)
}
