//! A window keeps the tools it began with, and the line of the system prompt that names them. Both are the start of every
//! request: when an update of this service changes a text in them, the model has to read the whole conversation again. So
//! the changes come with the next window.
//!
//! The row `stable_tools:<session>` says which list a window has. Most sessions share the same few lists, so a list is a
//! row of its own, under its digest.

use super::*;
use crate::bridge_mcp::{window, PinnedBridgeCatalog};
use harness_context::{sent_tool_surface_line, tool_surface_line};
use harness_store::{meta, StoreError};
use harness_tools::mcp::is_mcp_tool_name;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

/// How long the cache of a Claude conversation lives at most without a request.
const CACHE_LIFE_MS: i64 = 3_600_000;

/// Within one process only the user changes the tools of a session, with a switch or a server, and that is at once.
static PROCESS: LazyLock<String> = LazyLock::new(|| format!("{}-{}", std::process::id(), auth::now_ms()));

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Record {
    /// The process that made the list.
    process: String,
    channel: ChannelKind,
    model: String,
    /// The event that opened the window, 0 for the first one.
    window: u64,
    switches: Switches,
    /// The digest of the list.
    list: String,
    /// The line of the system prompt that names the tools. The first versions did not write it down.
    #[serde(default)]
    line: Option<String>,
    /// Whether the agent file of AGY says what the tools do. A version that does not note it wrote only their signatures.
    #[serde(default)]
    described: bool,
}

/// What the user decided about the tools of a session.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Switches {
    /// As the session stores them.
    features: String,
    ultra: bool,
    mistake_notes: bool,
}

impl Switches {
    /// An update may store a new switch, or an old one under another name. What counts is how this version reads them.
    fn say_the_same_as(&self, other: &Self) -> bool {
        let read = |stored: &str| serde_json::from_str::<HarnessFeatures>(stored).ok();
        (self.ultra, self.mistake_notes) == (other.ultra, other.mistake_notes)
            && (self.features == other.features
                || read(&self.features).is_some_and(|features| Some(features) == read(&other.features)))
    }
}

impl Record {
    fn has_the_cache_of(&self, other: &Self) -> bool {
        (self.channel, &self.model, self.window) == (other.channel, &other.model, other.window)
            && self.switches.say_the_same_as(&other.switches)
    }

    /// The record as it stands for the current window. The bridge of the Claude SDK opens windows inside a turn, with the
    /// tools of the turn, and nobody notes that. The next window of such a session comes from a turn again, so it would keep
    /// its tools for good. It takes new ones when its cache is gone: then they cost nothing.
    fn for_window(mut self, db: &rusqlite::Connection, session: &str, window: u64) -> rusqlite::Result<Option<Self>> {
        if opened_by_bridge(db, session, window)? && !cache_may_live(db, session)? {
            return Ok(None);
        }
        if self.window < window && only_bridge_opened_windows(db, session, self.window)? {
            self.window = window;
        }
        Ok(Some(self))
    }
}

/// What the requests of a window say about tools.
pub(super) struct Kept {
    /// The tools to offer instead of those that were made for the request.
    pub tools: Option<Vec<Value>>,
    /// The line of the system prompt that names the tools. `None`: the prompt is the one of the parent and stays as it is.
    pub line: Option<String>,
}

impl Step {
    /// The tools that this request offers and how it names them: as its window began, if only an update of the service
    /// made a difference to the tools `made` for it.
    pub(super) async fn keep_tools(&self, made: &[Value]) -> Kept {
        let fresh = || Kept { tools: None, line: Some(tool_surface_line(made)) };
        let Some(store) = self.store() else { return fresh() };
        let (kept, saved) = match self.find_tools(store, made) {
            Ok((kept, Some(record))) => (kept, save(store, &self.ids.session, record, made).await),
            Ok((kept, None)) => (kept, Ok(())),
            Err(error) => (fresh(), Err(error)),
        };
        if let Err(error) = saved {
            // The request goes out with the tools of this process. That is right, and at worst it costs the cache once.
            eprintln!("the tools of the window of {} are not on record: {error}", self.ids.session);
        }
        kept
    }

    /// `keep_tools` for a list that a program gets from the MCP server.
    pub(super) async fn keep_catalog(&self, made: PinnedBridgeCatalog) -> (PinnedBridgeCatalog, Option<String>) {
        let kept = self.keep_tools(&made.tools).await;
        let tools = kept.tools.and_then(|tools| self.plan.bridge_mcp.pin_list(&self.ids.session, tools));
        (tools.unwrap_or(made), kept.line)
    }

