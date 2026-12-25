//! A turn in the resident process: the prompt goes in as one line, and the process stays for the next turn.

mod thinking;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use harness_types::{BackendEvent, ProviderError};
use serde_json::Value;
use tokio::task::spawn_blocking;
use tokio::time::{sleep_until, Instant};

use super::{RateLimited, RunningTurn};
use crate::agy_bridge::encode_stdin_user_message;
use crate::agy_bridge::protocol::turn_usage;
use crate::agy_bridge::resident::{Ready, Resident, ResidentLaunch, Slot};
use crate::quota_reset::is_rate_limit_text;
use crate::AgyStreamParser;

use thinking::Thinking;

/// Why a turn has not got its result.
enum Failure {
    /// Nothing was sent yet, so the turn can still run as a `-p` call.
    NotSent(String),
    /// The prompt may have arrived. Sent once more, it would repeat what it did.
    NotReplayed(String),
    RateLimited(RateLimited),
    Stopped,
}

impl RunningTurn {
    /// Runs the turn in the resident process. True when that was not possible and nothing has been sent yet.
    pub(super) async fn run_resident(&mut self, retire: &AtomicBool) -> bool {
        match self.try_resident(retire).await {
            Ok(()) => {}
            Err(Failure::Stopped) => self.events.fail(ProviderError::Cancelled),
            Err(Failure::RateLimited(limited)) => {
                let quota = self.turn.usage_probe.query().await.ok();
                self.fail_rate_limited(limited, quota.as_ref());
            }
            Err(Failure::NotSent(reason)) => {
                eprintln!("warning: [agy_resident] session={} falling back to -p mode: {reason}", self.turn.session_id);
                self.events
                    .warn(format!("AGY_RESIDENT_FALLBACK: the resident mode had not delivered the message yet ({reason}); AGY runs once with -p instead"));
                return true;
            }
            Err(Failure::NotReplayed(reason)) => self.events.fail(ProviderError::Transport {
                message: format!("AGY_RESIDENT_NOT_REPLAYED: the resident turn failed after the message was delivered, or its delivery is not known; it is not sent again ({reason})"),
                retryable: false,
            }),
        }
        false
    }

    async fn try_resident(&mut self, retire: &AtomicBool) -> Result<(), Failure> {
        let (turn, launch) = (&self.turn, &self.launch);
        let launch = ResidentLaunch {
            bin: launch.bin.clone(),
            cwd: launch.cwd.clone(),
            model: turn.model_id.clone(),
            agent: launch.agent_name.clone(),
            conversation: turn.conversation(),
            settings: launch.settings.clone(),
            env: launch.env.clone(),
        };
        let is_new = launch.conversation.is_none();
        let (slot, process) = turn.residents.take(&turn.session_id, launch);
        let result = self.run_in(&slot, process, is_new, retire).await;
        if result.is_err() {
            slot.clear();
        }
        result
    }

    async fn run_in(
        &mut self,
        slot: &Slot,
        process: Resident,
        is_new: bool,
        retire: &AtomicBool,
    ) -> Result<(), Failure> {
        let (brain_dir, prompt) = (self.turn.config.brain_dir.clone(), self.prompt.clone());
        let prepared = tokio::select! {
            biased;
            _ = slot.gone.cancelled() => None,
            prepared = self.stopped_within(prepare(slot, process, brain_dir, prompt, is_new)) => prepared,
        };
        let (ready, thinking) = prepared.ok_or(Failure::Stopped)??;
        let conversation = &ready.conversation;
        let mut parser = AgyStreamParser::new(&self.turn.model_id, &self.launch.version, None);
        parser.saw_init = true;
        let mut first_events = Vec::new();
        parser.maybe_capture_conv(Some(conversation), &mut first_events);
        self.turn.session.lock().expect("session_state").conversation_id = Some(conversation.clone());
        self.events.send_all(first_events);
        let tools_before = self.tool_generation();
        let turn = ResidentTurn { run: self, slot, ready, parser, thinking, tools_before, confirmed: false };
        turn.follow(retire).await
    }
}

/// Everything that comes before the prompt.
async fn prepare(
    slot: &Slot,
    process: Resident,
    brain_dir: Option<PathBuf>,
    prompt: String,
    is_new: bool,
) -> Result<(Ready, Thinking), Failure> {
    let ready = process.ready().await.map_err(Failure::NotSent)?;
    if !slot.claim(&ready.conversation) {
        let reason = "AGY reports a conversation already owned by another session";
        return Err(Failure::NotReplayed(reason.to_owned()));
    }
    let thinking = Thinking::before_turn(brain_dir, ready.conversation.clone(), prompt, is_new).await;
    Ok((ready, thinking))
}

/// A turn whose prompt goes to the resident process.
struct ResidentTurn<'a> {
    run: &'a mut RunningTurn,
    slot: &'a Slot,
    ready: Ready,
    parser: AgyStreamParser,
    thinking: Thinking,
    tools_before: Option<u64>,
    /// `agy` has repeated the prompt. What it prints before that is not about this turn.
    confirmed: bool,
}

