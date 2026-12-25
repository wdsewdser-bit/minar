//! A window keeps the tools it began with. Their list is the start of every request: when an update of this service
//! changes a text in it, the model has to read the whole conversation again. So the changed tools come with the next
//! window.
//!
//! The row `stable_tools:<session>` says which list a window has. Most sessions share the same few lists, so a list is a
//! row of its own, under its digest.

use super::*;
use crate::bridge_mcp::PinnedBridgeCatalog;
use harness_store::{meta, StoreError};
use harness_tools::mcp::is_mcp_tool_name;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

/// Within one process only the user changes the tools of a session, with a switch or a server, and that is at once.
static PROCESS: LazyLock<String> = LazyLock::new(|| format!("{}-{}", std::process::id(), auth::now_ms()));

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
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
    /// Whether the agent file of AGY says what the tools do. A version that does not note it wrote only their signatures.
    #[serde(default)]
    described: bool,
}

/// What the user decided about the tools of a session.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Switches {
    /// As the session stores them. An update that brings a new switch does not change this text.
    features: String,
    ultra: bool,
    mistake_notes: bool,
}

impl Record {
    fn has_the_cache_of(&self, other: &Self) -> bool {
        (self.channel, &self.model, self.window, &self.switches)
            == (other.channel, &other.model, other.window, &other.switches)
    }
}

impl Step {
    /// The tools that this request offers instead of those `made` for it: the ones its window began with, if only an
    /// update of the service made a difference. A child ends soon and starts with a list of its own or of its parent.
    pub(super) async fn keep_tools(&self, made: &[Value]) -> Option<Vec<Value>> {
        let store = self.store().filter(|_| self.child.is_none())?;
        let saved = match self.find_tools(store, made) {
            Ok(Found::Kept(tools)) => return Some(tools),
            Ok(Found::Same) => return None,
            Ok(Found::New(record)) => save(store, &self.ids.session, record, made).await,
            Err(error) => Err(error),
        };
        if let Err(error) = saved {
            // The request goes out with the tools of this process. That is right, and at worst it costs the cache once.
            eprintln!("the tools of the window of {} are not on record: {error}", self.ids.session);
        }
        None
    }

    /// `keep_tools` for a list that a program gets from the MCP server.
    pub(super) async fn keep_catalog(&self, made: PinnedBridgeCatalog) -> PinnedBridgeCatalog {
        let kept = self.keep_tools(&made.tools).await;
        kept.and_then(|tools| self.plan.bridge_mcp.pin_list(&self.ids.session, tools)).unwrap_or(made)
    }

    /// Whether the agent file of AGY, which is the start of every request as well, may describe the tools. Ask this after
    /// `keep_catalog`, which puts a new window on record.
    pub(super) fn describes_tools(&self) -> bool {
        let Some(store) = self.store().filter(|_| self.child.is_none()) else { return true };
        let key = record_key(&self.ids.session);
        let record: Option<Record> = store.read_with(|db| Ok(meta::get(db, &key).ok().flatten())).ok().flatten();
        record.is_none_or(|record| record.described)
    }

    fn find_tools(&self, store: &Store, made: &[Value]) -> std::result::Result<Found, StoreError> {
        let sid = &self.ids.session;
        let switches = |features| Switches {
            features,
            ultra: self.ultra_root,
            mistake_notes: machine_mistake_notes_enabled(store),
        };
        let (old, window, features) = store.read_with(|db| {
            let features = db.query_row("SELECT features_json FROM session WHERE id=?1", [sid], |row| row.get(0));
            // A record that this version cannot read is as good as none.
            let old: Option<Record> = meta::get(db, &record_key(sid)).ok().flatten();
            Ok((old, window_of(db, sid)?, features.optional()?.unwrap_or_default()))
        })?;
        let now = Record {
            process: PROCESS.clone(),
            channel: self.plan.channel,
            model: self.identity.model_id.clone(),
            window,
            switches: switches(features),
            list: blake3::hash(&serde_json::to_vec(made)?).to_hex().to_string(),
            described: true,
        };
        let Some(old) = old else { return Ok(Found::New(now)) };
        if old.has_the_cache_of(&now) {
            if old.list == now.list {
                return Ok(Found::Same);
            }
            if old.process != now.process {
                let stored: Option<Vec<Value>> = store.read_with(|db| meta::get(db, &list_key(&old.list)))?;
                if let Some(tools) = stored.and_then(|stored| merge(&stored, made)) {
                    return Ok(Found::Kept(tools));
                }
            }
        }
        Ok(Found::New(now))
    }
}

enum Found {
    /// The list that the window has is the one made for this request.
    Same,
    Kept(Vec<Value>),
    New(Record),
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

/// The tools of the service as the window knows them, with the present ones of the servers of the user. `None` when the
/// service lost one of them: nobody would answer a call.
fn merge(stored: &[Value], made: &[Value]) -> Option<Vec<Value>> {
    let external = |tool: &&Value| tool["name"].as_str().is_some_and(is_mcp_tool_name);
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
    fn a_window_does_not_keep_a_tool_that_the_service_no_longer_has() {
        assert_eq!(merge(&[tool("run_code", "old"), tool("gone", "old")], &[tool("run_code", "new")]), None);
    }
}
