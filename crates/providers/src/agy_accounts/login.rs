//! Signing in with `agy login`, and checking a login with it.

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::credentials::{parse_imported_credentials, read_slot_token_info, write_imported_credentials_to_cli_dir};
use super::login_output::{
    extract_logged_in_email, extract_oauth_url, next_login_line, parse_plan_number_prompt, parse_plan_option_line,
};
use super::{now_ms, random_hex, truncate_error, AgyAccountError, AgyAccountSession};
use crate::private_file;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

const BROWSER_URL_WAIT: Duration = Duration::from_millis(1800);

const MANUAL_URL_WAIT: Duration = Duration::from_secs(6);

/// How long `agy login`'s outputs are read after it ended. A program it started can keep them open.
const LAST_OUTPUT_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoginKind {
    Browser,
    Manual,
}

impl LoginKind {
    /// The login state shown while the user signs in.
    fn waiting(self) -> &'static str {
        match self {
            LoginKind::Browser => "pending_browser",
            LoginKind::Manual => "pending_manual",
        }
    }
}

pub(super) struct PendingLogin {
    pub(super) id: u64,
    pub(super) kind: LoginKind,
    pub(super) staging_dir: PathBuf,
    pub(super) authorization_url: Option<String>,
    pub(super) plan_options: Vec<String>,
    pub(super) plan_max: Option<u32>,
    pub(super) cancel: CancellationToken,
    /// Lines typed into `agy login`: the authorization code or the number of a plan.
    pub(super) answers: mpsc::Sender<String>,
}

/// What a running `agy login` has printed so far.
struct LoginOutput {
    url_found: Option<oneshot::Sender<()>>,
    email: Option<String>,
    plan_options: Vec<String>,
    /// The last line of stdout and of stderr that is not empty.
    last_lines: [String; 2],
}

impl AgyAccountSession {
    pub fn cancel_login(&self) -> Value {
        let _ = self.ensure_loaded();
        self.set_pending("idle", None);
        self.status()
    }

    /// Replaces the login in progress. The old one is stopped, also when two logins start at the same time.
    pub(super) fn set_pending(&self, login_state: &str, login: Option<PendingLogin>) {
        let previous = {
            let mut guard = self.state.lock().unwrap();
            guard.login_state = login_state.to_owned();
            std::mem::replace(&mut guard.pending, login)
        };
        if let Some(previous) = previous {
            previous.cancel.cancel();
            let _ = fs::remove_dir_all(&previous.staging_dir);
        }
    }

    pub async fn browser_begin(self: &Arc<Self>) -> Result<Value, AgyAccountError> {
        self.begin_login(LoginKind::Browser).await
    }

    pub async fn manual_begin(self: &Arc<Self>) -> Result<Value, AgyAccountError> {
        self.begin_login(LoginKind::Manual).await
    }

    /// Import an exported CPA or AGY OAuth credential JSON into an isolated slot after validating it with `agy login
    /// --status`.
    pub async fn import_credentials(self: &Arc<Self>, raw_json: &str) -> Result<Value, AgyAccountError> {
        // An unusable index is dealt with once there are credentials to store.
        let _ = self.ensure_loaded();
        let parsed = parse_imported_credentials(raw_json)?;

        private_file::create_dir_all(&self.root)
            .map_err(|e| AgyAccountError::Storage(format!("creating accounts root: {e}")))?;
        let staging_dir = self.root.join(format!("_staging-{}", random_hex(8)));
        let cli_dir = staging_dir.join("antigravity-cli");
        private_file::create_dir_all(&cli_dir)
            .map_err(|e| AgyAccountError::Storage(format!("creating staging cli dir: {e}")))?;

        let write_res = write_imported_credentials_to_cli_dir(&cli_dir, &parsed);
        if let Err(err) = write_res {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }

        let probe_res = self.verify_slot_credentials(&staging_dir).await;
        let verified_email = match probe_res {
            Ok(email) => email.or(parsed.email),
            Err(err) => {
                let _ = fs::remove_dir_all(&staging_dir);
                return Err(err);
            }
        };

        if let Err(err) = self.commit_staging_dir(None, &staging_dir, verified_email, now_ms()) {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }
        Ok(self.status())
    }

