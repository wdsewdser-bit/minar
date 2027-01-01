//! Sessions: creating, listing, reading, archiving and deleting them, and the rows and the list of their children.

use super::*;

mod child_history;
mod children;
mod create;
mod delete;
mod detail;
mod lifetime_usage;
mod list;
mod subagents;

pub(crate) use child_history::build_child_history_fallback_summary;
pub(super) use child_history::finalized_text;
pub(super) use children::{
    insert_child_session, is_child_session, lookup_resumable_child, touch_resumed_child_session, ChildRun,
    ChildSessionMeta, ResumableChild,
};
pub(super) use create::{derive_session_title, is_placeholder_session_title};
pub(super) use delete::is_archived;
pub(super) use subagents::{legacy_child_name, list_subagents, SubagentEventProjection};
#[cfg(test)]
pub(super) use {
    list::{SESSION_LIST_SQL, WORKSPACE_LIST_SQL},
    subagents::SUBAGENT_EVENTS_SQL,
};
