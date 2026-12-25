//! A turn as a single `-p` call: one process, or several when a rate limit comes before anything has happened.

use std::future::Future;
use std::ops::ControlFlow::{self, Break, Continue};
use std::sync::Arc;
use std::time::Duration;

use harness_types::{BackendEvent, ModelEvent, ProviderError};
use tokio::time::{sleep, sleep_until, timeout, Instant};

use super::super::super::encode_stdin_user_message;
use super::super::super::process::{AgyProcess, Exit, Output};
use super::super::super::protocol::ThinkingPoll;
use super::{timed_out, RateLimited, RunningTurn};
use crate::AgyStreamParser;

const THINKING_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How long a killed process may take to go.
pub(in crate::agy_bridge) const REAP_LIMIT: Duration = Duration::from_secs(2);

impl RunningTurn {
    pub(super) async fn run_print(&mut self) {
        let mut retries = 0;
        while let Some(limited) = self.run_process().await {
            let probe = Arc::clone(&self.turn.usage_probe);
            let quota = self.stopped_within(async move { probe.query().await.ok() }).await.flatten();
            let config = &self.turn.config;
            let exhausted = quota.as_ref().is_some_and(|q| q.bucket_for_model(&self.turn.model_id).is_exhausted());
            let last =
                exhausted || limited.had_side_effects || limited.killed || retries >= config.rate_limit_max_retries;
            if last {
                return self.fail_rate_limited(limited, quota.as_ref());
            }
            let delay = config.rate_limit_initial_backoff.saturating_mul(1 << retries.min(6));
            retries += 1;
            if self.signals.is_stopping() || self.stopped_within(sleep(delay)).await.is_none() {
                self.events.send_all(limited.usage.map(Ok));
                return self.events.fail(ProviderError::Cancelled);
            }
        }
    }

    /// Waits for `work`, but not longer than until the turn is to stop.
    async fn stopped_within<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            _ = self.turn.cancel.cancelled() => {}
            _ = self.signals.stop_requested() => {}
            done = work => return Some(done),
        }
        self.signals.mark_stopping();
        None
    }

    /// Runs the program once. Returns the rate limit if one ended it; otherwise the turn has got its last event.
    async fn run_process(&mut self) -> Option<RateLimited> {
        let conversation = self.turn.conversation();
        let args = match self.args(conversation.as_deref()) {
            Ok(args) => args,
            Err(error) => {
                self.events.fail(error);
                return None;
            }
        };
        self.remember_launch(args.clone());
        let turn = &self.turn;
        let mut parser = AgyStreamParser::new(&turn.model_id, &self.launch.version, turn.config.brain_dir.clone());
        parser.conversation_id = conversation;
        parser.scoped_usage = turn.scoped_usage;
        // The transcript of a resumed conversation holds earlier turns: their thinking is not new.
        let _ = parser.poll_thinking_async().await;
        let tools_before = turn.mcp.as_ref().map(|mcp| mcp.tool_activity.generation());
        let process = match self.start_process(args).await {
            Ok(process) => process,
            Err(error) => {
                self.events.fail(error);
                return None;
            }
        };
        let pid = process.pid;
        self.turn.live_pids.lock().expect("live_pids").insert(pid);
        let attempt = Attempt { run: self, process, parser, thinking: None, rate_limit: None, grace: None };
        let limited = attempt.run(tools_before).await;
        self.turn.live_pids.lock().expect("live_pids").remove(&pid);
        limited
    }

    async fn start_process(&mut self, args: Vec<String>) -> Result<AgyProcess, ProviderError> {
        let (launch, runner) = (&self.launch, Arc::clone(&self.turn.runner));
        let input = encode_stdin_user_message(&self.prompt);
        let started =
            AgyProcess::start(runner, launch.bin.clone(), args, launch.cwd.clone(), input, launch.env.clone());
        match self.stopped_within(timeout(self.turn.config.startup_timeout, started)).await {
            None => Err(ProviderError::Cancelled),
            Some(Ok(Ok(process))) => process,
            Some(_) => Err(timed_out("spawn deadline exceeded")),
        }
    }
}

/// One process of a turn.
struct Attempt<'a> {
    run: &'a mut RunningTurn,
    process: AgyProcess,
    parser: AgyStreamParser,
    /// A read of the transcript in the background. Only the transcript holds the thinking.
    thinking: Option<ThinkingPoll>,
    /// The last rate limit the program reported, as long as the model has not gone on after it.
    rate_limit: Option<String>,
    /// Set once the turn is to stop but a tool still runs: until then it may finish.
    grace: Option<Instant>,
}

/// How a process ended.
enum End {
    Exited(Exit),
    Killed(Exit),
    /// Killed for its silence, which the caller already knows.
    Silent,
}

