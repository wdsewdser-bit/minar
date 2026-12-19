//! Persistent AGY NDJSON transport. Only one frame is in flight per process.
use harness_types::{BackendEvent, ProviderError};
use serde_json::Value;
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Stdio},
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::resident::{submitted_steps, IncrementalTranscriptReader, ResidentTurnOutcome};
use super::{
    build_turn_argv, encode_stdin_user_message, resolve_agy_bin, AgyBridgeConfig, AgyCommandRunner,
    AgyMcpSessionEnv, AgySessionState, AgyStreamParser,
};

pub trait ResidentStdin: Send + Sync {
    fn write_line(&self, line: &str) -> std::io::Result<()>;
}
struct Pipe(Mutex<ChildStdin>);
impl ResidentStdin for Pipe {
    fn write_line(&self, line: &str) -> std::io::Result<()> {
        let mut pipe = self.0.lock().expect("resident stdin");
        pipe.write_all(line.as_bytes())?;
        pipe.flush()
    }
}

pub struct SpawnedAgyResident {
    pub pid: u32,
    pub stdin: Arc<dyn ResidentStdin>,
    pub stdout: mpsc::UnboundedReceiver<String>,
    pub kill: Box<dyn Fn() + Send + Sync>,
}
impl Drop for SpawnedAgyResident {
    fn drop(&mut self) {
        (self.kill)();
    }
}

pub(super) fn spawn_system_resident(
    bin: &Path,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
) -> Result<SpawnedAgyResident, ProviderError> {
    fn unavailable(error: impl std::fmt::Display) -> ProviderError {
        ProviderError::Transport {
            message: format!("resident spawn: {error}"),
            retryable: true,
        }
    }
    let mut cmd = harness_process::command(bin);
    cmd.args(args)
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    let (mut child, kill, root_exited): (Child, Box<dyn Fn() + Send + Sync>, _) = {
        let job = harness_tools::JobObject::new().map_err(unavailable)?;
        let child = harness_tools::spawn_in_job(&mut cmd, &job).map_err(unavailable)?;
        let job = Arc::new(Mutex::new(Some(job)));
        let waiter = Arc::downgrade(&job);
        let cleanup = |job: &Mutex<Option<harness_tools::JobObject>>| {
            if let Some(job) = job.lock().expect("resident job").take() {
                let _ = job.terminate(1);
            }
        };
        (child, Box::new(move || cleanup(&job)), move || {
            if let Some(job) = waiter.upgrade() {
                cleanup(&job);
            }
        })
    };
    #[cfg(unix)]
    let (mut child, kill, root_exited): (Child, Box<dyn Fn() + Send + Sync>, _) = {
        use std::os::unix::process::CommandExt;
        let child = cmd.process_group(0).spawn().map_err(unavailable)?;
        let pid = child.id();
        let kill_group = move || {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        };
        (child, Box::new(kill_group), kill_group)
    };
    let pid = child.id();
    let stdin = Arc::new(Pipe(Mutex::new(child.stdin.take().expect("piped stdin"))));
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let _ = child.wait();
        root_exited();
    });
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
        drop(tx);
    });
    Ok(SpawnedAgyResident {
        pid,
        stdin,
        stdout: rx,
        kill,
    })
}

#[derive(Clone, PartialEq, Eq)]
struct Launch {
    bin: PathBuf,
    cwd: PathBuf,
    model: String,
    agent: String,
    conversation: Option<String>,
    settings: String,
    env: Vec<(String, String)>,
}

struct Ready {
    process: SpawnedAgyResident,
    cid: String,
}
type Warm = oneshot::Receiver<Result<Ready, String>>;
enum Process {
    Warming(Warm),
    Ready(Ready),
}
pub(super) struct Entry {
    id: Arc<()>,
    launch: Launch,
    stop: CancellationToken,
    process: Option<Process>,
}
impl Drop for Entry {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}
pub(super) type Residents = Arc<Mutex<HashMap<String, Entry>>>;

