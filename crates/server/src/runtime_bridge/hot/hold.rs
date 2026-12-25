//! Keeps the running Claude turns still for a hot switch.
//!
//! From the start of the drain every Claude turn is armed: it stops at its next batch boundary, and the MCP
//! server holds the tool calls it sends from then on. A command that runs can end, and no new one follows it.
//! Once nothing runs any more, every turn is parked where it stands and its output is fenced.

use super::*;
use crate::bridge_mcp::BridgeMcpServer;
use futures_util::future::join_all;
use tokio::time::Instant;

/// A turn that has not reached a batch boundary this long after it was armed is cut mid-stream.
const STREAM_CUT_AFTER: Duration = Duration::from_secs(3);
const STREAM_CUT_RETRY: Duration = Duration::from_millis(250);
const POLL: Duration = Duration::from_millis(50);

pub(super) struct ClaudeHold {
    deploy: u64,
    /// The session that asked for the switch. Its turn was armed when it did.
    deployer: Option<String>,
    bridge: Arc<ClaudeBridge>,
    mcp: Arc<BridgeMcpServer>,
    turns: Vec<HeldTurn>,
    /// What each turn waits for, for the message when the time is up.
    waiting: Mutex<BTreeMap<String, String>>,
}

struct HeldTurn {
    sid: String,
    run: String,
    armed: Instant,
}

impl ClaudeHold {
    pub(super) fn new(service: &RuntimeService, bridge: Arc<ClaudeBridge>, deploy: u64) -> Self {
        let deployer = service.hot_deployer.lock().unwrap().clone();
        Self {
            deploy,
            deployer: deployer.filter(|(id, _)| *id == deploy).map(|(_, sid)| sid),
            bridge,
            mcp: service.registry.bridge_mcp(),
            turns: Vec::new(),
            waiting: Mutex::default(),
        }
    }

    /// Arm every Claude turn that is not armed yet. False while one cannot stop, because it starts or ends.
    pub(super) async fn arm_all(&mut self) -> bool {
        let running = self.bridge.hot_active_turns();
        self.waiting.lock().unwrap().clear();
        self.turns.retain(|turn| running.iter().any(|(sid, run)| *sid == turn.sid && *run == turn.run));
        let new = running.iter().filter(|(sid, _)| !self.turns.iter().any(|turn| turn.sid == *sid));
        let armed = join_all(new.map(|(sid, run)| self.arm(sid, run))).await;
        self.turns.extend(armed.into_iter().flatten());
        self.turns.len() == running.len()
    }

    async fn arm(&self, sid: &str, run: &str) -> Option<HeldTurn> {
        if self.deployer.as_deref() != Some(sid) {
            let refused = match self.bridge.hot_control(sid, run, "hot_arm", self.deploy, None).await {
                Ok(reply) if reply["armed"] == true => None,
                Ok(_) => Some("it cannot park now".to_owned()),
                Err(error) => {
                    // The answer may be lost although the turn is armed.
                    let _ = self.bridge.hot_control(sid, run, "hot_release", self.deploy, None).await;
                    Some(error.to_string())
                }
            };
            if let Some(why) = refused {
                self.wait_for(sid, format!("arm session_id={sid} run_id={run} ({why})"));
                return None;
            }
        }
        // Only now: a turn that cannot park has to be able to end.
        self.mcp.hot_block_session(sid);
        Some(HeldTurn { sid: sid.to_owned(), run: run.to_owned(), armed: Instant::now() })
    }

    /// Stop every held turn where the next brain can take it over, all at the same time.
    /// Returns the session and the run of those that did not end by themselves before that.
    pub(super) async fn park_all(&self) -> Vec<(String, String)> {
        let parked = join_all(self.turns.iter().map(|turn| self.park(turn))).await;
        let turns = self.turns.iter().zip(parked).filter(|(_, parked)| *parked);
        turns.map(|(turn, _)| (turn.sid.clone(), turn.run.clone())).collect()
    }

    /// Park and fence one turn. The fence follows at once, because a turn that was cut mid-stream goes on
    /// in its bridge and could end while others are still being parked. False: the turn has ended.
    async fn park(&self, turn: &HeldTurn) -> bool {
        let HeldTurn { sid, run, armed } = turn;
        let at = format!("session_id={sid} run_id={run}");
        let mut cut = false;
        let mut next_cut = *armed + STREAM_CUT_AFTER;
        self.wait_for(sid, format!("park {at}"));
        while self.bridge.hot_active_turns().iter().any(|(s, r)| s == sid && r == run) {
            let parked = self.bridge.hot_is_parked(sid, run, self.deploy);
            // Calls admitted before the cut have to finish or freeze. Later ones come back after the verdict.
            if parked && (!cut || self.mcp.hot_session_inflight(sid) == 0) {
                match self.bridge.hot_control(sid, run, "hot_fence", self.deploy, None).await {
                    Ok(_) => {
                        self.waiting.lock().unwrap().remove(sid);
                        return true;
                    }
                    Err(error) => self.wait_for(sid, format!("fence {at} ({error})")),
                }
            } else {
                let held = self.mcp.hot_held_calls(sid).await;
                if !parked && !self.park_batch(turn, &held).await && Instant::now() >= next_cut {
                    next_cut = Instant::now() + STREAM_CUT_RETRY;
                    match self.bridge.hot_park_stream(sid, run, self.deploy).await {
                        Ok(()) => cut = true,
                        Err(why) => self.wait_for(sid, format!("park {at} (stream not cut: {why})")),
                    }
                }
            }
            tokio::time::sleep(POLL).await;
        }
        self.waiting.lock().unwrap().remove(sid);
        false
    }

    /// Park a turn whose tool batch is stopped by a held call.
    async fn park_batch(&self, HeldTurn { sid, run, .. }: &HeldTurn, held: &[String]) -> bool {
        !held.is_empty()
            && self.mcp.hot_session_inflight(sid) == 0
            && self.bridge.hot_park_held(sid, run, self.deploy, held).await.unwrap_or(false)
    }

    fn wait_for(&self, sid: &str, what: String) {
        self.waiting.lock().unwrap().insert(sid.to_owned(), what);
    }

    /// What still stops a turn from being armed or parked.
    pub(super) fn blockers(&self) -> Vec<String> {
        self.waiting.lock().unwrap().values().cloned().collect()
    }
}

impl RuntimeService {
    /// Whether everything that runs can be handed over. If not, no turn may be held: the drain waits for
    /// that work to end, and an AGY parent, for one, ends only after its Claude child.
    pub(super) async fn hot_can_hold(&self, native: &[(String, String)]) -> Hot<bool> {
        let children = self.registry.hot_child_actors();
        if self.registry.subagent_runs.lock().unwrap().keys().any(|sid| !children.iter().any(|(c, _, _)| c == sid)) {
            return Ok(false);
        }
        let claude = self.registry.claude_bridge().map(|bridge| bridge.hot_active_turns()).unwrap_or_default();
        for (sid, actor, _) in self.hot_sessions() {
            if claude.iter().chain(native).any(|(s, _)| *s == sid) {
                continue;
            }
            // A child that is just ending still has its report to write.
            let state = self.unless_ended(&sid, actor.snapshot().await)?.map(|now| now.state);
            if state != Some(harness_runtime::actor::SessionActorState::Idle) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