impl Attempt<'_> {
    async fn run(mut self, tools_before: Option<u64>) -> Option<RateLimited> {
        let (killed, (code, stderr)) = match self.follow().await {
            End::Exited(exit) => (false, exit),
            End::Killed(exit) => (true, exit),
            End::Silent => return None,
        };
        if !self.parser.emitted_finished {
            self.last_thinking().await;
        }
        let interrupted = killed && !self.parser.saw_result;
        if interrupted {
            self.run.turn.interrupted(self.parser.last_active_tool.clone());
        }
        let last_events = self.parser.finish_on_exit(code, killed, &stderr);
        let message = self.parser.rate_limited_message.take().or(self.rate_limit.take());
        if let Some(message) = message.filter(|_| !self.parser.emitted_finished && !interrupted) {
            let tools = self.run.turn.mcp.as_ref().map(|mcp| mcp.tool_activity.generation());
            return Some(RateLimited {
                message,
                had_side_effects: self.parser.had_tool_step || tools != tools_before,
                last_tool: self.parser.last_active_tool.clone(),
                usage: self.parser.rate_limited_summary.take().map(|usage| self.parser.usage_event(usage, true)),
                killed,
            });
        }
        self.run.events.send_all(last_events);
        None
    }

    /// Passes the output on until the process has ended.
    async fn follow(&mut self) -> End {
        let config = &self.run.turn.config;
        let (patience, grace_period) = (config.turn_timeout.min(config.idle_timeout), config.tool_grace_period);
        let activity = self.run.turn.mcp.as_ref().map(|mcp| mcp.tool_activity.clone()).unwrap_or_default();
        // The limit is for silence: only output of the program moves it.
        let mut deadline = Instant::now() + patience;
        let mut poll = tokio::time::interval(THINKING_POLL_INTERVAL);
        loop {
            let grace = self.grace;
            let step = tokio::select! {
                biased;
                _ = self.run.turn.cancel.cancelled(), if grace.is_none() => self.on_stop(grace_period),
                _ = self.run.signals.stop_requested() => self.on_stop(grace_period),
                _ = async { sleep_until(grace.expect("checked by the guard")).await }, if grace.is_some() => Break(()),
                _ = activity.idle_until(deadline, patience), if grace.is_none() => {
                    self.kill().await;
                    self.run.events.fail(timed_out("no output or turn deadline exceeded，回合失败"));
                    let _ = timeout(REAP_LIMIT, self.process.exited()).await;
                    return End::Silent;
                }
                _ = poll.tick(), if self.thinking.is_none() && !self.parser.emitted_finished => {
                    self.thinking = self.parser.spawn_thinking_poll();
                    Continue(())
                }
                polled = async { self.thinking.as_mut().expect("checked by the guard").await }, if self.thinking.is_some() => {
                    self.thinking = None;
                    self.run.events.send_all(self.parser.finish_thinking_poll(polled));
                    Continue(())
                }
                output = self.process.next() => match output {
                    Output::Line(line) => {
                        deadline = Instant::now() + patience;
                        self.on_line(&line).await;
                        if self.grace.is_some() && self.parser.active_tool.is_none() { Break(()) } else { Continue(()) }
                    }
                    Output::Exit(exit) => return End::Exited(exit),
                },
            };
            if step.is_break() {
                return End::Killed(self.kill_and_read_rest().await);
            }
        }
    }

    /// The first request lets a running tool finish. Without one, or at the second request, the process is killed.
    fn on_stop(&mut self, grace_period: Duration) -> ControlFlow<()> {
        self.run.signals.mark_stopping();
        if self.grace.is_some() || self.parser.active_tool.is_none() {
            return Break(());
        }
        self.grace = Some(Instant::now() + grace_period);
        Continue(())
    }

    async fn kill(&self) {
        self.run.turn.stop_tools();
        self.process.kill().await;
    }

    async fn kill_and_read_rest(&mut self) -> Exit {
        self.kill().await;
        let rest = async {
            loop {
                match self.process.next().await {
                    Output::Line(line) => self.on_line(&line).await,
                    Output::Exit(exit) => return exit,
                }
            }
        };
        timeout(REAP_LIMIT, rest).await.unwrap_or_default()
    }

    async fn on_line(&mut self, line: &str) {
        let mut events = self.parser.feed_line(line);
        if let Some(id) = &self.parser.conversation_id {
            self.run.turn.session.lock().expect("session_state").conversation_id = Some(id.clone());
        }
        if self.parser.emitted_finished {
            let is_end = |event: &_| matches!(event, Ok(BackendEvent::Model(ModelEvent::Finished { .. })));
            let end = events.split_off(events.iter().position(is_end).unwrap_or(events.len()));
            self.run.events.send_all(events);
            self.last_thinking().await;
            self.run.events.send_all(end);
        } else if let Some(message) = self.parser.rate_limited_message.take() {
            self.rate_limit = Some(message);
        } else {
            if events.iter().any(|event| matches!(event, Ok(BackendEvent::Model(_) | BackendEvent::AgyUsage { .. }))) {
                self.rate_limit = None;
            }
            self.run.events.send_all(events);
        }
    }

    /// Passes on everything the model has thought. Read later, it would come after the end of the turn.
    async fn last_thinking(&mut self) {
        if let Some(poll) = self.thinking.take() {
            self.run.events.send_all(self.parser.finish_thinking_poll(poll.await));
        }
        self.run.events.send_all(self.parser.poll_thinking_async().await);
    }
}
