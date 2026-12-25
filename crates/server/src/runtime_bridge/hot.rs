//! Hot switch: the running turns of this process go on in the next one. Only the CLI entry points of a process that
//! has a keeper call these methods.
//!
//! The old process stops every turn where it can be handed over (fence, with hold and blockers) and writes a manifest.
//! The new one checks it and takes the turns (adopt). In between the old one gives them away for good (detach), or goes
//! on with them because the switch was given up (release).

use super::backend_streams::{AdapterHandoff, LiveHandoff};
use super::*;
use harness_providers::chatgpt::session::HotPersistentState;
use harness_providers::claude_bridge::{ClaudeRunningBatch, PreparedClaudeBatch};
use harness_providers::keeper_http::{KeeperHttpClient, NativeStreamContext, NativeStreamHandoff};
use harness_runtime::actor::ActorHandoff;
use serde::{Deserialize, Serialize};

mod adopt;
mod blockers;
mod detach;
mod fence;
mod hold;
mod release;

pub(super) use adopt::{NativePrepared, Prepared};
use blockers::{blocker_detail, rendezvous_error};

pub const HOT_HANDOFF_VERSION: u32 = 6;
/// A manifest with commands whose calls are frozen. A release that does not know such calls must refuse it: it would
/// take the commands for background jobs, and the calls would get no answer.
const WITH_HELD_CALLS: u32 = 7;
type Hot<T> = std::result::Result<T, String>;

/// Why the old brain did not hand over its turns.
#[derive(Debug)]
pub enum HotDetachError {
    /// Found before the first change: this brain still owns every turn and `hot_abort` resumes them.
    Refused(String),
    /// Some turns may already be given up, so this brain cannot go on serving.
    Failed(String),
}

#[derive(Serialize, Deserialize)]
struct Parked {
    actor: ActorHandoff,
    mcp: crate::bridge_mcp::HotMcpSession,
    supervisor: Supervisor,
}

// A private dispatch actor must finish the original child job/callback, not a user input.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Supervisor {
    User { user: turns::HotUserEpilogue },
    Child { child: subagent::api::HotChild },
}
#[derive(Serialize, Deserialize)]
struct NativeParked {
    actor: ActorHandoff,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    persistent: Option<HotPersistentState>,
    live: TurnLiveState,
    // Exactly one of these owns the turn's terminal: a user input, or a private
    // background API subagent whose original job/notification must still complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user: Option<turns::HotUserEpilogue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child: Option<subagent::api::HotChild>,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    deploy: u64,
    mcp_port: Option<u16>,
    turns: Vec<Parked>,
    native_turns: Vec<NativeParked>,
    keeper_tools: Option<KeeperToolHandoff>,
    #[serde(default)]
    always_rules: BTreeSet<(String, String)>,
    #[serde(default)]
    scoped_rules: BTreeSet<(String, String, String, String)>,
}
fn decode(bytes: &[u8]) -> Hot<Manifest> {
    let m: Manifest = serde_json::from_slice(bytes).map_err(|_| "invalid hot manifest")?;
    if !matches!(m.version, HOT_HANDOFF_VERSION | WITH_HELD_CALLS) {
        return Err("incompatible hot manifest".into());
    }
    for turn in &m.turns {
        let actor = &turn.actor;
        let batch: ClaudeRunningBatch = serde_json::from_value(actor.backend["provider"].clone())
            .map_err(|_| "incompatible Claude parser manifest")?;
        let live = &actor.backend["live"];
        if batch.run_id != actor.run_id().as_str()
            || batch.session_id != actor.session_id.as_str()
            || batch.native_session_id().is_none()
            || live["step"] != actor.step_id().as_str()
            || live["run"] != batch.run_id
            || live["session"] != batch.session_id
            || actor.backend["deploy_id"] != m.deploy
            || matches!(&turn.supervisor, Supervisor::Child { child } if child.child_id != batch.session_id)
            || m.mcp_port.is_none()
        {
            return Err("inconsistent Claude run/step manifest".into());
        }
    }
    for t in &m.native_turns {
        let is_boundary = t.actor.is_native_boundary();
        let is_stream_fence = t.actor.is_native_stream_fence();
        if (!is_boundary && !is_stream_fence)
            || t.live.session_id != t.actor.session_id.as_str()
            || t.live.hot_persist_failed
            || t.actor.is_hot_persistent() != t.persistent.is_some()
            || (is_stream_fence && t.persistent.is_some())
            || t.user.is_some() == t.child.is_some()
            || t.child.as_ref().is_some_and(|c| c.child_id != t.actor.session_id.as_str())
        {
            return Err("invalid native turn continuation".into());
        }
        if is_stream_fence {
            let _: NativeStreamHandoff = serde_json::from_value(t.actor.backend["native"].clone())
                .map_err(|_| "incompatible native stream handoff manifest")?;
            let live = &t.actor.backend["live"];
            let _: LiveHandoff =
                serde_json::from_value(live.clone()).map_err(|_| "invalid native live stream manifest")?;
            if t.actor.backend["deploy_id"] != m.deploy
                || live["step"] != t.actor.step_id().as_str()
                || live["run"] != t.actor.run_id().as_str()
                || live["session"] != t.actor.session_id.as_str()
            {
                return Err("inconsistent native stream fence manifest".into());
            }
        }
    }
    validate_child_waits(&m.turns)?;
    Ok(m)
}

// A child may finish just after its foreground callback froze. Without the original
// supervisor the saved wait cannot be reattached on either release: refuse while the
// old owner still has its completed response, never strand the parent after detach.
fn validate_child_waits(turns: &[Parked]) -> Hot<()> {
    for turn in turns {
        for id in turn.mcp.hot_child_wait_ids()? {
            if !turns.iter().any(|other| {
                matches!(&other.supervisor,
                Supervisor::Child { child } if child.child_id == id
                    && child.parent_id == turn.actor.session_id.as_str())
            }) {
                return Err(
                    "foreground dispatch no longer has its transferable child; old brain is still serving".into()
                );
            }
        }
    }
    Ok(())
}

fn serr(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl RuntimeService {
    /// What a session answers, or None for a child that has ended since it was listed: it closes its actor a moment
    /// before it leaves the list. A main session that lost its actor is broken, which is an error.
    fn unless_ended<T>(&self, sid: &str, answer: std::result::Result<T, RuntimeError>) -> Hot<Option<T>> {
        match answer {
            Err(RuntimeError::ActorClosed) if !self.actor_exited(sid) => Ok(None),
            answer => answer.map(Some).map_err(serr),
        }
    }

    pub(super) fn hot_sessions(&self) -> Vec<(String, SessionActorHandle, Arc<SessionToolRunner>)> {
        let mut actors: Vec<_> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|(sid, st)| (sid.clone(), st.handle.clone(), st.session_tool_runner.clone()))
            .collect();
        actors.extend(self.registry.hot_child_actors());
        actors
    }
}

#[cfg(test)]
pub(super) mod busy_children_tests;
#[cfg(test)]
mod continue_tests;
#[cfg(test)]
mod tests;