    /// Whether the agent file of AGY, which is the start of every request as well, may describe the tools. Ask this after
    /// `keep_catalog`, which puts a new window on record.
    pub(super) fn describes_tools(&self) -> bool {
        let Some(store) = self.store() else { return true };
        let key = record_key(&self.ids.session);
        let record: Option<Record> = store.read_with(|db| Ok(meta::get(db, &key).ok().flatten())).ok().flatten();
        record.is_none_or(|record| record.described)
    }

    /// What the window goes on with, and its record if that has to be written.
    fn find_tools(&self, store: &Store, made: &[Value]) -> std::result::Result<(Kept, Option<Record>), StoreError> {
        let sid = &self.ids.session;
        let (old, recorded, window, answered, features) = store.read_with(|db| {
            let features = db.query_row("SELECT features_json FROM session WHERE id=?1", [sid], |row| row.get(0));
            // A record that this version cannot read is as good as none.
            let old: Option<Record> = meta::get(db, &record_key(sid)).ok().flatten();
            let window = window_of(db, sid)?;
            let recorded = old.as_ref().map(|old| old.window);
            let old = old.map(|old| old.for_window(db, sid, window)).transpose()?.flatten();
            Ok((old, recorded, window, has_an_answer(db, sid, window)?, features.optional()?.unwrap_or_default()))
        })?;
        // A window is on record before its first answer, unless an older version began it that made no record. Its children
        // of AGY left nothing about their requests but the conversation that they go on with.
        let began_before = || answered || self.load_resume_ref().is_ok_and(|conversation| conversation.is_some());
        let without_record = recorded.is_none() && began_before();
        let record = Record {
            process: PROCESS.clone(),
            channel: self.plan.channel,
            model: self.identity.model_id.clone(),
            window,
            switches: Switches {
                features,
                ultra: self.ultra_root,
                mistake_notes: machine_mistake_notes_enabled(store),
            },
            list: blake3::hash(&serde_json::to_vec(made)?).to_hex().to_string(),
            line: None,
            described: !without_record,
        };
        // The record of the window, its tools where they are not those made now, and whether they are the ones on record.
        let known = match old.filter(|old| old.has_the_cache_of(&record)) {
            Some(old) if old.list == record.list => Some((old, None, true)),
            Some(old) if old.process != record.process => {
                let stored: Option<Vec<Value>> = store.read_with(|db| meta::get(db, &list_key(&old.list)))?;
                stored.and_then(|stored| {
                    // A hot deployment may introduce lazy MCP. If the previous eager schemas remain exactly available,
                    // let the warm window finish with its unchanged catalog. A new window takes the lazy list.
                    if can_keep_eager_mcp(&stored, made, &self.plan.bridge_mcp.current_mcp_schemas(sid)) {
                        return Some((old, Some(stored), true));
                    }
                    let tools = merge(&stored, made)?;
                    let same_list = tools == stored;
                    Some((old, Some(tools), same_list))
                })
            }
            _ => None,
        };
        let is_new = known.is_none();
        let (mut record, tools, same_list) = known.unwrap_or((record, None, true));

        let offered = tools.as_deref().unwrap_or(made);
        let line = match &record.line {
            _ if window == 0 && self.child.as_ref().is_some_and(|child| child.inherits_prompt) => None,
            Some(line) if same_list => Some(line.clone()),
            None if same_list && (!is_new || without_record) => Some(self.older_line(store, window, offered)?),
            _ => Some(tool_surface_line(offered)),
        };
        let write = is_new || recorded != Some(record.window) || (same_list && record.line != line);
        if same_list {
            record.line.clone_from(&line);
        }
        Ok((Kept { tools, line }, write.then_some(record)))
    }

    /// The line of a window that an older version began, which did not write it down.
    fn older_line(&self, store: &Store, window: u64, tools: &[Value]) -> std::result::Result<String, StoreError> {
        // Some channels have the prompt of the last request on record.
        let prompt = match store.read_with(|db| Ok(last_prompt(db, &self.ids.session, window)?))? {
            Some(blob) => store.get_blob(&blob)?,
            None => None,
        };
        let prompt = prompt.map(|text| String::from_utf8_lossy(&text).into_owned()).unwrap_or_default();
        Ok(sent_tool_surface_line(&prompt).map_or_else(|| self.line_before_1_0(tools), str::to_owned))
    }

