//! The keeper owns OS process trees and raw log bytes, never daemon or browser sessions.

mod client;
mod tail;
mod tree;

pub(crate) use client::ProcessClient;

use base64::{prelude::BASE64_STANDARD, Engine as _};
use harness_process::{
    browser,
    keeper::{KeeperProcesses, OutputChunk, OutputStream, ProcessOutput, ProcessStatus, SpawnProcess},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{self, Write},
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tree::Tree;

/// A process under its id. Empty while it is being created.
type Slot = Arc<Mutex<Option<Tree>>>;

#[derive(Clone, Default)]
pub(crate) struct ProcessBroker(Arc<Mutex<HashMap<String, Slot>>>);

/// Requests to a keeper. Brain and keeper may be of different versions, so the form of each stays, and a new field is
/// optional.
#[derive(Serialize, Deserialize)]
#[serde(tag = "op")]
pub(crate) enum CommandMessage {
    #[serde(rename = "process_spawn")]
    Spawn { spec: SpawnProcess },
    #[serde(rename = "process_status")]
    Status { id: String },
    /// Answered with a list of numbers, unless the reader says that it knows base64.
    #[serde(rename = "process_read")]
    Read {
        id: String,
        stream: OutputStream,
        offset: u64,
        #[serde(default)]
        base64: bool,
    },
    /// The bytes are a list of numbers or base64.
    #[serde(rename = "process_write")]
    Write {
        id: String,
        bytes: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base64: Option<String>,
    },
    #[serde(rename = "process_stop")]
    Stop { id: String },
    #[serde(rename = "process_forget")]
    Forget { id: String },
}

/// An output chunk in base64, a third of the size of its list of numbers.
#[derive(Serialize, Deserialize)]
struct TextChunk {
    start: u64,
    end: u64,
    data: String,
    eof: bool,
}

impl From<OutputChunk> for TextChunk {
    fn from(OutputChunk { start, end, data, eof }: OutputChunk) -> Self {
        Self { start, end, data: BASE64_STANDARD.encode(data), eof }
    }
}

impl TryFrom<TextChunk> for OutputChunk {
    type Error = io::Error;

    fn try_from(TextChunk { start, end, data, eof }: TextChunk) -> io::Result<Self> {
        Ok(Self { start, end, data: decode(&data)?, eof })
    }
}

fn decode(text: &str) -> io::Result<Vec<u8>> {
    BASE64_STANDARD.decode(text).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

impl ProcessBroker {
    fn with<T>(&self, id: &str, run: impl FnOnce(&mut Tree) -> io::Result<T>) -> io::Result<T> {
        let unknown = || io::Error::new(io::ErrorKind::NotFound, "unknown keeper process");
        let slot = self.0.lock().unwrap().get(id).cloned().ok_or_else(unknown)?;
        let mut tree = slot.lock().unwrap();
        run(tree.as_mut().ok_or_else(unknown)?)
    }

    /// Creates a process under an id that no running one has. The table stays free meanwhile: this takes seconds on a
    /// busy machine, and every other process needs the table for its status and its output.
    fn start(&self, id: &str, create: impl FnOnce() -> io::Result<Tree>) -> io::Result<Slot> {
        let slot = Slot::default();
        let mut tree = slot.lock().unwrap();
        {
            let mut processes = self.0.lock().unwrap();
            if let Some(current) = processes.get(id) {
                let status = current.lock().unwrap().as_mut().map(Tree::status).transpose()?;
                if status.is_some_and(|status| status.running) {
                    return Err(io::Error::new(io::ErrorKind::AlreadyExists, "keeper process already running"));
                }
            }
            processes.insert(id.to_owned(), slot.clone());
        }
        let created = create().map(|new| *tree = Some(new));
        drop(tree);
        if let Err(error) = created {
            self.0.lock().unwrap().retain(|_, kept| !Arc::ptr_eq(kept, &slot));
            return Err(error);
        }
        Ok(slot)
    }

    /// Runs a request and answers it. A new process is stopped again when the answer cannot be delivered: whoever
    /// asked for it has given up and counts the start as failed.
    pub(crate) async fn serve(&self, command: CommandMessage, link: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        let id = match &command {
            CommandMessage::Spawn { spec } => Some(spec.id.clone()),
            _ => None,
        };
        let broker = self.clone();
        let result = tokio::task::spawn_blocking(move || broker.run(command)).await.map_err(io::Error::other)?;
        let started = id.filter(|_| result.is_ok());
        let response = result.unwrap_or_else(|error| json!({"ok":false,"error":error.to_string()}));
        let answered = link.write_all(format!("{response}\n").as_bytes()).await;
        if let (Err(_), Some(id)) = (&answered, started) {
            let broker = self.clone();
            let _ = tokio::task::spawn_blocking(move || broker.stop(&id).and_then(|_| broker.forget(&id))).await;
        }
        answered
    }

    /// Stop everything, as a keeper exit would. Terminate explicitly: a job's
    /// deadline watcher holds its own handle, so dropping the map is not enough.
    pub(crate) async fn stop_all(&self) {
        let slots = std::mem::take(&mut *self.0.lock().unwrap());
        let _ = tokio::task::spawn_blocking(move || {
            for slot in slots.into_values() {
                if let Some(tree) = slot.lock().unwrap().as_mut() {
                    if tree.status().is_ok_and(|s| s.running) {
                        let _ = tree.terminate();
                    }
                }
            }
        })
        .await;
    }

    fn run(&self, command: CommandMessage) -> io::Result<Value> {
        use CommandMessage::*;
        let result = match command {
            Spawn { spec } => serde_json::to_value(self.spawn(spec)?),
            Status { id } => serde_json::to_value(self.status(&id)?),
            Read { id, stream, offset, base64: false } => serde_json::to_value(self.read(&id, stream, offset)?),
            Read { id, stream, offset, base64: true } => {
                serde_json::to_value(TextChunk::from(self.read(&id, stream, offset)?))
            }
            Write { id, bytes, base64: None } => serde_json::to_value(self.write(&id, &bytes)?),
            Write { id, base64: Some(text), .. } => serde_json::to_value(self.write(&id, &decode(&text)?)?),
            Stop { id } => serde_json::to_value(self.stop(&id)?),
            Forget { id } => serde_json::to_value(self.forget(&id)?),
        }?;
        Ok(json!({"ok":true,"value":result}))
    }

    fn endpoint(tree: &mut Tree, profile: &Path) -> io::Result<String> {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            if !tree.status()?.running {
                return Err(io::Error::other("browser exited before writing DevToolsActivePort"));
            }
            if let Some(endpoint) = browser::endpoint(profile) {
                return Ok(endpoint);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "browser did not write DevToolsActivePort"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl KeeperProcesses for ProcessBroker {
    fn spawn(&self, spec: SpawnProcess) -> io::Result<ProcessStatus> {
        let mut cmd = harness_process::command(&spec.program);
        cmd.args(spec.args).envs(spec.env).stdin(Stdio::null());
        #[cfg(windows)]
        if let Some(raw) = spec.windows_raw_arg {
            use std::os::windows::process::CommandExt;
            cmd.raw_arg(raw);
        }
        if let Some(cwd) = spec.cwd {
            cmd.current_dir(cwd);
        }
        let mut duplex = false;
        let mut retain_background = None;
        let (browser_profile, deadline) = match spec.output {
            ProcessOutput::Capture => (None, None),
            ProcessOutput::Job { timeout_ms, background } => {
                retain_background = background;
                (None, Some(Instant::now() + Duration::from_millis(timeout_ms)))
            }
            ProcessOutput::DuplexJob { timeout_ms } => {
                duplex = true;
                cmd.stdin(Stdio::piped());
                (None, Some(Instant::now() + Duration::from_millis(timeout_ms)))
            }
            ProcessOutput::Browser { profile } => (Some(profile), None),
        };
        let slot = self.start(&spec.id, || {
            match &browser_profile {
                None => cmd.stdout(Stdio::piped()).stderr(Stdio::piped()),
                Some(profile) => {
                    browser::wait_until_free(profile, Duration::from_secs(2));
                    cmd.stdout(Stdio::null()).stderr(browser::prepare(profile)?)
                }
            };
            Tree::spawn(&mut cmd, browser_profile.is_some(), duplex, retain_background)
        })?;
        if let Some(deadline) = deadline {
            // The hard timeout is independent of the brain, including while no brain is attached.
            let watched = Arc::downgrade(&slot);
            std::thread::spawn(move || loop {
                let Some(slot) = watched.upgrade() else {
                    break;
                };
                {
                    let mut slot = slot.lock().unwrap();
                    let Some(tree) = slot.as_mut() else { break };
                    let Ok(status) = tree.status() else { break };
                    if !status.running {
                        if !tree.keeps_background() {
                            let _ = tree.terminate();
                        }
                        break;
                    }
                    if Instant::now() >= deadline {
                        tree.timed_out = true;
                        if tree.terminate().is_ok() {
                            break;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            });
        }
        let mut slot = slot.lock().unwrap();
        let tree = slot.as_mut().expect("the process was just created");
        if let Some(profile) = browser_profile {
            match Self::endpoint(tree, &profile) {
                Ok(endpoint) => tree.endpoint = Some(endpoint),
                Err(e) => {
                    if tree.terminate().is_ok() {
                        drop(slot);
                        let _ = self.forget(&spec.id);
                    }
                    return Err(e);
                }
            }
        }
        tree.status()
    }

    fn status(&self, id: &str) -> io::Result<ProcessStatus> {
        self.with(id, Tree::status)
    }

    fn read(&self, id: &str, stream: OutputStream, offset: u64) -> io::Result<OutputChunk> {
        let (tail, reliable) = self.with(id, |tree| {
            let (tail, reliable) = match stream {
                OutputStream::Stdout => (&tree.stdout, tree.reliable_stdout),
                OutputStream::Stderr => (&tree.stderr, false),
            };
            let tail = tail.clone().ok_or_else(|| io::Error::other("process has no captured output"))?;
            Ok((tail, reliable))
        })?;
        let mut bytes = tail.0.lock().unwrap();
        let chunk = bytes.read(offset)?;
        if reliable {
            // A later request acknowledges only bytes the reader consumed or included in its handoff.
            let acknowledged = (chunk.start - bytes.start) as usize;
            bytes.bytes.drain(..acknowledged);
            bytes.start = chunk.start;
            tail.1.notify_all();
        }
        Ok(chunk)
    }

    fn write(&self, id: &str, bytes: &[u8]) -> io::Result<()> {
        let stdin = self.with(id, |tree| tree.stdin.clone().ok_or_else(|| io::Error::other("process has no stdin")))?;
        let out = stdin.lock().unwrap().write_all(bytes);
        out
    }
    fn stop(&self, id: &str) -> io::Result<ProcessStatus> {
        self.with(id, Tree::terminate)
    }

    fn forget(&self, id: &str) -> io::Result<()> {
        let mut processes = self.0.lock().unwrap();
        if let Some(slot) = processes.get(id) {
            let mut slot = slot.lock().unwrap();
            let mut retained = Ok(());
            if let Some(tree) = slot.as_mut() {
                if tree.status()?.running {
                    return Err(io::Error::other("keeper process is still running"));
                }
                retained = tree.retain_background();
            }
            drop(slot);
            processes.remove(id);
            retained?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod daemon_handoff_tests;
#[cfg(test)]
mod tests;
