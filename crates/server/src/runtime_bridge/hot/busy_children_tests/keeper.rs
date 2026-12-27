//! What the keeper does during a switch: it owns the bridges and the commands of the children, and it knows the verdict.

use super::*;
use harness_process::keeper::{KeeperProcesses, OutputChunk, OutputStream, ProcessOutput, ProcessStatus, SpawnProcess};
use harness_providers::claude_bridge::{ClaudeBridgeRunner, SpawnedClaudeBridge, SystemClaudeBridgeRunner};
use harness_tools::JobObject;
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::Condvar;

pub(super) struct Keeper {
    pub bridges: Arc<KeptBridges>,
    pub commands: Arc<KeptCommands>,
    pub verdict: Verdict,
    /// The status pipe, where a waiting MCP adapter asks for the verdict.
    pub pipe: String,
}

impl Keeper {
    pub fn start(dir: &Path) -> Self {
        let (verdict, pipe) = Verdict::start(dir);
        Self { bridges: Default::default(), commands: Default::default(), verdict, pipe }
    }
}

/// Commands that outlive a brain. They are real processes, each with its whole tree.
#[derive(Default)]
pub(in crate::runtime_bridge) struct KeptCommands {
    all: Mutex<HashMap<String, Arc<KeptCommand>>>,
    /// The command line of every process so far.
    started: Mutex<Vec<String>>,
    /// As long as this is set, questions about the processes of a script get no answer.
    pub scripts_are_silent: AtomicBool,
    /// Whether anybody has asked such a question in vain.
    pub script_waits: AtomicBool,
    /// From then on nobody answers.
    pub gone: AtomicBool,
}

struct KeptCommand {
    child: Mutex<Child>,
    tree: JobObject,
    stdin: Mutex<Option<ChildStdin>>,
    stdout: Tail,
    stderr: Tail,
}

/// All bytes so far, and whether the stream has ended.
type Tail = Arc<Mutex<(Vec<u8>, bool)>>;

fn collect(mut pipe: impl Read + Send + 'static) -> Tail {
    let tail = Tail::default();
    let writer = tail.clone();
    std::thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = pipe.read(&mut buf) {
            writer.lock().unwrap().0.extend(&buf[..n]);
        }
        writer.lock().unwrap().1 = true;
    });
    tail
}

impl Drop for Keeper {
    fn drop(&mut self) {
        self.commands.scripts_are_silent.store(false, Ordering::Release);
    }
}

