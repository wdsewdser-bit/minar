//! Loopback-only, owner-enabled, prompt-only Codex companion. Does not own a
//! Minar session, select a route for it, or read a subscription credential.
use crate::{
    auth::{self, Auth},
    Error, Ingress, Result, Server,
};
use axum::{
    extract::State,
    http::{header, HeaderMap},
    Extension, Json,
};
use harness_types::DeviceScope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
};
use tokio_util::sync::CancellationToken;

const MODEL: &str = "gpt-6.3-astra";
const EFFORT: &str = "persistent";
const TRANSPORT: &str = "codex-app-server";
const PROFILE: &str = "codex-persistent.json";
const CONTROL: Duration = Duration::from_secs(90);
const STOP: Duration = Duration::from_secs(20);
const CAPABILITY_TTL: Duration = Duration::from_secs(600);
const TEXT_LIMIT: usize = 64 * 1024;
const MAX_LINE: u64 = 2 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Companion {
    config_file: PathBuf,
    script: PathBuf,
    state: Arc<Mutex<LocalState>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerConfig {
    enabled: bool,
    #[serde(default)]
    codex_bin: PathBuf,
    #[serde(default)]
    codex_home: PathBuf,
}

struct Config {
    owner: OwnerConfig,
    fingerprint: blake3::Hash,
}

#[derive(Default)]
struct LocalState {
    checked: Option<(blake3::Hash, Instant, bool)>,
    checking: bool,
    run: Option<Run>,
    cancel: Option<CancellationToken>,
    seen: VecDeque<String>,
}

#[derive(Clone, Serialize)]
struct Run {
    id: String,
    status: Status,
    thread_id: Option<String>,
    turn_id: Option<String>,
    text: String,
    truncated: bool,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Starting,
    Running,
    Stopping,
    Completed,
    Interrupted,
    Failed,
    Unknown,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Action {
    Status,
    Check,
    Start { prompt: String, request_id: String },
    Stop { run_id: String },
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Event {
    Capability {
        model: String,
        effort: String,
        transport: String,
        auth: String,
    },
    Thread {
        thread_id: String,
    },
    Started {
        thread_id: String,
        turn_id: String,
    },
    TextDelta {
        thread_id: String,
        turn_id: String,
        text: String,
    },
    Finished {
        thread_id: String,
        turn_id: Option<String>,
        status: Status,
    },
    CancelledBeforeSend,
}

impl Event {
    fn confirms_capability(&self) -> bool {
        matches!(self, Self::Capability { model, effort, transport, auth }
            if model == MODEL && effort == EFFORT && transport == TRANSPORT && auth == "chatgpt")
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl Companion {
    pub(crate) fn new(home: &Path, script: PathBuf) -> Self {
        Self {
            config_file: home.join(PROFILE),
            script,
            state: Arc::default(),
        }
    }

    fn config(&self) -> Option<Config> {
        if !self.script.is_file() || !self.config_file.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        std::fs::File::open(&self.config_file)
            .ok()?
            .take(8193)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > 8192 {
            return None;
        }
        let owner: OwnerConfig = serde_json::from_slice(&bytes).ok()?;
        (owner.enabled && owner.codex_bin.is_absolute() && owner.codex_home.is_absolute()).then(
            || Config {
                owner,
                fingerprint: blake3::hash(&bytes),
            },
        )
    }

    fn snapshot(&self, config: Option<&Config>, instance_id: &str) -> Value {
        let state = self.state.lock().expect("companion state");
        let configured = config.is_some();
        let verified = config.and_then(|config| state.fresh_capability(config));
        let check = if !configured {
            "disabled"
        } else if state.checking {
            "checking"
        } else {
            match verified {
                Some(true) => "ready",
                Some(false) => "unavailable",
                None => "unchecked",
            }
        };
        json!({ "instance_id": instance_id, "configured": configured, "check": check,
            "capability": (check == "ready").then(|| json!({"model":MODEL,"effort":EFFORT,"transport":TRANSPORT,"auth":"chatgpt"})),
            "run": state.run })
    }

    fn command(&self, config: &Config, mode: &str) -> Command {
        let mut native = harness_process::command("node");
        native
            .arg(harness_process::path_for_node(&self.script).as_ref())
            .arg("--codex-bin")
            .arg(harness_process::path_for_node(&config.owner.codex_bin).as_ref())
            .arg("--codex-home")
            .arg(harness_process::path_for_node(&config.owner.codex_home).as_ref())
            .arg(mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut command = Command::from(native);
        command.kill_on_drop(true);
        command
    }

    fn check(&self, config: Config) -> Result<()> {
        let mut state = self.state.lock().expect("companion state");
        if state.checking || state.cancel.is_some() {
            return Err(Error::rpc(-32006, "COMPANION_BUSY"));
        }
        state.checking = true;
        state.checked = None;
        let service = self.clone();
        tokio::spawn(async move {
            let result = tokio::time::timeout(CONTROL, service.verify(&config))
                .await
                .ok()
                .unwrap_or(false);
            let mut state = service.state.lock().expect("companion state");
            state.checking = false;
            state.checked = Some((config.fingerprint, Instant::now(), result));
        });
        Ok(())
    }

    async fn verify(&self, config: &Config) -> bool {
        let Ok(mut child) = self.command(config, "--check").spawn() else {
            return false;
        };
        let Some(stdout) = child.stdout.take() else {
            return false;
        };
        let mut line = Vec::new();
        let mut reader = BufReader::new(stdout);
        let mut supported = false;
        loop {
            match read_event(&mut reader, &mut line).await {
                Ok(Some(event)) => supported |= event.confirms_capability(),
                Ok(None) => break,
                Err(_) => return false,
            }
        }
        supported && child.wait().await.is_ok_and(|status| status.success())
    }

    fn start(&self, config: Config, prompt: String, request_id: String) -> Result<()> {
        if prompt.trim().is_empty() || prompt.len() > 8000 || !valid_id(&request_id) {
            return Err(Error::invalid());
        }
        let mut state = self.state.lock().expect("companion state");
        if state.seen.contains(&request_id) {
            return Ok(());
        } // Never repeat an accepted turn.
        if state.checking || state.cancel.is_some() {
            return Err(Error::rpc(-32006, "COMPANION_BUSY"));
        }
        if state.fresh_capability(&config) != Some(true) {
            return Err(Error::rpc(-32019, "VERIFY_COMPANION_FIRST"));
        }
        let cancel = CancellationToken::new();
        state.run = Some(Run {
            id: request_id.clone(),
            status: Status::Starting,
            thread_id: None,
            turn_id: None,
            text: String::new(),
            truncated: false,
        });
        state.cancel = Some(cancel.clone());
        if state.seen.len() >= 256 {
            state.seen.pop_front();
        }
        state.seen.push_back(request_id.clone());
        let service = self.clone();
        tokio::spawn(async move {
            let status = service.run(&config, &request_id, prompt, cancel).await;
            let mut state = service.state.lock().expect("companion state");
            if let Some(run) = state.run.as_mut().filter(|run| run.id == request_id) {
                run.status = status;
            }
            state.cancel = None;
        });
        Ok(())
    }

    fn stop(&self, id: &str) -> Result<()> {
        let mut state = self.state.lock().expect("companion state");
        if state.run.as_ref().is_none_or(|run| run.id != id) {
            return Err(Error::not_found());
        }
        if let Some(cancel) = &state.cancel {
            cancel.cancel();
            state.run.as_mut().expect("checked run").status = Status::Stopping;
        }
        Ok(())
    }

    async fn run(
        &self,
        config: &Config,
        id: &str,
        prompt: String,
        cancel: CancellationToken,
    ) -> Status {
        if cancel.is_cancelled() {
            return Status::Interrupted;
        }
        let Ok(mut child) = self.command(config, "--host-stdio").spawn() else {
            return Status::Failed;
        };
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Status::Failed;
        };
        let Some(input) = serde_json::to_string(&json!({"prompt":prompt})).ok() else {
            return Status::Failed;
        };
        let mut line = Vec::new();
        let mut reader = BufReader::new(stdout);
        // Even a private-pipe write failure may have handed off the prompt.
        if !matches!(
            tokio::time::timeout(
                control_pipe_timeout(),
                stdin.write_all((input + "\n").as_bytes())
            )
            .await,
            Ok(Ok(()))
        ) {
            return Status::Unknown;
        }
        let start_deadline = tokio::time::sleep(CONTROL);
        tokio::pin!(start_deadline);
        let mut stop_deadline = None;
        let mut capable = false;
        let mut started = false;
        let terminal = loop {
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled(), if stop_deadline.is_none() => {
                    let deadline = tokio::time::Instant::now() + STOP;
                    if !matches!(tokio::time::timeout_at(deadline, stdin.write_all(b"cancel\n")).await, Ok(Ok(()))) {
                        break Status::Unknown;
                    }
                    stop_deadline = Some(deadline);
                    continue;
                },
                _ = async { if let Some(end) = stop_deadline { tokio::time::sleep_until(end).await } else { std::future::pending::<()>().await } } => break Status::Unknown,
                _ = &mut start_deadline, if !started && stop_deadline.is_none() => break Status::Unknown,
                event = read_event(&mut reader, &mut line) => event,
            };
            let Ok(Some(event)) = event else {
                break Status::Unknown;
            };
            if event.confirms_capability() {
                capable = true;
            }
            let mut state = self.state.lock().expect("companion state");
            let Some(run) = state.run.as_mut().filter(|run| run.id == id) else {
                break Status::Unknown;
            };
            match event {
                Event::Thread { thread_id } if capable && valid_id(&thread_id) => {
                    run.thread_id = Some(thread_id)
                }
                Event::Started { thread_id, turn_id }
                    if capable
                        && !started
                        && run.thread_id.as_deref() == Some(thread_id.as_str())
                        && valid_id(&turn_id) =>
                {
                    run.turn_id = Some(turn_id);
                    started = true;
                    if !cancel.is_cancelled() {
                        run.status = Status::Running;
                    }
                }
                Event::TextDelta {
                    thread_id,
                    turn_id,
                    text,
                } if started
                    && run.thread_id.as_deref() == Some(thread_id.as_str())
                    && run.turn_id.as_deref() == Some(turn_id.as_str())
                    && !cancel.is_cancelled() =>
                {
                    let room = TEXT_LIMIT.saturating_sub(run.text.len());
                    let mut end = room.min(text.len());
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    run.truncated |= end != text.len();
                    run.text.push_str(&text[..end]);
                }
                Event::Finished {
                    thread_id,
                    turn_id,
                    status,
                } if capable
                    && run.thread_id.as_deref() == Some(thread_id.as_str())
                    && run.turn_id == turn_id =>
                {
                    break match status {
                        Status::Completed | Status::Interrupted | Status::Failed if started => {
                            status
                        }
                        _ => Status::Unknown,
                    };
                }
                Event::CancelledBeforeSend if cancel.is_cancelled() && !started => {
                    break Status::Interrupted
                }
                _ => {}
            }
        };
        drop(stdin);
        let _ = tokio::time::timeout(Duration::from_secs(4), child.wait()).await;
        terminal
    }
}

fn control_pipe_timeout() -> Duration {
    Duration::from_secs(3)
}

impl LocalState {
    fn fresh_capability(&self, config: &Config) -> Option<bool> {
        self.checked
            .as_ref()
            .filter(|(stamp, at, _)| *stamp == config.fingerprint && at.elapsed() < CAPABILITY_TTL)
            .map(|(_, _, ok)| *ok)
    }
}

async fn read_event<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
) -> std::io::Result<Option<Event>> {
    let limit = MAX_LINE + 1 - line.len() as u64;
    let read = reader.take(limit).read_until(b'\n', line).await?;
    if read == 0 && line.is_empty() {
        return Ok(None);
    }
    if line.len() as u64 > MAX_LINE || line.last() != Some(&b'\n') {
        return Err(std::io::Error::other("invalid companion frame"));
    }
    let event = serde_json::from_slice(line)?;
    line.clear();
    Ok(Some(event))
}

pub(crate) async fn handle(
    State(server): State<Server>,
    Extension(ingress): Extension<Ingress>,
    headers: HeaderMap,
    action: std::result::Result<Json<Action>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<Value>> {
    let origin = auth::single(&headers, "origin")?.ok_or_else(Error::forbidden)?;
    let host = auth::single(&headers, "host")?.ok_or_else(Error::forbidden)?;
    if ingress.lan
        || headers.contains_key(header::AUTHORIZATION)
        || !server.allowlist.local_origin_allowed(origin, host)
    {
        return Err(Error::forbidden());
    }
    let auth = server.auth.clone();
    crate::blocking(move || {
        let device = auth.cookie_session(&headers, ingress, auth::now_ms())?;
        device.require(DeviceScope::Manage)?;
        device.require(DeviceScope::Send)?;
        if !Auth::matches_local_browser(&headers, &device)?
            || auth::single(&headers, "x-harness-csrf")? != Some(auth.csrf(&device).as_str())
        {
            return Err(Error::forbidden());
        }
        Ok(())
    })
    .await?;
    let Some(companion) = server.codex_companion.clone() else {
        return Ok(Json(
            json!({"configured":false,"check":"disabled","run":null,"instance_id":server.rpc.instance_id}),
        ));
    };
    let Json(action) = action.map_err(|_| Error::invalid())?;
    let stop_or_status = matches!(action, Action::Status | Action::Stop { .. });
    // Self-admitted (see lib.rs self_admitted): the middleware does not hold a permit for this route.
    let _admission = match &server.hot_ingress {
        Some(gate) => Some(gate.admit(format!("POST /api/local/codex-persistent {}", if stop_or_status {"stop/status"} else {"write"})).await?),
        None => None,
    };
    let readable = companion.clone();
    let mut config = crate::blocking(move || Ok(readable.config())).await?;
    match action {
        Action::Status => {}
        Action::Check => companion.check(config.take().ok_or_else(Error::forbidden)?)?,
        Action::Start { prompt, request_id } => companion.start(
            config.take().ok_or_else(Error::forbidden)?,
            prompt,
            request_id,
        )?,
        Action::Stop { run_id } => companion.stop(&run_id)?,
    }
    if !stop_or_status {
        let readable = companion.clone();
        config = crate::blocking(move || Ok(readable.config())).await?;
    }
    Ok(Json(
        companion.snapshot(config.as_ref(), &server.rpc.instance_id),
    ))
}
