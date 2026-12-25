//! A turn in the resident process: the prompt goes in as one line, and the process stays for the next turn.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use harness_types::{BackendEvent, ModelEvent, ProviderError};
use serde_json::Value;
use tokio::task::{spawn_blocking, JoinHandle};
use tokio::time::{sleep_until, Instant};

use super::super::super::encode_stdin_user_message;
use super::super::super::resident::{Ready, Resident, ResidentLaunch, Slot};
use super::super::super::transcript::{submitted_steps, transcript_file_path, IncrementalTranscriptReader};
use super::{RateLimited, RunningTurn};
use crate::quota_reset::is_rate_limit_text;
use crate::AgyStreamParser;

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
                    .warn(format!("AGY_RESIDENT_FALLBACK: 常驻交互模式尚未投递消息（{reason}），回退至 -p 单次模式"));
                return true;
            }
            Err(Failure::NotReplayed(reason)) => self.events.fail(ProviderError::Transport {
                message: format!("AGY_RESIDENT_NOT_REPLAYED: 常驻回合投递后失败或投递状态不明，未重发（{reason}）"),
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
        let ready = self.ready(slot, process).await?;
        let conversation = &ready.conversation;
        if !slot.claim(conversation) {
            let reason = "AGY reports a conversation already owned by another session";
            return Err(Failure::NotReplayed(reason.to_owned()));
        }
        let thinking = Thinking::before_turn(self, conversation, is_new).await;
        if self.turn.cancel.is_cancelled() || slot.gone.is_cancelled() || self.signals.is_stopping() {
            return Err(Failure::Stopped);
        }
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

    /// Waits until the process has named its conversation.
    async fn ready(&mut self, slot: &Slot, process: Resident) -> Result<Ready, Failure> {
        let ready = match process {
            Resident::Ready(ready) => ready,
            Resident::Starting(ready) => {
                let started = tokio::select! {
                    biased;
                    _ = slot.gone.cancelled() => None,
                    started = self.stopped_within(ready) => started,
                };
                let started = started.ok_or(Failure::Stopped)?;
                started
                    .unwrap_or_else(|_| Err("AGY resident startup was dropped".to_owned()))
                    .map_err(Failure::NotSent)?
            }
        };
        if ready.process.stdout.is_closed() {
            return Err(Failure::NotSent("AGY resident exited before submission".to_owned()));
        }
        Ok(ready)
    }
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
                found = async { self.thinking.looking.as_mut().expect("checked by the guard").await }, if self.thinking.looking.is_some() => {
                    let grown = self.thinking.finish_look(found.ok());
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
            if !is_rate_limit_text(&message) {
                return Err(Failure::NotReplayed(message));
            }
            return Err(Failure::RateLimited(RateLimited {
                message,
                had_side_effects: self.parser.had_tool_step || self.run.tool_generation() != self.tools_before,
                last_tool: self.parser.last_active_tool,
                usage: None,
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
        run.signals.mark_stopping();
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

/// Follows the transcript to show what the model thinks in this turn.
struct Thinking {
    dir: Option<PathBuf>,
    conversation: String,
    prompt: String,
    /// None while a look is under way, and for good after one was lost.
    reader: Option<IncrementalTranscriptReader>,
    looking: Option<JoinHandle<IncrementalTranscriptReader>>,
    /// How many steps are older than this turn. None when nobody knows: old thinking must not look new.
    older: Option<usize>,
    generation: u64,
    known: usize,
    shown: HashSet<u64>,
}

impl Thinking {
    async fn before_turn(run: &RunningTurn, conversation: &str, is_new: bool) -> Self {
        let dir = run.turn.config.brain_dir.clone();
        let (mut reader, mut older) = (IncrementalTranscriptReader::new(), None);
        if let Some(dir) = dir.clone() {
            let conversation = conversation.to_owned();
            let first_look = spawn_blocking(move || {
                let older = reader.turn_start(&dir, &conversation);
                let no_file = || is_new && !transcript_file_path(&dir, &conversation).exists();
                let older = older.or_else(|| no_file().then_some(0));
                (reader, older)
            });
            (reader, older) = first_look.await.unwrap_or_default();
        }
        Self {
            dir,
            conversation: conversation.to_owned(),
            prompt: run.prompt.clone(),
            generation: reader.generation,
            known: reader.steps.len(),
            reader: Some(reader),
            looking: None,
            older,
            shown: HashSet::new(),
        }
    }

    fn can_look(&self) -> bool {
        self.dir.is_some() && self.older.is_some() && self.reader.is_some()
    }

    /// Reads what is new, off the async workers.
    fn look(&mut self) {
        if let (Some(dir), Some(mut reader)) = (self.dir.clone(), self.reader.take()) {
            let conversation = self.conversation.clone();
            self.looking = Some(spawn_blocking(move || {
                reader.refresh(&dir, &conversation);
                reader
            }));
        }
    }

    /// Takes the reader back. True when the transcript has grown.
    fn finish_look(&mut self, reader: Option<IncrementalTranscriptReader>) -> bool {
        self.looking = None;
        let Some(reader) = reader else { return false };
        if reader.generation != self.generation {
            // Another file: nobody knows which of its steps are new.
            self.older = None;
        }
        let known = std::mem::replace(&mut self.known, reader.steps.len());
        self.reader = Some(reader);
        self.known > known
    }

    /// The thinking after the prompt that has not been shown yet.
    fn new_events(&mut self) -> Vec<Result<BackendEvent, ProviderError>> {
        let (Some(older), Some(reader)) = (self.older, &self.reader) else { return Vec::new() };
        let steps = submitted_steps(reader.steps.get(older..).unwrap_or_default(), &self.prompt);
        let mut events = Vec::new();
        for step in steps.iter().skip(1).filter(|step| step["source"] == "MODEL") {
            if let (Some(index), Some(text)) =
                (step["step_index"].as_u64(), AgyStreamParser::extract_step_thinking(step))
            {
                if self.shown.insert(index) {
                    events.push(Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text: text.to_owned() })));
                }
            }
        }
        events
    }

    /// Everything that is still to be shown before the end of the turn.
    async fn rest(&mut self) -> Vec<Result<BackendEvent, ProviderError>> {
        if let Some(looking) = self.looking.take() {
            self.finish_look(looking.await.ok());
        }
        if self.can_look() {
            self.look();
            if let Some(looking) = self.looking.take() {
                self.finish_look(looking.await.ok());
            }
        }
        self.new_events()
    }
}