impl KeptCommands {
    fn get(&self, id: &str) -> io::Result<Arc<KeptCommand>> {
        while id.starts_with("job-run_code") && self.scripts_are_silent.load(Ordering::Acquire) {
            self.script_waits.store(true, Ordering::Release);
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.gone.load(Ordering::Acquire) {
            return Err(io::ErrorKind::ConnectionRefused.into());
        }
        self.all.lock().unwrap().get(id).cloned().ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    /// What the brains have started. A command that writes a mark by itself does so an unknown time later.
    pub fn started(&self) -> Vec<String> {
        self.started.lock().unwrap().clone()
    }

    pub fn running(&self) -> Vec<String> {
        let all = self.all.lock().unwrap();
        let alive = |command: &KeptCommand| command.child.lock().unwrap().try_wait().unwrap().is_none();
        all.iter().filter(|(_, command)| alive(command)).map(|(id, _)| id.clone()).collect()
    }
}

impl KeeperProcesses for KeptCommands {
    fn spawn(&self, spec: SpawnProcess) -> io::Result<ProcessStatus> {
        let line = [spec.args.join(" "), spec.windows_raw_arg.clone().unwrap_or_default()].concat();
        self.started.lock().unwrap().push(line);
        let mut cmd = harness_process::command(&spec.program);
        cmd.args(spec.args).envs(spec.env).stdout(Stdio::piped()).stderr(Stdio::piped());
        let talks = matches!(spec.output, ProcessOutput::DuplexJob { .. });
        cmd.stdin(if talks { Stdio::piped() } else { Stdio::null() });
        #[cfg(windows)]
        if let Some(raw) = spec.windows_raw_arg {
            std::os::windows::process::CommandExt::raw_arg(&mut cmd, raw);
        }
        if let Some(cwd) = spec.cwd {
            cmd.current_dir(cwd);
        }
        let tree = JobObject::new()?;
        let mut child = harness_tools::spawn_in_job(&mut cmd, &tree)?;
        let command = KeptCommand {
            stdin: Mutex::new(child.stdin.take()),
            stdout: collect(child.stdout.take().unwrap()),
            stderr: collect(child.stderr.take().unwrap()),
            child: Mutex::new(child),
            tree,
        };
        let known = self.all.lock().unwrap().insert(spec.id.clone(), Arc::new(command));
        assert!(known.is_none(), "{} was started twice", spec.id);
        self.status(&spec.id)
    }
    fn status(&self, id: &str) -> io::Result<ProcessStatus> {
        let command = self.get(id)?;
        let mut child = command.child.lock().unwrap();
        let exit = child.try_wait()?;
        Ok(ProcessStatus {
            pid: child.id(),
            running: exit.is_none(),
            exit_code: exit.and_then(|exit| exit.code()),
            timed_out: false,
            endpoint: None,
        })
    }
    fn read(&self, id: &str, stream: OutputStream, offset: u64) -> io::Result<OutputChunk> {
        let command = self.get(id)?;
        let tail = match stream {
            OutputStream::Stdout => command.stdout.lock().unwrap(),
            OutputStream::Stderr => command.stderr.lock().unwrap(),
        };
        let data = tail.0[offset as usize..].to_vec();
        Ok(OutputChunk { start: offset, end: tail.0.len() as u64, data, eof: tail.1 })
    }
    fn write(&self, id: &str, bytes: &[u8]) -> io::Result<()> {
        self.get(id)?.stdin.lock().unwrap().as_mut().expect("a process that reads").write_all(bytes)
    }
    fn stop(&self, id: &str) -> io::Result<ProcessStatus> {
        let command = self.get(id)?;
        command.tree.terminate(1)?;
        command.child.lock().unwrap().wait()?;
        self.status(id)
    }
    fn forget(&self, id: &str) -> io::Result<()> {
        self.all.lock().unwrap().remove(id);
        Ok(())
    }
}

/// Bridge processes that outlive a brain. After the fence marker nobody gets more output until the next
/// brain attaches or the bridge is released.
#[derive(Default)]
pub(super) struct KeptBridges(Mutex<HashMap<String, Kept>>);

#[derive(Clone)]
struct Kept {
    output: Arc<Output>,
    input: SharedInput,
    kill: Arc<dyn Fn() + Send + Sync>,
}

type SharedInput = Arc<Mutex<Box<dyn Write + Send>>>;

#[derive(Default)]
struct Output {
    state: Mutex<OutputState>,
    changed: Condvar,
}

#[derive(Default)]
struct OutputState {
    ready: VecDeque<u8>,
    /// Lines after the fence marker, while it is closed.
    behind_fence: Option<Vec<u8>>,
    ended: bool,
    /// Only the newest reader gets bytes, an older one sees the end of the stream.
    reader: usize,
}

impl Output {
    fn pump(&self, stdout: Box<dyn Read + Send>) {
        for line in BufReader::new(stdout).split(b'\n') {
            let Ok(mut line) = line else { break };
            line.push(b'\n');
            let fence = line.starts_with(br#"{"type":"event","event":"hot_fence""#);
            let mut state = self.state.lock().unwrap();
            match &mut state.behind_fence {
                Some(held) => held.extend(line),
                None => state.ready.extend(line),
            }
            if fence {
                state.behind_fence.get_or_insert_default();
            }
            self.changed.notify_all();
        }
        self.state.lock().unwrap().ended = true;
        self.changed.notify_all();
    }

    fn open(&self) {
        let mut state = self.state.lock().unwrap();
        if let Some(held) = state.behind_fence.take() {
            state.ready.extend(held);
        }
        self.changed.notify_all();
    }

    fn attach(self: &Arc<Self>) -> OutputReader {
        let mut state = self.state.lock().unwrap();
        state.reader += 1;
        self.changed.notify_all();
        OutputReader { output: self.clone(), generation: state.reader }
    }
}

struct OutputReader {
    output: Arc<Output>,
    generation: usize,
}

impl Read for OutputReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = self.output.state.lock().unwrap();
        while state.reader == self.generation && state.ready.is_empty() && !state.ended {
            state = self.output.changed.wait(state).unwrap();
        }
        if state.reader != self.generation {
            return Ok(0);
        }
        state.ready.read(buf)
    }
}

struct Input(Kept);

impl Write for Input {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // A brain that gives the switch up releases its turns itself.
        if buf.windows(16).any(|part| part == br#""op":"hot_releas"#) {
            self.0.output.open();
        }
        self.0.input.lock().unwrap().write_all(buf).map(|()| buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.input.lock().unwrap().flush()
    }
}

impl Kept {
    fn connect(&self) -> SpawnedClaudeBridge {
        SpawnedClaudeBridge {
            stdin: Box::new(Input(self.clone())),
            stdout: Box::new(self.output.attach()),
            kill: self.kill.clone(),
        }
    }
}

impl ClaudeBridgeRunner for KeptBridges {
    fn supports_hot_attach(&self) -> bool {
        true
    }
    fn spawn_session(
        &self,
        session: &str,
        node: &Path,
        script: &Path,
        cwd: &Path,
        env: &[(String, String)],
    ) -> std::result::Result<SpawnedClaudeBridge, ProviderError> {
        let process = SystemClaudeBridgeRunner.spawn(node, script, cwd, env)?;
        let output = Arc::new(Output::default());
        let pump = output.clone();
        std::thread::spawn(move || pump.pump(process.stdout));
        let kept = Kept { output, input: Arc::new(Mutex::new(process.stdin)), kill: process.kill };
        self.0.lock().unwrap().insert(session.to_owned(), kept.clone());
        Ok(kept.connect())
    }
    fn attach_session(&self, session: &str) -> std::result::Result<SpawnedClaudeBridge, ProviderError> {
        let kept = self.0.lock().unwrap().get(session).cloned();
        kept.map(|kept| kept.connect())
            .ok_or_else(|| ProviderError::Protocol { message: format!("no kept bridge for {session}") })
    }
    fn spawn(
        &self,
        node: &Path,
        script: &Path,
        cwd: &Path,
        env: &[(String, String)],
    ) -> std::result::Result<SpawnedClaudeBridge, ProviderError> {
        SystemClaudeBridgeRunner.spawn(node, script, cwd, env)
    }
}

impl KeptBridges {
    /// What the keeper sends to every bridge once the next brain has taken over.
    pub fn release_all(&self, deploy: u64) {
        for kept in self.0.lock().unwrap().values() {
            kept.output.open();
            let release = json!({"id":"keeper-release", "op":"hot_release", "params":{"deploy_id":deploy}});
            writeln!(kept.input.lock().unwrap(), "{release}").unwrap();
        }
    }
}

pub(super) struct Verdict {
    process: Child,
    file: PathBuf,
}

impl Verdict {
    fn start(dir: &Path) -> (Self, String) {
        let file = dir.join("verdict.txt");
        std::fs::write(&file, "queued").unwrap();
        #[cfg(windows)]
        let pipe = format!(r"\\.\pipe\minar-hot-busy{}", dir.file_name().unwrap().to_string_lossy());
        #[cfg(not(windows))]
        let pipe = dir.join("keeper.sock").to_string_lossy().into_owned();
        let mut process = harness_process::command("node")
            .arg(fixture_script())
            .args(["verdict", &pipe])
            .arg(&file)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(process.stdout.take().unwrap()).read_line(&mut ready).unwrap();
        assert_eq!(ready.trim(), "listening");
        (Self { process, file }, pipe)
    }
    pub fn set(&self, verdict: &str) {
        std::fs::write(&self.file, verdict).unwrap();
    }
}

impl Drop for Verdict {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