fn start(config: &AgyBridgeConfig, runner: &Arc<dyn AgyCommandRunner>, launch: Launch) -> Entry {
    let stop = CancellationToken::new();
    let worker_stop = stop.clone();
    let deadline = config.startup_timeout;
    let (tx, rx) = oneshot::channel();
    let l = launch.clone();
    let slot_launch = launch.clone();
    let runner = runner.clone();
    tokio::spawn(async move {
        let work = async {
            let (spawn_tx, spawn_rx) = oneshot::channel();
            tokio::task::spawn_blocking(move || {
                let result =
                    build_turn_argv(&l.model, &l.agent, l.conversation.as_deref(), &l.settings)
                        .and_then(|args| runner.spawn_resident(&l.bin, &args, &l.cwd, &l.env));
                // The Job owner is part of the message, even if the receiver has gone away.
                let _ = spawn_tx.send(result);
            });
            let mut process = spawn_rx
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            let line = process
                .stdout
                .recv()
                .await
                .ok_or("AGY exited before init")?;
            let v: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
            if v["event"] != "init" {
                return Err("AGY did not send init".to_owned());
            }
            let cid = v["conversation_id"]
                .as_str()
                .filter(|s| valid_id(s))
                .ok_or("invalid init conversation ID")?;
            if launch.conversation.as_deref().is_some_and(|old| old != cid) {
                return Err("AGY did not resume expected conversation".to_owned());
            }
            Ok(Ready {
                process,
                cid: cid.to_owned(),
            })
        };
        tokio::select! {
            _ = worker_stop.cancelled() => {},
            result = tokio::time::timeout(deadline, work) => {
                let _ = tx.send(result.unwrap_or_else(|_| Err("AGY resident startup timed out".to_owned())));
            }
        }
    });
    // The task needs to own launch above; this slot is the join point for the next turn.
    Entry {
        id: Arc::new(()),
        launch: slot_launch,
        stop,
        process: Some(Process::Warming(rx)),
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(super) fn kill_and_remove_resident(map: &Residents, sid: &str) -> bool {
    let old = map.lock().expect("resident sessions").remove(sid);
    old.is_some()
}

pub(super) fn prewarm_model(
    config: &AgyBridgeConfig,
    runner: &Arc<dyn AgyCommandRunner>,
    map: &Residents,
    sid: &str,
    model: &str,
) {
    let mut map = map.lock().expect("resident sessions");
    if let Some(entry) = map.get_mut(sid) {
        if entry.process.is_some()
            && entry.launch.model != model
            && entry.launch.conversation.is_some()
        {
            let mut launch = entry.launch.clone();
            launch.model = model.to_owned();
            let old = map.remove(sid);
            drop(old);
            map.insert(sid.to_owned(), start(config, runner, launch));
        }
    }
}

fn same_slot(map: &mut HashMap<String, Entry>, sid: &str, id: &Arc<()>) -> bool {
    map.get(sid).is_some_and(|e| Arc::ptr_eq(&e.id, id))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_resident_turn_attempt(
    config: &AgyBridgeConfig,
    runner: &Arc<dyn AgyCommandRunner>,
    map: &Residents,
    state: &Arc<Mutex<AgySessionState>>,
    sid: &str,
    model: &str,
    agent: &str,
    version: &str,
    cwd: &Path,
    settings: &str,
    env: &[(String, String)],
    mcp: &Option<AgyMcpSessionEnv>,
    prompt: &str,
    cid: Option<String>,
    tool_cancel: &CancellationToken,
    cancel: &CancellationToken,
    cancel_rx: &mut mpsc::UnboundedReceiver<()>,
    cancel_started: &std::sync::atomic::AtomicBool,
    retire_on_finish: &std::sync::atomic::AtomicBool,
    events: &mpsc::UnboundedSender<Result<BackendEvent, ProviderError>>,
) -> ResidentTurnOutcome {
    use ResidentTurnOutcome::*;
    let mut launch = Launch {
        bin: resolve_agy_bin(config.agy_bin.as_deref()),
        cwd: cwd.to_owned(),
        model: model.into(),
        agent: agent.into(),
        conversation: cid,
        settings: settings.into(),
        env: env.to_vec(),
    };
    let (slot, lifetime, process) = {
        let mut all = map.lock().expect("resident sessions");
        if all
            .get(sid)
            .is_none_or(|e| e.launch != launch || e.process.is_none())
        {
            drop(all.remove(sid));
            all.insert(sid.to_owned(), start(config, runner, launch.clone()));
        }
        let e = all.get_mut(sid).unwrap();
        (e.id.clone(), e.stop.clone(), e.process.take().unwrap())
    };
    let retire = || {
        let mut all = map.lock().expect("resident sessions");
        if same_slot(&mut all, sid, &slot) {
            all.remove(sid);
        }
    };
    let new_conversation = launch.conversation.is_none();
    let mut ready = match process {
        Process::Ready(ready) => ready,
        Process::Warming(rx) => {
            let r = tokio::select! { biased;
                _ = lifetime.cancelled() => { let _ = events.send(Err(ProviderError::Cancelled)); return Cancelled; },
                _ = cancel.cancelled() => { retire(); let _ = events.send(Err(ProviderError::Cancelled)); return Cancelled; },
                Some(()) = cancel_rx.recv() => { retire(); let _ = events.send(Err(ProviderError::Cancelled)); return Cancelled; },
                result = rx => result.unwrap_or_else(|_| Err("AGY resident startup was dropped".into())),
            };
            match r {
                Ok(ready) => ready,
                Err(e) => {
                    retire();
                    return FallbackToPrint(e);
                }
            }
        }
    };
    if ready.process.stdout.is_closed() {
        retire();
        return FallbackToPrint("AGY resident exited before submission".into());
    }
    // Assign only the ID attested by this process, never one guessed from transcript directories.
    {
        let mut all = map.lock().expect("resident sessions");
        if !same_slot(&mut all, sid, &slot) {
            let _ = events.send(Err(ProviderError::Cancelled));
            return Cancelled;
        }
        if all
            .iter()
            .any(|(key, e)| key != sid && e.launch.conversation.as_deref() == Some(&ready.cid))
        {
            all.remove(sid);
            return FailedAfterDispatch(
                "AGY reports a conversation already owned by another session".into(),
            );
        }
        launch.conversation = Some(ready.cid.clone());
        all.get_mut(sid).unwrap().launch = launch.clone();
    }
    let (transcript, mut baseline) = match config.brain_dir.clone() {
        Some(dir) => {
            let cid = ready.cid.clone();
            tokio::task::spawn_blocking(move || {
                let mut reader = IncrementalTranscriptReader::new();
                let baseline = reader.turn_start(&dir, &cid).or_else(|| {
                    (new_conversation && !super::transcript_file_path(&dir, &cid).exists())
                        .then_some(0)
                });
                (reader, baseline)
            })
            .await
            .unwrap_or_else(|_| (IncrementalTranscriptReader::new(), None))
        }
        None => (IncrementalTranscriptReader::new(), None),
    };
    let generation = transcript.generation;
    let mut transcript = Some(transcript);
    let mut transcript_poll: Option<
        tokio::task::JoinHandle<(IncrementalTranscriptReader, usize)>,
    > = None;
    let mut emitted_thought = std::collections::HashSet::new();
    let mut parser = AgyStreamParser::new(model, version, None);
    parser.saw_init = true;
    if cancel.is_cancelled() || lifetime.is_cancelled() || cancel_rx.try_recv().is_ok() {
        retire();
        let _ = events.send(Err(ProviderError::Cancelled));
        return Cancelled;
    }
    let mut initial_events = Vec::new();
    parser.maybe_capture_conv(Some(&ready.cid), &mut initial_events);
    state.lock().expect("session state").conversation_id = Some(ready.cid.clone());
    for event in initial_events {
        let _ = events.send(event);
    }

    let input = encode_stdin_user_message(prompt);
    let pipe = ready.process.stdin.clone();
    let write = tokio::task::spawn_blocking(move || pipe.write_line(&input));
    tokio::pin!(write);
    let mut wrote = false;
    let mut accepted = false;
    let acknowledgment = tokio::time::sleep(config.transcript_stall_timeout);
    tokio::pin!(acknowledgment);
    let mut tick = tokio::time::interval(
        config
            .transcript_poll_interval
            .max(std::time::Duration::from_millis(10)),
    );
    let tool_generation = mcp.as_ref().map(|m| m.tool_activity.generation());
    let activity = mcp.as_ref().map(|m| m.tool_activity.clone()).unwrap_or_default();
    let mut idle = tokio::time::Instant::now() + config.idle_timeout;
    loop {
        let line = tokio::select! { biased;
            _ = lifetime.cancelled() => None,
            _ = cancel.cancelled() => None,
            Some(()) = cancel_rx.recv() => None,
            result = &mut write, if !wrote => {
                match result { Ok(Ok(())) => { wrote = true; continue; }, other => { retire(); return FailedAfterDispatch(format!("AGY resident stdin write: {other:?}")); } }
            },
            _ = &mut acknowledgment, if !accepted => { retire(); return FailedAfterDispatch("AGY did not acknowledge the input frame".into()); },
            _ = activity.idle_until(idle, config.idle_timeout), if accepted => {
                retire();
                return FailedAfterDispatch("AGY resident idle after acknowledgment; no result".into());
            },
            line = ready.process.stdout.recv() => Some(line),
            _ = tick.tick(), if baseline.is_some() && transcript_poll.is_none() => {
                if let (Some(dir), Some(mut reader)) = (config.brain_dir.clone(), transcript.take()) {
                    let cid = ready.cid.clone();
                    let previous = reader.steps.len();
                    transcript_poll = Some(tokio::task::spawn_blocking(move || {
                        reader.refresh(&dir, &cid);
                        (reader, previous)
                    }));
                }
                continue;
            },
            polled = async {
                transcript_poll.as_mut().expect("checked by guard").await
            }, if transcript_poll.is_some() => {
                transcript_poll = None;
                if let Ok((reader, previous)) = polled {
                    emit_thoughts_from_reader(
                        &reader,
                        &mut baseline,
                        generation,
                        prompt,
                        &mut emitted_thought,
                        events,
                    );
                    if reader.steps.len() > previous {
                        idle = tokio::time::Instant::now() + config.idle_timeout;
                    }
                    transcript = Some(reader);
                } else {
                    baseline = None;
                }
                continue;
            },
        };
        let Some(line) = line else {
            cancel_started.store(true, std::sync::atomic::Ordering::Release);
            drop(ready); // kill the entire old tree and drop old stdout before waking the replacement
            tool_cancel.cancel();
            if let Some(token) = mcp.as_ref().and_then(|m| m.tool_cancel.as_ref()) {
                token.cancel();
            }
            {
                let mut state = state.lock().expect("session state");
                state.was_interrupted = true;
                state.last_active_tool = parser.last_active_tool;
            }
            let mut all = map.lock().expect("resident sessions");
            if same_slot(&mut all, sid, &slot) && !lifetime.is_cancelled() {
                if retire_on_finish.load(std::sync::atomic::Ordering::Acquire) {
                    all.remove(sid);
                } else {
                    all.insert(sid.to_owned(), start(config, runner, launch));
                }
            }
            let _ = events.send(Ok(BackendEvent::StateChanged {
                state: "interrupted".into(),
            }));
            let _ = events.send(Err(ProviderError::Cancelled));
            return Cancelled;
        };
        let Some(line) = line else {
            retire();
            return FailedAfterDispatch("AGY closed stdout before result".into());
        };
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let kind = v["event"].as_str().unwrap_or("");
        let body = match kind {
            "step_update" => &v["step_update"],
            "result" => &v["result"],
            _ => continue,
        };
        if body["conversation_id"].as_str() != Some(&ready.cid) {
            retire();
            return FailedAfterDispatch(
                "AGY emitted a frame for an unexpected conversation".into(),
            );
        }
        idle = tokio::time::Instant::now() + config.idle_timeout;
        if body["step_type"] == "user_input" {
            accepted = true;
        }
        if !accepted && kind != "result" {
            continue;
        }
        if kind == "result" {
            if let Some(handle) = transcript_poll.take() {
                if let Ok((reader, _)) = handle.await {
                    transcript = Some(reader);
                }
            }
            if let (Some(_start), Some(dir), Some(mut reader)) = (
                baseline,
                config.brain_dir.clone(),
                transcript.take(),
            ) {
                let cid = ready.cid.clone();
                if let Ok(reader) = tokio::task::spawn_blocking(move || {
                    reader.refresh(&dir, &cid);
                    reader
                })
                .await
                {
                    emit_thoughts_from_reader(
                        &reader,
                        &mut baseline,
                        generation,
                        prompt,
                        &mut emitted_thought,
                        events,
                    );
                }
            }
            if body["status"] != "SUCCESS" {
                let detail = body["error"]
                    .as_str()
                    .unwrap_or("AGY resident returned an error")
                    .to_owned();
                retire();
                if super::is_rate_limit_text(&detail) {
                    return RateLimited {
                        message: detail,
                        conv_id: launch.conversation,
                        had_side_effects: parser.had_tool_step
                            || mcp.as_ref().is_some_and(|m| {
                                Some(m.tool_activity.generation()) != tool_generation
                            }),
                        last_tool: parser.last_active_tool,
                    };
                }
                return FailedAfterDispatch(detail);
            }
            if !accepted {
                retire();
                return FailedAfterDispatch("AGY sent success before acknowledging input".into());
            }
            let parsed = parser.feed_line(&line);
            let mut all = map.lock().expect("resident sessions");
            if same_slot(&mut all, sid, &slot) {
                all.get_mut(sid).unwrap().process = Some(Process::Ready(ready));
            }
            drop(all);
            for event in parsed {
                let _ = events.send(event);
            }
            return Completed;
        }
        for event in parser.feed_line(&line) {
            let _ = events.send(event);
        }
    }
}

fn emit_thoughts_from_reader(
    reader: &IncrementalTranscriptReader,
    baseline: &mut Option<usize>,
    generation: u64,
    prompt: &str,
    seen: &mut std::collections::HashSet<u64>,
    events: &mpsc::UnboundedSender<Result<BackendEvent, ProviderError>>,
) {
    let Some(start) = *baseline else {
        return;
    };
    if reader.generation != generation {
        *baseline = None;
        return;
    }
    for step in submitted_steps(reader.steps.get(start..).unwrap_or_default(), prompt)
        .iter()
        .skip(1)
    {
        if step["source"] != "MODEL" {
            continue;
        }
        if let (Some(index), Some(text)) = (
            step["step_index"].as_u64(),
            AgyStreamParser::extract_step_thinking(step),
        ) {
            if seen.insert(index) {
                let _ = events.send(Ok(BackendEvent::Model(
                    harness_types::ModelEvent::ReasoningDelta {
                        text: text.to_owned(),
                    },
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct NoInput;
    impl ResidentStdin for NoInput {
        fn write_line(&self, _: &str) -> std::io::Result<()> { unreachable!() }
    }

    #[test]
    fn process_owner_is_dropped_even_when_spawn_result_has_already_been_sent() {
        for drop_first in [false, true] {
            let killed = Arc::new(AtomicUsize::new(0));
            let flags = killed.clone();
            let (_, stdout) = mpsc::unbounded_channel();
            let process = SpawnedAgyResident { pid: 0, stdin: Arc::new(NoInput), stdout,
                kill: Box::new(move || { flags.fetch_add(1, Ordering::SeqCst); }) };
            let (tx, rx) = oneshot::channel();
            if drop_first { drop(rx); assert!(tx.send(process).is_err()); }
            else { assert!(tx.send(process).is_ok()); assert_eq!(killed.load(Ordering::SeqCst),0); drop(rx); }
            assert_eq!(killed.load(Ordering::SeqCst),1);
        }
    }
}
