//! What the workbench panels of the page ask for: notes, jobs, servers and branches of a session.

use super::persistence::{lookup_dedupe, lookup_dedupe_async, runtime_rpc_error};
use super::*;

mod daemons;
mod fork;
mod history;
mod jobs;
mod ledger;

pub(super) use history::history_tool_from_store;
pub(super) use ledger::ledger_tool;

fn valid_id(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 256
}

/// An optional text: an empty one counts as missing.
fn text_param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
}

impl RuntimeService {
    /// Does the work of a command once: a repeat of the command gets the first reply. A call without a command id
    /// always does its work.
    fn once(
        &self,
        device: &Device,
        method: &str,
        params: &Value,
        work: impl FnOnce() -> Result<Value>,
    ) -> Result<Value> {
        if params.get("command").is_none() {
            return work();
        }
        let cmd = parse_idempotent_command(device, method, params)?;
        if let Some(reply) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(reply);
        }
        persistence::accept(&self.dispatcher, &cmd, work()?)
    }
}