    async fn probe_email(&self, dir: &Path) -> Option<String> {
        let (_, output) = self.login_status(dir, tokio::time::sleep(Duration::from_secs(10))).await.ok()?;
        output.lines().find_map(extract_logged_in_email)
    }

    async fn verify_slot_credentials(&self, dir: &Path) -> Result<Option<String>, AgyAccountError> {
        let (status, output) = self.login_status(dir, tokio::time::sleep(Duration::from_secs(20))).await?;
        if !status.success() {
            let detail = output
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("The credentials are not valid or have expired");
            return Err(AgyAccountError::LoginFailed(format!(
                "AGY did not accept the credentials: {}",
                truncate_error(detail)
            )));
        }
        Ok(output.lines().find_map(extract_logged_in_email))
    }

    /// Runs `agy login --status` on the credentials in `dir` and returns what it printed. It is stopped once `limit`
    /// completes.
    pub(super) async fn login_status(
        &self,
        dir: &Path,
        limit: impl Future<Output = ()>,
    ) -> Result<(ExitStatus, String), AgyAccountError> {
        let failed = |e: std::io::Error| AgyAccountError::LoginFailed(format!("agy login --status: {e}"));
        let mut command = self.login_command(dir);
        command.arg("--status").stdin(Stdio::null());
        let mut child = self.start(command)?;
        let pid = child.id();
        let (mut stdout, mut stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let finished = async {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))?;
            let output = format!("{}\n{}", String::from_utf8_lossy(&out), String::from_utf8_lossy(&err));
            Ok((child.wait().await?, output))
        };
        let result = tokio::select! {
            result = finished => Some(result.map_err(failed)),
            () = limit => None,
        };
        match result {
            Some(result) => result,
            None => {
                terminate_child(&mut child, pid).await;
                Err(AgyAccountError::LoginFailed("The check of the AGY credentials timed out".into()))
            }
        }
    }

    /// `agy login` for the credentials in `dir`.
    fn login_command(&self, dir: &Path) -> std::process::Command {
        let mut command = harness_process::command(self.resolve_bin());
        command
            .arg(format!("--gemini_dir={}", dir.display()))
            .arg("login")
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    pub(super) fn start(&self, command: std::process::Command) -> Result<Child, AgyAccountError> {
        tokio::process::Command::from(command).kill_on_drop(true).spawn().map_err(|e| {
            AgyAccountError::LoginFailed(format!("agy could not be started ({}): {e}", self.resolve_bin().display()))
        })
    }

    pub async fn submit_code(&self, code: &str) -> Result<Value, AgyAccountError> {
        let _ = self.ensure_loaded();
        let trimmed = code.trim();
        if trimmed.is_empty() {
            return Err(AgyAccountError::InvalidArgument("authorization code is empty".into()));
        }
        let tx = {
            let mut guard = self.state.lock().unwrap();
            let waiting_plan = guard.login_state == "pending_plan";
            let tx = guard
                .pending
                .as_ref()
                .filter(|p| waiting_plan || p.kind == LoginKind::Manual)
                .map(|p| p.answers.clone());
            if waiting_plan {
                if let Some(p) = guard.pending.as_mut() {
                    p.plan_options.clear();
                    p.plan_max = None;
                    guard.login_state = p.kind.waiting().to_owned();
                }
            }
            tx
        }
        .ok_or(AgyAccountError::NoPendingManualLogin)?;

        tx.send(trimmed.to_owned()).await.map_err(|_| AgyAccountError::NoPendingManualLogin)?;
        Ok(self.status())
    }

    async fn begin_login(self: &Arc<Self>, kind: LoginKind) -> Result<Value, AgyAccountError> {
        let _ = self.ensure_loaded();
        private_file::create_dir_all(&self.root)
            .map_err(|e| AgyAccountError::Storage(format!("creating accounts root: {e}")))?;

        let login_id = self.next_login_id.fetch_add(1, Ordering::Relaxed);
        let staging_dir = self.root.join(format!("_staging-{}", random_hex(8)));
        private_file::create_dir_all(&staging_dir)
            .map_err(|e| AgyAccountError::Storage(format!("creating staging dir: {e}")))?;

        let mut command = self.login_command(&staging_dir);
        command.stdin(Stdio::piped());
        if kind == LoginKind::Manual {
            command.arg("--no-browser");
        }
        let mut child = self.start(command).inspect_err(|_| {
            let _ = fs::remove_dir_all(&staging_dir);
        })?;
        let (answers, typed) = mpsc::channel(4);
        tokio::spawn(type_answers(child.stdin.take().unwrap(), typed));

        let cancel = CancellationToken::new();
        let login = PendingLogin {
            id: login_id,
            kind,
            staging_dir: staging_dir.clone(),
            authorization_url: None,
            plan_options: Vec::new(),
            plan_max: None,
            cancel: cancel.clone(),
            answers: answers.clone(),
        };
        self.set_pending(kind.waiting(), Some(login));

        // Resolves with the sign-in address, and also when the login is over without one.
        let (url_found, url_or_end) = oneshot::channel();
        let output = Arc::new(Mutex::new(LoginOutput {
            url_found: Some(url_found),
            email: None,
            plan_options: Vec::new(),
            last_lines: Default::default(),
        }));
        let (stdout, stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let readers = [
            tokio::spawn(Arc::clone(self).read_login_output(login_id, stdout, 0, output.clone(), answers.clone())),
            tokio::spawn(Arc::clone(self).read_login_output(login_id, stderr, 1, output.clone(), answers)),
        ];
        tokio::spawn(Arc::clone(self).finish_login(login_id, child, staging_dir, cancel, readers, output));

        let wait_limit = match kind {
            LoginKind::Browser => BROWSER_URL_WAIT,
            LoginKind::Manual => MANUAL_URL_WAIT,
        };
        let _ = tokio::time::timeout(wait_limit, url_or_end).await;

        let (login_state, auth_url) = {
            let guard = self.state.lock().unwrap();
            let url = guard.pending.as_ref().filter(|p| p.id == login_id).and_then(|p| p.authorization_url.clone());
            (guard.login_state.clone(), url)
        };
        if kind == LoginKind::Manual && auth_url.is_none() && login_state.starts_with("failed:") {
            return Err(AgyAccountError::LoginFailed(login_state));
        }
        Ok(json!({
            "method": if kind == LoginKind::Browser { "browser" } else { "manual" },
            "login_state": login_state,
            "authorization_url": auth_url,
            "browser_opened_by_cli": kind == LoginKind::Browser,
        }))
    }

    /// Reads stdout (`stream` 0) or stderr (1) of `agy login` until it closes.
    async fn read_login_output(
        self: Arc<Self>,
        login_id: u64,
        mut reader: impl AsyncRead + Unpin,
        stream: usize,
        output: Arc<Mutex<LoginOutput>>,
        answers: mpsc::Sender<String>,
    ) {
        let mut unread = Vec::with_capacity(1024);
        loop {
            let ended = !matches!(reader.read_buf(&mut unread).await, Ok(1..));
            while let Some(line) = next_login_line(&mut unread, ended) {
                self.on_login_line(login_id, &line, stream, &output, &answers);
            }
            if ended {
                return;
            }
        }
    }

    fn on_login_line(
        &self,
        login_id: u64,
        line: &str,
        stream: usize,
        output: &Mutex<LoginOutput>,
        answers: &mpsc::Sender<String>,
    ) {
        let mut output = output.lock().unwrap();
        if !line.trim().is_empty() {
            output.last_lines[stream] = line.trim().to_owned();
        }
        if output.email.is_none() {
            output.email = extract_logged_in_email(line);
        }
        if let Some(option) = parse_plan_option_line(line).filter(|option| !output.plan_options.contains(option)) {
            output.plan_options.push(option);
        }
        let url = extract_oauth_url(line);
        let plans = parse_plan_number_prompt(line);
        if plans == Some(1) {
            let _ = answers.try_send("1".to_owned());
        }
        {
            let mut guard = self.state.lock().unwrap();
            let state = &mut *guard;
            let Some(login) = state.pending.as_mut().filter(|login| login.id == login_id) else { return };
            if login.authorization_url.is_none() {
                login.authorization_url.clone_from(&url);
            }
            if let Some(max) = plans.filter(|max| *max > 1) {
                login.plan_options.clone_from(&output.plan_options);
                login.plan_max = Some(max);
                state.login_state = "pending_plan".to_owned();
            }
        }
        if let Some(found) = url.and_then(|_| output.url_found.take()) {
            let _ = found.send(());
        }
    }

    /// Waits for `agy login` to end, then stores the account or the reason why there is none.
    async fn finish_login(
        self: Arc<Self>,
        login_id: u64,
        mut child: Child,
        staging_dir: PathBuf,
        cancel: CancellationToken,
        readers: [JoinHandle<()>; 2],
        output: Arc<Mutex<LoginOutput>>,
    ) {
        let pid = child.id();
        let ended = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            ended = tokio::time::timeout(LOGIN_TIMEOUT, child.wait()) => Some(ended),
        };
        if !matches!(ended, Some(Ok(_))) {
            terminate_child(&mut child, pid).await;
        }
        let read_the_rest = async {
            for reader in readers {
                let _ = reader.await;
            }
        };
        let _ = tokio::time::timeout(LAST_OUTPUT_WAIT, read_the_rest).await;
        let (email, reason) = {
            let mut output = output.lock().unwrap();
            let [stdout, stderr] = std::mem::take(&mut output.last_lines);
            (output.email.take(), if stderr.is_empty() { stdout } else { stderr })
        };
        let result = match ended {
            None => Err("cancelled".to_owned()),
            Some(Err(_)) => Err("The login timed out (5 minutes)".to_owned()),
            Some(Ok(Err(e))) => Err(format!("Waiting for agy login failed: {e}")),
            Some(Ok(Ok(status))) if status.success() => {
                self.finalize_staging_login(login_id, &staging_dir, email).await.map_err(|e| e.to_string())
            }
            Some(Ok(Ok(status))) if reason.is_empty() => Err(format!("agy login ended with an error ({status})")),
            Some(Ok(Ok(_))) => Err(format!("agy login failed: {}", truncate_error(&reason))),
        };
        if let Err(reason) = result {
            let _ = fs::remove_dir_all(&staging_dir);
            // Whoever cancelled a login has already set the state.
            self.finish_login_error(login_id, format!("failed: {reason}"));
        }
    }

    fn finish_login_error(&self, login_id: u64, state_msg: String) {
        let mut guard = self.state.lock().unwrap();
        if guard.pending.as_ref().is_some_and(|p| p.id == login_id) {
            guard.pending = None;
            guard.login_state = state_msg;
        }
    }

    async fn finalize_staging_login(
        &self,
        login_id: u64,
        staging_dir: &Path,
        hint_email: Option<String>,
    ) -> Result<(), AgyAccountError> {
        let token_info = read_slot_token_info(staging_dir).ok_or_else(|| {
            AgyAccountError::LoginFailed(
                "No AGY OAuth credentials were found in the separate directory (antigravity-oauth-token)".into(),
            )
        })?;
        let mut email = token_info.email.or(hint_email);
        if email.is_none() {
            email = self.probe_email(staging_dir).await;
        }
        self.commit_staging_dir(Some(login_id), staging_dir, email, now_ms())
    }
}

async fn type_answers(mut stdin: ChildStdin, mut answers: mpsc::Receiver<String>) {
    while let Some(answer) = answers.recv().await {
        if stdin.write_all(format!("{answer}\n").as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            return;
        }
    }
}

async fn terminate_child(child: &mut Child, pid: Option<u32>) {
    if let Some(pid) = pid {
        let _ = tokio::task::spawn_blocking(move || harness_process::kill_process_tree(pid)).await;
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}