impl ResidentTurn<'_> {
    /// Sends the prompt and passes on what comes back until the result.
    async fn follow(mut self, retire: &AtomicBool) -> Result<(), Failure> {
        let config = &self.run.turn.config;
        let (confirm_limit, patience) = (config.transcript_stall_timeout, config.idle_timeout);
        let mut poll = tokio::time::interval(config.transcript_poll_interval.max(Duration::from_millis(10)));
        let activity = self.run.turn.mcp.as_ref().map(|mcp| mcp.tool_activity.clone()).unwrap_or_default();
        let (stdin, input) = (Arc::clone(&self.ready.process.stdin), encode_stdin_user_message(&self.run.prompt));
        let mut write = spawn_blocking(move || stdin.write_line(&input));
        let mut written = false;
        // Until the prompt is confirmed the limit is fixed, then it is for silence.
        let mut deadline = Instant::now() + confirm_limit;
        loop {
            let line = tokio::select! {
                biased;
                _ = self.slot.gone.cancelled() => return Err(self.stop(retire)),
                _ = self.run.turn.cancel.cancelled() => return Err(self.stop(retire)),
                _ = self.run.signals.stop_requested() => return Err(self.stop(retire)),
                result = &mut write, if !written => match result {
                    Ok(Ok(())) => {
                        written = true;
                        continue;
                    }
                    other => return Err(Failure::NotReplayed(format!("AGY resident stdin write: {other:?}"))),
                },
                _ = sleep_until(deadline), if !self.confirmed => {
                    return Err(Failure::NotReplayed("AGY did not acknowledge the input frame".to_owned()));
                }
                _ = activity.idle_until(deadline, patience), if self.confirmed => {
                    self.run.turn.stop_tools();
                    return Err(Failure::NotReplayed("AGY resident idle after acknowledgment; no result".to_owned()));
                }
                line = self.ready.process.stdout.recv() => line,
                _ = poll.tick(), if self.thinking.can_look() => {
                    self.thinking.look();
                    continue;
                }
                grown = self.thinking.looked() => {
                    self.run.events.send_all(self.thinking.new_events());
                    if grown && self.confirmed {
                        deadline = Instant::now() + patience;
                    }
                    continue;
                }
            };
            let Some(line) = line else {
                self.run.turn.stop_tools();
                return Err(Failure::NotReplayed("AGY closed stdout before result".to_owned()));
            };
            let Some((is_result, body)) = frame(&line) else { continue };
            if body["conversation_id"].as_str() != Some(&self.ready.conversation) {
                return Err(Failure::NotReplayed("AGY emitted a frame for an unexpected conversation".to_owned()));
            }
            self.confirmed |= body["step_type"] == "user_input";
            if is_result {
                return self.finish(&line, &body).await;
            }
            if self.confirmed {
                deadline = Instant::now() + patience;
                self.run.events.send_all(self.parser.feed_line(&line));
            }
        }
    }

    async fn finish(mut self, line: &str, result: &Value) -> Result<(), Failure> {
        self.run.events.send_all(self.thinking.rest().await);
        if result["status"] != "SUCCESS" {
            let message = result["error"].as_str().unwrap_or("AGY resident returned an error").to_owned();
            let usage = self.parser.result_usage(result).filter(|_| self.confirmed);
            if !is_rate_limit_text(&message) {
                self.run.events.send_all(usage.map(turn_usage));
                return Err(Failure::NotReplayed(message));
            }
            return Err(Failure::RateLimited(RateLimited {
                message,
                had_side_effects: self.parser.had_tool_step || self.run.tool_generation() != self.tools_before,
                last_tool: self.parser.last_active_tool,
                usage,
                killed: false,
            }));
        }
        if !self.confirmed {
            return Err(Failure::NotReplayed("AGY sent success before acknowledging input".to_owned()));
        }
        let last_events = self.parser.feed_line(line);
        // Whoever sees the last event may start the next turn at once.
        self.slot.put_back(self.ready);
        self.run.events.send_all(last_events);
        Ok(())
    }

    /// Ends the process, which still works on the turn. The next turn finds a new one, unless there shall be none.
    fn stop(self, retire: &AtomicBool) -> Failure {
        let Self { run, slot, ready, parser, .. } = self;
        drop(ready);
        run.turn.stop_tools();
        run.turn.interrupted(parser.last_active_tool);
        if !retire.load(Ordering::Acquire) {
            slot.restart();
        }
        run.events.send(Ok(BackendEvent::StateChanged { state: "interrupted".into() }));
        Failure::Stopped
    }
}

/// A line about a step, or the result of the turn. All others say nothing.
fn frame(line: &str) -> Option<(bool, Value)> {
    let mut frame: Value = serde_json::from_str(line).ok()?;
    match frame["event"].as_str()? {
        "step_update" => Some((false, frame["step_update"].take())),
        "result" => Some((true, frame["result"].take())),
        _ => None,
    }
}
