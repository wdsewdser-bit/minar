//! What the workbench panels of the page ask for: notes, jobs, servers and branches of a session.

use super::persistence::{lookup_dedupe, lookup_dedupe_async, runtime_rpc_error};
use super::*;

mod daemons;
mod fork;
mod history;
mod jobs;
mod ledger;

pub(super) use history::history_tool_from_store;
pub(super) use ledger::ledger_tool_from_store;

fn valid_id(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 256
}
#[cfg(test)]
mod tests;
