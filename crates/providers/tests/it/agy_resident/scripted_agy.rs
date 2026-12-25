//! A resident `agy` without a process: the test decides what each prompt gets.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_providers::agy_bridge::{
    transcript_file_path, AgyBridge, AgyBridgeConfig, AgyCommandRunner, AgyMcpSessionEnv, AgyTurnOptions,
    ResidentStdin, SpawnedAgyResident, SpawnedAgyTurn,
};
use harness_providers::BackendStream;
use harness_types::ProviderError;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{CONFIRM_LIMIT, MODEL, PATIENCE};
use crate::support::temp_dir::TempDir;
use crate::support::turn_events::{collect, TurnEvent};

/// What a fake process does with a prompt.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Answer {
    /// Confirms it, thinks and replies.
    Whole,
    /// Confirms it. The rest comes from the test.
    Confirmation,
    ConfirmationThenExit,
    ConfirmationOfAnotherConversation,
    Nothing,
}

pub struct FakeProcess {
    pub args: Vec<String>,
    /// None once the program has ended by itself.
    pub stdout: Arc<Mutex<Option<mpsc::UnboundedSender<String>>>>,
}

/// An `agy` that stays. Its processes have the numbers 100, 101 and so on, and a new conversation is named after the
/// process that starts it.
pub struct FakeAgy {
    pub brain: PathBuf,
    pub answer: Mutex<Answer>,
    pub refuses_to_start: AtomicBool,
    /// What the next processes say first instead of the name of their conversation. Null is nothing at all.
    pub first_line: Mutex<Option<Value>>,
    /// The next start waits until the other end is dropped.
    pub held: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    pub processes: Mutex<Vec<FakeProcess>>,
    /// Starts, prompts and ends in their order.
    pub history: Arc<Mutex<Vec<String>>>,
}

impl FakeAgy {
    pub fn note(&self, what: String) {
        self.history.lock().unwrap().push(what);
    }

    pub fn history(&self) -> Vec<String> {
        self.history.lock().unwrap().clone()
    }

    pub fn answers(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }

    pub fn first_line(&self, line: Value) {
        *self.first_line.lock().unwrap() = Some(line);
    }

    #[must_use]
    pub fn hold_next_start(&self) -> std::sync::mpsc::Sender<()> {
        let (start, held) = std::sync::mpsc::channel();
        *self.held.lock().unwrap() = Some(held);
        start
    }

    /// Waits until this has happened. It does not move the clock on, so nothing here can be the end of a time limit.
    pub async fn until(&self, what: &str) {
        let start = std::time::Instant::now();
        while !self.history.lock().unwrap().iter().any(|entry| entry == what) {
            assert!(start.elapsed() < Duration::from_secs(30), "no {what:?} in {:?}", self.history());
            std::thread::sleep(Duration::from_millis(1));
            tokio::task::yield_now().await;
        }
    }

    pub fn says(&self, process: usize, line: Value) {
        if let Some(stdout) = &*self.processes.lock().unwrap()[process].stdout.lock().unwrap() {
            let _ = stdout.send(line.to_string());
        }
    }

    pub fn exits(&self, process: usize) {
        self.processes.lock().unwrap()[process].stdout.lock().unwrap().take();
    }

    pub fn was_started_with(&self, process: usize, name: &str, value: &str) -> bool {
        self.processes.lock().unwrap()[process].args.windows(2).any(|pair| pair == [name, value])
    }
}

pub struct Input(Box<dyn Fn(&str) -> std::io::Result<()> + Send + Sync>);

impl ResidentStdin for Input {
    fn write_line(&self, line: &str) -> std::io::Result<()> {
        (self.0)(line)
    }
}

impl AgyCommandRunner for FakeAgy {
    fn version(&self, _: &Path) -> Result<String, ProviderError> {
        Ok("agy 1.5.15".into())
    }

    fn usage(&self, _: &Path) -> Result<String, ProviderError> {
        Ok("{}".into())
    }

    fn mcp_add(&self, _: &Path, _: &str) -> Result<(), ProviderError> {
        Ok(())
    }

    fn spawn_turn(
        &self,
        _: &Path,
        _: &[String],
        _: &Path,
        prompt: &str,
        _: &[(String, String)],
    ) -> Result<SpawnedAgyTurn, ProviderError> {
        let line: Value = serde_json::from_str(prompt).unwrap();
        self.note(format!("print: {}", line["message"]["content"].as_str().unwrap()));
        Err(ProviderError::Protocol { message: "no print calls here".into() })
    }

    fn spawn_resident(
        &self,
        _: &Path,
        args: &[String],
        _: &Path,
        _: &[(String, String)],
    ) -> Result<SpawnedAgyResident, ProviderError> {
        let (sender, lines) = mpsc::unbounded_channel();
        let stdout = Arc::new(Mutex::new(Some(sender)));
        let pid = {
            let mut processes = self.processes.lock().unwrap();
            processes.push(FakeProcess { args: args.to_vec(), stdout: Arc::clone(&stdout) });
            99 + processes.len() as u32
        };
        self.note(format!("start {pid}"));
        let held = self.held.lock().unwrap().take();
        if let Some(held) = held {
            let _ = held.recv();
        }
        if self.refuses_to_start.load(Ordering::SeqCst) {
            return Err(ProviderError::Protocol { message: "no job".into() });
        }
        let resumed = args.iter().skip_while(|arg| *arg != "--conversation").nth(1);
        let conversation = resumed.cloned().unwrap_or_else(|| format!("conv-{pid}"));
        let first_line = self.first_line.lock().unwrap().clone().unwrap_or_else(|| init(&conversation));
        if !first_line.is_null() {
            stdout.lock().unwrap().as_ref().unwrap().send(first_line.to_string()).unwrap();
        }
        let (brain, answer, history) = (self.brain.clone(), *self.answer.lock().unwrap(), Arc::clone(&self.history));
        let ended = Arc::clone(&self.history);
        let input = move |line: &str| {
            let line: Value = serde_json::from_str(line).unwrap();
            assert_eq!(line["event"], "user");
            let prompt = line["message"]["content"].as_str().unwrap();
            let mut stdout = stdout.lock().unwrap();
            let Some(sender) = stdout.as_ref() else { return Err(std::io::ErrorKind::BrokenPipe.into()) };
            history.lock().unwrap().push(format!("{pid}: {prompt}"));
            for line in answer_to(prompt, &conversation, &brain, answer) {
                let _ = sender.send(line.to_string());
            }
            if answer == Answer::ConfirmationThenExit {
                stdout.take();
            }
            Ok(())
        };
        Ok(SpawnedAgyResident {
            pid,
            stdout: lines,
            kill: Box::new(move || ended.lock().unwrap().push(format!("end {pid}"))),
            stdin: Arc::new(Input(Box::new(input))),
        })
    }
}