    /// How an older version named these tools. On the Claude SDK it left out those of a window that the bridge can change
    /// inside a turn.
    fn line_before_1_0(&self, tools: &[Value]) -> String {
        let new_window = |tool: &Value| {
            let actions = tool["inputSchema"]["properties"]["action"]["enum"].as_array();
            tool["name"] == "context" && actions.is_some_and(|actions| actions.iter().any(|action| action == "new"))
        };
        let by_bridge = self.plan.channel == ChannelKind::ClaudeSdk && tools.iter().any(new_window);
        let named = |tool: &&Value| !by_bridge || !tool["name"].as_str().is_some_and(window::tool);
        tool_surface_line(tools.iter().filter(named))
    }
}

fn record_key(session: &str) -> String {
    format!("stable_tools:{session}")
}

fn list_key(digest: &str) -> String {
    format!("tool_catalog:{digest}")
}

/// The event that opened the current window. After a revert or a squash the start of the requests is still the same.
fn window_of(db: &rusqlite::Connection, session: &str) -> rusqlite::Result<u64> {
    db.query_row(
        "SELECT MAX(
            IFNULL((SELECT MAX(seq) FROM event WHERE stream_id=?1 AND type='context.bridge_handoff'), 0),
            IFNULL((SELECT seq FROM event WHERE stream_id=?1 AND type='context.activated'
                AND json_extract(payload_json,'$.reason')='skeletal_handoff' ORDER BY seq DESC LIMIT 1), 0))",
        [session],
        |row| row.get(0),
    )
}

/// Whether the bridge of the Claude SDK opened this window.
fn opened_by_bridge(db: &rusqlite::Connection, session: &str, window: u64) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq=?2 AND type='context.bridge_handoff')",
        (session, window),
        |row| row.get(0),
    )
}

/// Whether that bridge opened every window after this one. The actor notes such a window with two events of one epoch.
fn only_bridge_opened_windows(db: &rusqlite::Connection, session: &str, after: u64) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM event w WHERE w.stream_id=?1 AND w.type='context.activated' AND w.seq>?2
            AND json_extract(w.payload_json,'$.reason')='skeletal_handoff'
            AND NOT EXISTS(SELECT 1 FROM event b WHERE b.stream_id=?1 AND b.type='context.bridge_handoff' AND b.seq>?2
                AND json_extract(b.payload_json,'$.epoch_id')=json_extract(w.payload_json,'$.epoch_id')))",
        (session, after),
        |row| row.get(0),
    )
}

/// Whether the provider may have the cache of a Claude conversation yet, by the last time a request can have gone out.
fn cache_may_live(db: &rusqlite::Connection, session: &str) -> rusqlite::Result<bool> {
    let last: Option<i64> = db
        .query_row(
            "SELECT at_ms FROM event WHERE stream_id=?1 AND type IN ('run.finished', 'usage.recorded', 'cache.keepalive')
             ORDER BY seq DESC LIMIT 1",
            [session],
            |row| row.get(0),
        )
        .optional()?;
    Ok(last.is_some_and(|at_ms| auth::now_ms() - at_ms < CACHE_LIFE_MS))
}

/// Whether the model has answered a request of the window that this event opened.
fn has_an_answer(db: &rusqlite::Connection, session: &str, window: u64) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND type IN ('usage.recorded', 'system.prompt') AND seq>?2)",
        (session, window),
        |row| row.get(0),
    )
}

/// The blob with the system prompt of the last request in this window.
fn last_prompt(db: &rusqlite::Connection, session: &str, window: u64) -> rusqlite::Result<Option<String>> {
    db.query_row(
        "SELECT json_extract(payload_json,'$.prompt_hash') FROM event
         WHERE stream_id=?1 AND type='system.prompt' AND seq>?2 ORDER BY seq DESC LIMIT 1",
        (session, window),
        |row| row.get(0),
    )
    .optional()
}

