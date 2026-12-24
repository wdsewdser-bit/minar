//! The keeper owns OS process trees and raw log bytes, never daemon or browser sessions.
use harness_process::{
    browser,
    keeper::{KeeperProcesses, OutputChunk, OutputStream, ProcessOutput, ProcessStatus, ShellBackground, SpawnProcess},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Condvar, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::hot;

const LOG_LIMIT: usize = 8 * 1024 * 1024;
const READ_LIMIT: usize = 64 * 1024;

#[derive(Default)]
struct ByteTail {
    bytes: VecDeque<u8>,
    start: u64,
    eof: bool,
    abandoned: bool,
}

impl ByteTail {
    fn append(&mut self, bytes: &[u8]) {
        let evict = (self.bytes.len() + bytes.len()).saturating_sub(LOG_LIMIT);
        self.bytes.drain(..evict);
        self.start += evict as u64;
        self.bytes.extend(bytes);
    }

    fn read(&self, offset: u64) -> io::Result<OutputChunk> {
        let last = self.start + self.bytes.len() as u64;
        if offset > last {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "offset beyond process output"));
        }
        let start = offset.max(self.start);
        let data: Vec<u8> = self.bytes.iter().skip((start - self.start) as usize).take(READ_LIMIT).copied().collect();
        let end = start + data.len() as u64;
        Ok(OutputChunk { start, end, data, eof: self.eof && end == last })
    }
}

type Tail = Arc<(Mutex<ByteTail>, Condvar)>;