/// Writes the transcript as `agy` does and returns the lines for stdout.
pub fn answer_to(prompt: &str, conversation: &str, brain: &Path, answer: Answer) -> Vec<Value> {
    if answer == Answer::Nothing {
        return Vec::new();
    }
    let index = transcript_steps(brain, conversation).len();
    append_to_transcript(brain, conversation, &json!({"step_index": index, "type": "USER_INPUT", "content": prompt}));
    let confirmed = if answer == Answer::ConfirmationOfAnotherConversation { "wrong" } else { conversation };
    let mut lines = vec![step(confirmed, json!({"step_type": "user_input", "step_index": index, "state": "DONE"}))];
    if answer == Answer::Whole {
        append_to_transcript(brain, conversation, &thought(index + 1, &format!("thought:{prompt}")));
        lines.extend(["reply:", prompt].map(|text| reply(conversation, text)));
        lines.push(success(conversation, prompt));
    }
    lines
}

pub fn init(conversation: &str) -> Value {
    json!({"event": "init", "conversation_id": conversation, "init": {"model": MODEL}})
}

pub fn step(conversation: &str, mut update: Value) -> Value {
    update["conversation_id"] = conversation.into();
    json!({"event": "step_update", "step_update": update})
}

pub fn reply(conversation: &str, text: &str) -> Value {
    step(conversation, json!({"step_type": "agent_response", "state": "ACTIVE", "text_delta": text}))
}

pub fn success(conversation: &str, text: &str) -> Value {
    json!({"event": "result", "result": {"conversation_id": conversation, "status": "SUCCESS", "response": text}})
}

pub fn failure(conversation: &str, error: &str) -> Value {
    json!({"event": "result", "result": {"conversation_id": conversation, "status": "ERROR", "error": error}})
}

pub fn thought(index: usize, text: &str) -> Value {
    json!({"step_index": index, "type": "PLANNER_RESPONSE", "source": "MODEL", "status": "DONE", "thinking": text})
}

pub fn transcript_steps(brain: &Path, conversation: &str) -> Vec<Value> {
    let lines = std::fs::read_to_string(transcript_file_path(brain, conversation)).unwrap_or_default();
    lines.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()
}

pub fn append_to_transcript(brain: &Path, conversation: &str, step: &Value) {
    use std::io::Write;
    let path = transcript_file_path(brain, conversation);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    writeln!(file, "{step}").unwrap();
}

/// A bridge with a fake `agy`.
pub struct Setup {
    pub(super) dir: TempDir,
    pub(super) bridge: AgyBridge,
    pub(super) agy: Arc<FakeAgy>,
}

impl Setup {
    pub fn new() -> Self {
        Self::with(Answer::Whole)
    }

    pub fn with(answer: Answer) -> Self {
        let dir = TempDir::new();
        let brain = dir.join("brain");
        let agy = Arc::new(FakeAgy {
            brain: brain.clone(),
            answer: Mutex::new(answer),
            refuses_to_start: AtomicBool::new(false),
            first_line: Mutex::default(),
            held: Mutex::default(),
            processes: Mutex::default(),
            history: Arc::default(),
        });
        let config = AgyBridgeConfig {
            agents_dir: None,
            auto_register_mcp: false,
            brain_dir: Some(brain),
            max_concurrent_turns: 8,
            transcript_stall_timeout: CONFIRM_LIMIT,
            idle_timeout: PATIENCE,
            // Only for print calls.
            turn_timeout: Duration::from_millis(200),
            ..Default::default()
        };
        Self { dir, bridge: AgyBridge::with_runner(config, agy.clone()), agy }
    }

    /// Starts a turn whose run has the name of its prompt.
    pub async fn start(&self, session: &str, prompt: &str) -> BackendStream {
        self.start_with(session, prompt, MODEL, &self.dir, None).await
    }

    pub async fn start_with(
        &self,
        session: &str,
        prompt: &str,
        model: &str,
        cwd: &Path,
        mcp_env: Option<AgyMcpSessionEnv>,
    ) -> BackendStream {
        let options = AgyTurnOptions { resident: true, mcp_env };
        let cwd = cwd.to_string_lossy();
        self.bridge
            .run_turn_with_options(session, prompt, model, cwd, vec![], prompt, options, CancellationToken::new())
            .await
            .unwrap()
    }

    pub async fn run(&self, session: &str, prompt: &str) -> Vec<TurnEvent> {
        collect(self.start(session, prompt).await).await
    }

    pub fn conversation(&self) -> Option<String> {
        self.bridge.session_conversation_id("s")
    }
}