fn can_keep_eager_mcp(stored: &[Value], made: &[Value], actual: &[Value]) -> bool {
    let eager = |tool: &&Value| tool["name"].as_str().is_some_and(is_mcp_tool_name);
    if !made.iter().any(|tool| tool["name"] == harness_tools::mcp::lazy::DISCOVER) {
        return false;
    }
    let ext: Vec<_> = stored.iter().filter(eager).collect();
    if ext.is_empty() || ext.len() != actual.len() {
        return false;
    }
    let schema = |tool: &Value| tool.get("parameters").or_else(|| tool.get("inputSchema")).cloned();
    let external_same = ext.iter().all(|old| {
        actual.iter().any(|now| {
            old["name"] == now["name"] && old["description"] == now["description"] && schema(old) == schema(now)
        })
    });
    external_same
        && stored.iter().filter(|tool| !eager(tool)).all(|old| made.iter().any(|now| old["name"] == now["name"]))
}

/// The tools of the service as the window knows them, with the present ones of the servers of the user. `None` when the
/// service lost one of them: nobody would answer a call.
fn merge(stored: &[Value], made: &[Value]) -> Option<Vec<Value>> {
    let external = |tool: &&Value| {
        tool["name"].as_str().is_some_and(|name| is_mcp_tool_name(name) || harness_tools::mcp::lazy::is_lazy_tool(name))
    };
    let exists = |tool: &Value| made.iter().any(|other| other["name"] == tool["name"]);
    let own: Vec<Value> = stored.iter().filter(|tool| !external(tool)).cloned().collect();
    if !own.iter().all(exists) {
        return None;
    }
    let before = stored.iter().take_while(|tool| !external(tool)).count();
    let mut tools = own;
    tools.splice(before..before, made.iter().filter(external).cloned());
    Some(tools)
}

async fn save(store: &Store, session: &str, record: Record, list: &[Value]) -> std::result::Result<(), StoreError> {
    let (key, list) = (record_key(session), serde_json::to_string(list)?);
    persistence::write_in_order(store, move |tx| {
        meta::set(tx, &key, &record)?;
        let list_key = list_key(&record.list);
        if meta::get_raw(tx, &list_key)?.is_none() {
            meta::set_raw(tx, &list_key, &list)?;
            tx.execute(
                "DELETE FROM meta WHERE key GLOB 'tool_catalog:*' AND substr(key, 14) NOT IN
                    (SELECT json_extract(value_json,'$.list') FROM meta WHERE key GLOB 'stable_tools:*')",
                [],
            )?;
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, text: &str) -> Value {
        json!({"name": name, "description": text})
    }

    #[test]
    fn a_window_keeps_the_tools_of_the_service_and_gets_the_present_ones_of_the_servers() {
        let stored = [tool("run_code", "old"), tool("mcp__files__read", "old"), tool("job", "old")];
        let made = [
            tool("job", "new"),
            tool("run_code", "new"),
            tool("added", "new"),
            tool("mcp__files__read", "new"),
            tool("mcp__mail__send", "new"),
        ];
        let expected = [
            tool("run_code", "old"),
            tool("mcp__files__read", "new"),
            tool("mcp__mail__send", "new"),
            tool("job", "old"),
        ];
        assert_eq!(merge(&stored, &made).unwrap(), expected);
        // The first server of the session comes last, so that everything before it stays in the cache.
        let without = [tool("run_code", "old"), tool("job", "old")];
        assert_eq!(merge(&without, &made).unwrap()[..2], without);
    }

    #[test]
    fn lazy_mcp_keeps_warm_eager_catalog_only_when_exact_schemas_remain_available() {
        let mcp = json!({"name":"mcp__old__read","description":"read","parameters":{"type":"object"}});
        let old = [tool("run_code", "original"), mcp.clone()];
        let mut made = vec![tool("run_code", "new")];
        made.extend(harness_tools::mcp::lazy::definitions());
        assert!(can_keep_eager_mcp(&old, &made, std::slice::from_ref(&mcp)));
        let mut newer = mcp.clone();
        newer["description"] = json!("different");
        assert!(!can_keep_eager_mcp(&old, &made, &[newer]));
        assert!(!can_keep_eager_mcp(&old, &made, &[]));
        let merge = merge(&old, &made).unwrap();
        assert_eq!(merge[0], old[0]);
        assert_eq!(merge[1..], harness_tools::mcp::lazy::definitions());
    }

    #[test]
    fn a_window_does_not_keep_a_tool_that_the_service_no_longer_has() {
        assert_eq!(merge(&[tool("run_code", "old"), tool("gone", "old")], &[tool("run_code", "new")]), None);
    }
}