fn drain(mut pipe: impl Read + Send + 'static, reliable: bool) -> Tail {
    let tail: Tail = Default::default();
    let writer = tail.clone();
    std::thread::spawn(move || {
        let mut buf = [0; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut tail = writer.0.lock().unwrap();
                    if reliable {
                        tail = writer
                            .1
                            .wait_while(tail, |tail| !tail.abandoned && tail.bytes.len() + n > LOG_LIMIT)
                            .unwrap();
                        if tail.abandoned {
                            return;
                        }
                    }
                    tail.append(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        writer.0.lock().unwrap().eof = true;
    });
    tail
}

#[cfg(any(windows, target_os = "linux"))]
fn drain_background(mut read: impl FnMut(&mut [u8]) -> io::Result<Option<usize>> + Send + 'static) -> Tail {
    let tail: Tail = Default::default();
    let writer = tail.clone();
    std::thread::spawn(move || {
        let mut buf = [0; 8192];
        loop {
            if writer.0.lock().unwrap().abandoned {
                break;
            }
            match read(&mut buf) {
                Ok(Some(0)) | Err(_) => break,
                Ok(Some(n)) => writer.0.lock().unwrap().append(&buf[..n]),
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        writer.0.lock().unwrap().eof = true;
    });
    tail
}

struct Tree {
    child: Child,
    #[cfg(windows)]
    job: harness_tools::JobObject,
    #[cfg(target_os = "linux")]
    background_job: Option<harness_tools::JobObject>,
    stdin: Option<Arc<Mutex<ChildStdin>>>,
    reliable_stdout: bool,
    stdout: Option<Tail>,
    stderr: Option<Tail>,
    endpoint: Option<String>,
    stopped: bool,
    timed_out: bool,
    #[cfg(any(windows, target_os = "linux"))]
    background: Option<ShellBackground>,
    #[cfg(windows)]
    browser: bool,
}

impl Tree {
    fn spawn(
        cmd: &mut Command,
        #[cfg_attr(not(windows), allow(unused_variables))] browser: bool,
        reliable_stdout: bool,
        #[cfg_attr(not(any(windows, target_os = "linux")), allow(unused_variables))] background: Option<
            ShellBackground,
        >,
    ) -> io::Result<Self> {
        #[cfg(windows)]
        let job = if background.is_some() {
            harness_tools::JobObject::retention_candidate()?
        } else {
            harness_tools::JobObject::new()?
        };
        #[cfg(windows)]
        let mut child = harness_tools::spawn_in_job(cmd, &job)?;
        #[cfg(target_os = "linux")]
        let background_job =
            background.as_ref().map(|_| harness_tools::JobObject::retention_candidate()).transpose()?;
        #[cfg(not(windows))]
        let mut child = (|| {
            #[cfg(target_os = "linux")]
            if let Some(job) = &background_job {
                return harness_tools::spawn_in_job(cmd, job);
            }
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                cmd.process_group(0);
            }
            cmd.spawn()
        })()?;
        let stdin = child.stdin.take().map(|pipe| Arc::new(Mutex::new(pipe)));
        #[allow(unused_mut)]
        let stdout = child.stdout.take().map(|mut p| {
            #[cfg(any(windows, target_os = "linux"))]
            if background.is_some() {
                return drain_background(move |buf| harness_tools::windows_process::read_available(&mut p, buf));
            }
            drain(p, reliable_stdout)
        });
        #[allow(unused_mut)]
        let stderr = child.stderr.take().map(|mut p| {
            #[cfg(any(windows, target_os = "linux"))]
            if background.is_some() {
                return drain_background(move |buf| harness_tools::windows_process::read_available(&mut p, buf));
            }
            drain(p, false)
        });
        Ok(Self {
            child,
            #[cfg(windows)]
            job,
            #[cfg(target_os = "linux")]
            background_job,
            stdin,
            reliable_stdout,
            stdout,
            stderr,
            endpoint: None,
            stopped: false,
            timed_out: false,
            #[cfg(any(windows, target_os = "linux"))]
            background,
            #[cfg(windows)]
            browser,
        })
    }

    fn status(&mut self) -> io::Result<ProcessStatus> {
        let exit = self.child.try_wait()?;
        // Chromium's launcher can exit while the browser is still in its job.
        #[cfg(windows)]
        let running = if self.browser { self.job.active_process_count()? > 0 } else { exit.is_none() };
        #[cfg(not(windows))]
        let running = exit.is_none();
        Ok(ProcessStatus {
            pid: self.child.id(),
            running,
            exit_code: if running { None } else { exit.and_then(|s| s.code()) },
            endpoint: self.endpoint.clone(),
            timed_out: self.timed_out,
        })
    }

    fn keeps_background(&self) -> bool {
        #[cfg(any(windows, target_os = "linux"))]
        {
            self.background.is_some()
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            false
        }
    }

    fn retain_background(&self) -> io::Result<()> {
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(background) = self.background.as_ref().filter(|_| !self.stopped && !self.timed_out) {
            let owner = harness_tools::BackgroundOwner {
                root: background.root.clone(),
                session: background.session.clone(),
                policy: Default::default(),
                breakaway: false,
            };
            #[cfg(windows)]
            owner.retain_child(&self.job, &self.child)?;
            #[cfg(target_os = "linux")]
            if let Some(job) = &self.background_job {
                owner.retain_child(job, &self.child)?;
            }
        }
        Ok(())
    }

    fn terminate(&mut self) -> io::Result<ProcessStatus> {
        if self.stopped {
            return self.status();
        }
        #[cfg(windows)]
        {
            if self.job.active_process_count()? > 0 {
                self.job.terminate(1)?;
            }
            if !self.job.wait_until_empty(Duration::from_secs(2)) {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "keeper process tree did not stop"));
            }
        }
        #[cfg(target_os = "linux")]
        let job = self.background_job.as_ref();
        #[cfg(all(unix, not(target_os = "linux")))]
        let job: Option<&harness_tools::JobObject> = None;
        #[cfg(unix)]
        if let Some(job) = job {
            job.terminate(1)?;
        } else {
            // Spawned above in its own group; shutdown stops descendants holding the pipes.
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
        }
        let _ = self.child.kill();
        self.child.wait()?;
        self.stopped = true;
        self.status()
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if self.reliable_stdout || self.keeps_background() {
            for tail in self.stdout.iter().chain(self.stderr.iter()) {
                tail.0.lock().unwrap().abandoned = true;
                tail.1.notify_all();
            }
        }
        if self.status().is_ok_and(|s| s.running) {
            let _ = self.terminate();
        }
    }
}

/// A process under its id. Empty while it is being created.
type Slot = Arc<Mutex<Option<Tree>>>;

#[derive(Clone, Default)]
pub(crate) struct ProcessBroker(Arc<Mutex<HashMap<String, Slot>>>);

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum CommandMessage {
    ProcessSpawn { spec: SpawnProcess },
    ProcessStatus { id: String },
    ProcessRead { id: String, stream: OutputStream, offset: u64 },
    ProcessWrite { id: String, bytes: Vec<u8> },
    ProcessStop { id: String },
    ProcessForget { id: String },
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
            CommandMessage::ProcessSpawn { spec } => Some(spec.id.clone()),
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
            ProcessSpawn { spec } => serde_json::to_value(self.spawn(spec)?),
            ProcessStatus { id } => serde_json::to_value(self.status(&id)?),
            ProcessRead { id, stream, offset } => serde_json::to_value(self.read(&id, stream, offset)?),
            ProcessWrite { id, bytes } => serde_json::to_value(self.write(&id, &bytes)?),
            ProcessStop { id } => serde_json::to_value(self.stop(&id)?),
            ProcessForget { id } => serde_json::to_value(self.forget(&id)?),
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

pub(crate) struct ProcessClient(pub String);

impl ProcessClient {
    fn call<T: serde::de::DeserializeOwned>(&self, request: CommandMessage) -> io::Result<T> {
        static IPC: OnceLock<io::Result<tokio::runtime::Runtime>> = OnceLock::new();
        let rt = IPC
            .get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build())
            .as_ref()
            .map_err(|e| io::Error::other(e.to_string()))?;
        let endpoint = self.0.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        rt.spawn(async move {
            let creates = matches!(request, CommandMessage::ProcessSpawn { .. });
            let limit = if creates { hot::SPAWN_LIMIT } else { hot::ANSWER_LIMIT };
            let _ = tx.send(hot::request_within(limit, &endpoint, &request).await);
        });
        let mut response = rx.recv().map_err(io::Error::other)??;
        Ok(serde_json::from_value(response["value"].take())?)
    }
}

impl KeeperProcesses for ProcessClient {
    fn spawn(&self, spec: SpawnProcess) -> io::Result<ProcessStatus> {
        self.call(CommandMessage::ProcessSpawn { spec })
    }
    fn status(&self, id: &str) -> io::Result<ProcessStatus> {
        self.call(CommandMessage::ProcessStatus { id: id.into() })
    }
    fn read(&self, id: &str, stream: OutputStream, offset: u64) -> io::Result<OutputChunk> {
        self.call(CommandMessage::ProcessRead { id: id.into(), stream, offset })
    }
    fn write(&self, id: &str, bytes: &[u8]) -> io::Result<()> {
        self.call(CommandMessage::ProcessWrite { id: id.into(), bytes: bytes.into() })
    }
    fn stop(&self, id: &str) -> io::Result<ProcessStatus> {
        self.call(CommandMessage::ProcessStop { id: id.into() })
    }
    fn forget(&self, id: &str) -> io::Result<()> {
        self.call(CommandMessage::ProcessForget { id: id.into() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn keeper_releases_completed_shell_but_not_its_registered_group() {
        let broker = ProcessBroker::default();
        let dir = tempfile::tempdir().unwrap();
        let owner = harness_tools::BackgroundOwner {
            root: dir.path().into(),
            session: "keeper-shell".into(),
            policy: harness_tools::BackgroundOnSessionEnd::Stop,
            breakaway: false,
        };
        let id = "release-shell";
        #[cfg(windows)]
        let (program, args, windows_raw_arg) =
            ("cmd.exe", vec![], Some("/d /c start /b ping.exe -n 60 127.0.0.1".into()));
        #[cfg(target_os = "linux")]
        let (program, args, windows_raw_arg) =
            ("sh", vec!["-c".into(), "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > background.pid".into()], None);
        broker
            .spawn(SpawnProcess {
                id: id.into(),
                program: program.into(),
                args,
                windows_raw_arg,
                cwd: Some(dir.path().into()),
                env: vec![],
                output: ProcessOutput::Job {
                    timeout_ms: 5000,
                    background: Some(ShellBackground { root: owner.root.clone(), session: owner.session.clone() }),
                },
            })
            .unwrap();
        let until = Instant::now() + Duration::from_secs(15);
        while broker.status(id).unwrap().running {
            assert!(Instant::now() < until, "root did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        let slot = broker.0.lock().unwrap()[id].clone();
        broker.forget(id).unwrap();
        let stopped = {
            let slot = slot.lock().unwrap();
            let tree = slot.as_ref().unwrap();
            #[cfg(windows)]
            let running = tree.job.active_process_count().unwrap() > 0;
            #[cfg(target_os = "linux")]
            let running = {
                let pid = std::fs::read_to_string(dir.path().join("background.pid")).unwrap().trim().parse().unwrap();
                harness_tools::is_process_alive(pid)
            };
            let closed = owner.close();
            #[cfg(windows)]
            let job = &tree.job;
            #[cfg(target_os = "linux")]
            let job = tree.background_job.as_ref().unwrap();
            (running, closed, job.wait_until_empty(Duration::from_secs(3)))
        };
        assert!(stopped.0, "normal completion killed the group");
        stopped.1.unwrap();
        assert!(stopped.2, "session close did not kill the registered group");
    }

    #[test]
    fn the_table_is_free_while_a_process_is_created() {
        let broker = ProcessBroker::default();
        let failed = broker.start("new", || {
            assert!(broker.0.try_lock().is_ok(), "other processes can be reached");
            Err(io::Error::other("no such program"))
        });
        assert!(failed.is_err());
        assert!(broker.0.lock().unwrap().is_empty(), "a failed start leaves nothing behind");
    }

    #[tokio::test]
    async fn a_process_is_stopped_when_nobody_waits_for_its_start_any_more() {
        let broker = ProcessBroker::default();
        let spawn = |id: &str| CommandMessage::ProcessSpawn {
            spec: SpawnProcess {
                id: id.into(),
                program: "node".into(),
                args: vec!["-e".into(), "setInterval(() => {}, 500)".into()],
                windows_raw_arg: None,
                cwd: None,
                env: vec![],
                output: ProcessOutput::Capture,
            },
        };
        let (mut link, asker) = tokio::io::duplex(1024);
        broker.serve(spawn("wanted"), &mut link).await.unwrap();
        drop(asker);
        broker.serve(spawn("given-up"), &mut link).await.unwrap_err();
        assert_eq!(broker.status("given-up").unwrap_err().kind(), io::ErrorKind::NotFound);
        // The same id a second time is refused, and that is no reason to stop the first.
        broker.serve(spawn("wanted"), &mut link).await.unwrap_err();
        assert!(broker.status("wanted").unwrap().running);
        broker.stop_all().await;
    }

    #[test]
    fn hot_process_bash_deadline_and_reattached_cancel_stop_descendants() {
        let broker = ProcessBroker::default();
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("tree.cjs");
        std::fs::write(
            &script,
            r#"
const { spawn } = require('node:child_process');
spawn(process.execPath, ['-e', "console.log('descendant-ready');setInterval(() => {}, 500)"],
    { stdio: ['ignore', 'inherit', 'inherit'] });
setInterval(() => {}, 500);
"#,
        )
        .unwrap();
        for (id, timeout_ms) in [("cancel", 20_000), ("deadline", 6_000)] {
            let original = broker
                .spawn(SpawnProcess {
                    id: id.into(),
                    program: "node".into(),
                    args: vec![script.display().to_string()],
                    windows_raw_arg: None,
                    cwd: Some(dir.path().into()),
                    env: vec![],
                    output: ProcessOutput::Job { timeout_ms, background: None },
                })
                .unwrap();
            let until = Instant::now() + Duration::from_secs(30);
            let successor = broker.clone();
            let mut offset = 0;
            let mut bytes = vec![];
            while !bytes.ends_with(b"descendant-ready\n") {
                assert!(Instant::now() < until, "descendant failed to start");
                let chunk = successor.read(id, OutputStream::Stdout, offset).unwrap();
                assert_eq!(chunk.start, offset);
                offset = chunk.end;
                bytes.extend(chunk.data);
                assert!(!chunk.eof);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(successor.status(id).unwrap().pid, original.pid);
            if id == "cancel" {
                assert!(!successor.stop(id).unwrap().running);
            }
            loop {
                let status = successor.status(id).unwrap();
                let tail = successor.read(id, OutputStream::Stdout, offset).unwrap();
                if !status.running && tail.eof {
                    assert_eq!(status.timed_out, id == "deadline");
                    break;
                }
                assert!(Instant::now() < until, "a descendant still holds the pipe");
                std::thread::sleep(Duration::from_millis(10));
            }
            successor.forget(id).unwrap();
        }
    }

    #[test]
    fn hot_process_log_tail_reports_expiry_and_resumes_by_byte() {
        let mut tail = ByteTail::default();
        for _ in 0..LOG_LIMIT / 8192 {
            tail.append(&[b'x'; 8192]);
        }
        tail.append(b"tail");
        let chunk = tail.read(0).unwrap();
        assert_eq!((chunk.start, chunk.end), (4, 4 + READ_LIMIT as u64));
        let last = LOG_LIMIT as u64;
        tail.eof = true;
        let chunk = tail.read(last).unwrap();
        assert_eq!(chunk.data, b"tail");
        assert_eq!(chunk.end, last + 4);
        assert!(chunk.eof);
    }

    #[test]
    fn hot_process_daemon_drains_both_pipes_with_no_brain_reader() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("daemon.cjs");
        std::fs::write(
            &script,
            r#"
const fs = require('node:fs');
const block = 'x'.repeat(8192);
async function write(stream, data) {
  await new Promise((resolve, reject) => stream.write(data, err => err ? reject(err) : resolve()));
}
(async () => {
  for (let i = 0; i < 128; i++) {
    await write(process.stdout, 'o' + i + ':' + block + '\n');
    await write(process.stderr, 'e' + i + ':' + block + '\n');
  }
  fs.writeFileSync('done', '');
  setInterval(() => {}, 500);
})();
"#,
        )
        .unwrap();
        let broker = ProcessBroker::default();
        let pid = broker
            .spawn(SpawnProcess {
                id: "daemon".into(),
                program: "node".into(),
                args: vec![script.display().to_string()],
                windows_raw_arg: None,
                cwd: Some(dir.path().into()),
                env: vec![],
                output: ProcessOutput::Capture,
            })
            .unwrap()
            .pid;

        let deadline = Instant::now() + Duration::from_secs(30);
        while !dir.path().join("done").exists() {
            assert!(Instant::now() < deadline, "process froze writing to a detached pipe");
            std::thread::sleep(Duration::from_millis(10));
        }
        let reattached = broker.clone();
        for (stream, prefix) in [(OutputStream::Stdout, 'o'), (OutputStream::Stderr, 'e')] {
            let expected: String = (0..128).map(|i| format!("{prefix}{i}:{}\n", "x".repeat(8192))).collect();
            let mut actual = Vec::new();
            let mut offset = 0;
            while actual.len() < expected.len() {
                let chunk = reattached.read("daemon", stream, offset).unwrap();
                assert_eq!(chunk.start, offset);
                offset = chunk.end;
                if chunk.data.is_empty() {
                    assert!(Instant::now() < deadline, "daemon stream stopped draining");
                    std::thread::sleep(Duration::from_millis(10));
                }
                actual.extend(chunk.data);
            }
            assert_eq!(actual, expected.as_bytes());
        }
        assert_eq!(reattached.status("daemon").unwrap().pid, pid);
        assert!(!reattached.stop("daemon").unwrap().running);
        reattached.forget("daemon").unwrap();
    }
}

/// Every poll opens its own connection, so commands that never pause for breath are what loads the
/// real pipe hardest. None may lose its result, and none may capture without bound.
#[cfg(all(test, windows))]
#[test]
fn hot_process_dense_concurrent_commands_all_keep_their_results() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("dense.cjs");
    std::fs::write(
        &script,
        "const line = 'x'.repeat(99) + '\\n';\nfor (let i = 0; i < 50; i++) require('node:fs').writeSync(1, line.repeat(200));\nconsole.log('last line');\n",
    )
    .unwrap();
    let endpoint = format!(r"\\.\pipe\minar-hot-dense-{}", dir.path().file_name().unwrap().to_string_lossy());
    let (ready, waiting) = std::sync::mpsc::sync_channel(1);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let service_endpoint = endpoint.clone();
    let broker = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let listener = crate::hot_ipc::bind(&service_endpoint).unwrap();
            ready.send(()).unwrap();
            hot::serve(listener, Default::default(), Default::default(), async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
        });
    });
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let commands: Vec<_> = (0..6)
        .map(|i| {
            let (endpoint, root) = (endpoint.clone(), dir.path().to_owned());
            std::thread::spawn(move || {
                let (host, cancel) = (ProcessClient(endpoint), harness_tools::CancelToken::new());
                let opts = harness_tools::BashOptions { max_capture_bytes: Some(64 * 1024), ..Default::default() };
                let id = harness_types::JobId::new(format!("dense-{i}"));
                let mut bash = harness_tools::exec::keeper::KeeperBash::start_nested(
                    &root,
                    "node dense.cjs",
                    id,
                    &opts,
                    &Default::default(),
                    &host,
                    &cancel,
                    None,
                )
                .unwrap();
                loop {
                    if let (_, Some(outcome)) = bash.poll(&host, &cancel).unwrap() {
                        return outcome;
                    }
                }
            })
        })
        .collect();
    for command in commands {
        let outcome = command.join().unwrap();
        assert_eq!(outcome.exit_code, Some(0), "{:?}", outcome.warnings);
        assert!(outcome.stdout_truncated && outcome.stdout.text.ends_with("last line\n"));
        assert!(outcome.stdout.raw.len() <= 64 * 1024);
    }
    let _ = stop.send(());
    broker.join().unwrap();
}

#[cfg(all(test, windows))]
#[test]
#[ignore = "requires a locally installed Windows Edge or Chrome"]
fn hot_process_windows_chromium_retains_tab_and_pid_over_named_pipe() {
    use harness_tools::browser::BrowserService;
    use std::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let endpoint = format!(r"\\.\pipe\minar-p1d-{}", dir.path().file_name().unwrap().to_string_lossy());
    let (ready, waiting) = mpsc::sync_channel(1);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let service_endpoint = endpoint.clone();
    let broker = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let listener = crate::hot_ipc::bind(&service_endpoint).unwrap();
            ready.send(()).unwrap();
            hot::serve(listener, Default::default(), Default::default(), async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
        });
    });
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    let process = Arc::new(ProcessClient(endpoint));
    let old = BrowserService::new_with_keeper(dir.path().join("profile"), Duration::from_secs(30), process.clone());
    let session = old.session_for("fixture-session", true);
    let opened = session
        .call(
            json!({"steps":[
                {"action":"open","url":"about:blank"},
                {"action":"eval","js":"window.__hotMarker = 73"}
            ]}),
            None,
            None,
        )
        .unwrap();
    assert_eq!(opened["error"], Value::Null, "{opened}");
    let tab = opened["completed"][0]["result"]["tab"].as_str().unwrap();
    let before = process.status("browser").unwrap();
    assert!(before.running);
    let handoff = serde_json::from_slice(&serde_json::to_vec(&old.detach_for_hot().unwrap()).unwrap()).unwrap();
    drop(session);
    drop(old);
    let new = BrowserService::new_with_keeper(dir.path().join("profile"), Duration::from_secs(30), process.clone());
    new.restore_hot(handoff).unwrap();
    let resumed = new.session_for("fixture-session", true);
    let response = resumed.call(json!({"steps":[{"action":"eval","js":"window.__hotMarker"}]}), None, None).unwrap();
    assert_eq!(response["error"], Value::Null, "{response}");
    assert_eq!(response["completed"][0]["result"]["tab"], tab);
    assert_eq!(response["completed"][0]["result"]["data"], 73, "{response}");
    let after = process.status("browser").unwrap();
    assert_eq!(before.pid, after.pid);
    assert_eq!(before.endpoint, after.endpoint);
    assert_eq!(new.shutdown()["cleanup_complete"], true);
    let _ = stop.send(());
    broker.join().unwrap();
}

#[cfg(test)]
mod daemon_handoff_tests;
