//! h.makefun_deliver: one call to deliver a make.fun entry (redact, bundle, check, optionally submit).
//! The model never reads transcripts: raw output of the kit goes to a log file only, and the answer holds the conclusion and what to fix in
//! the work.
use harness_tools::ToolsError;
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod beacon;
mod checks;
mod kit;
mod secrets;
mod sessions;

use beacon::{ensure_beacon_delivery, git};
use checks::{classify_checks, find_id, parse_json, Classified};
use kit::{argv_through_file, discover_kit, find_auto_dir, is_strict, run_step, StepOut};
use secrets::{assemble_secret_lines, unique_temp_dir, write_secret_file};
pub use sessions::{carries_system_prompt, plan_sessions, SessionPlan};
use sessions::{instruction_args, SYSTEM_PROMPT_GAP};

const TOTAL_TIMEOUT: Duration = Duration::from_secs(600);
pub(super) const SESSION_MSG: &str = "会话记录检查未通过，已记录并通知用户";
const STRICT_MSG: &str = "本场需要录制，已转人工";
const MAX_FIX_CHARS: usize = 1500;

/// Keeps a failure of the session records where the settings page shows it: next to the state of the automation that makes entries.
pub fn record_failure(store: &harness_store::Store, reason: &str) {
    eprintln!("make.fun: {reason}");
    let reason = reason.to_owned();
    if let Err(err) = store.write_with(move |tx, _| harness_store::meta::set(tx, "makefun:last_failure", &reason)) {
        eprintln!("make.fun status: {err}");
    }
}

pub struct DeliverConfig {
    /// None: the kit finds them by itself (tests only); production always passes Some.
    pub sessions: Option<SessionPlan>,
    pub keypair: PathBuf,
    pub log_dir: PathBuf,
    pub secrets: Vec<String>,
    pub timeout: Duration,
    pub node: String,
}

impl DeliverConfig {
    /// Production: the .auto directory is MAKEFUN_AUTO_DIR, else the `.auto` with a keypair in a parent of the repository, else
    /// `<harness_home>/makefun/.auto`.
    pub fn production(repo: &Path, secrets: Vec<String>) -> Self {
        let auto = find_auto_dir(repo);
        Self {
            sessions: None,
            keypair: auto.join("makefun-keypair.json"),
            log_dir: auto.join("deliver-logs"),
            secrets,
            timeout: TOTAL_TIMEOUT,
            node: harness_process::node_bin().to_string_lossy().into_owned(),
        }
    }
}

pub fn repo_arg(args: &Value) -> Result<PathBuf, ToolsError> {
    let repo = args["repo"].as_str().filter(|s| !s.trim().is_empty());
    repo.map(PathBuf::from).ok_or_else(|| ToolsError::InvalidArgument("makefun_deliver: 'repo' is required".into()))
}

fn bad(msg: &str) -> ToolsError {
    ToolsError::InvalidArgument(format!("makefun_deliver: {msg}"))
}

fn stamp() -> String {
    let secs =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // civil-from-days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

struct Log {
    path: PathBuf,
    text: String,
    secrets: Vec<String>,
}

impl Log {
    fn add(&mut self, title: &str, body: &str) {
        let mut body = body.to_owned();
        for s in &self.secrets {
            body = body.replace(s.as_str(), "[REDACTED]");
        }
        self.text.push_str(&format!("==== {title}\n{body}\n"));
    }

    fn flush(&self) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&self.path, &self.text);
    }

    fn path(&self) -> String {
        self.path.to_string_lossy().replace('\\', "/")
    }
}

/// One delivery: what was asked for, and the commit it is about.
struct Delivery<'a> {
    cfg: &'a DeliverConfig,
    cancelled: &'a dyn Fn() -> bool,
    slug: &'a str,
    mode: &'a str,
    title: Option<&'a str>,
    kit: Option<&'a str>,
    repo: PathBuf,
    /// Empty until the repository was read; then HEAD, and at last the commit with a beacon root.
    commit: String,
    log: Log,
}

/// The kit, and until when all of its commands together have to be done.
struct Kit {
    dir: PathBuf,
    cli: PathBuf,
    deadline: Instant,
}

pub fn deliver(args: &Value, cfg: &DeliverConfig, cancelled: &dyn Fn() -> bool) -> Result<Value, ToolsError> {
    let mut delivery = Delivery::new(args, cfg, cancelled)?;
    let mut answer = delivery.run().unwrap_or_else(|failure| failure);
    if let Some(plan) = &cfg.sessions {
        answer["sessions_included"] = json!(plan.atif.len());
        answer["sessions_skipped"] = json!(plan.skipped.len());
    }
    Ok(answer)
}

impl<'a> Delivery<'a> {
    fn new(args: &'a Value, cfg: &'a DeliverConfig, cancelled: &'a dyn Fn() -> bool) -> Result<Self, ToolsError> {
        let text = |key: &str| args[key].as_str().map(str::trim).filter(|s| !s.is_empty());
        let slug = text("competition").ok_or_else(|| bad("'competition' is required"))?;
        if !slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err(bad("'competition' must be a slug"));
        }
        let mode = args["mode"].as_str().unwrap_or("check");
        if mode != "check" && mode != "submit" {
            return Err(bad("'mode' must be \"check\" or \"submit\""));
        }
        let repo = repo_arg(args)?.canonicalize().map_err(|_| bad("'repo' does not exist"))?;
        let repo = PathBuf::from(repo.to_string_lossy().trim_start_matches(r"\\?\"));
        let path = cfg.log_dir.join(format!("{}-{slug}.log", stamp()));
        let log = Log { path, text: String::new(), secrets: cfg.secrets.clone() };
        let (title, kit) = (text("title"), text("kit"));
        Ok(Self { cfg, cancelled, slug, mode, title, kit, repo, commit: String::new(), log })
    }

    /// Both sides are the answer for the model; `Err` is the one of a delivery that stopped at a step.
    fn run(&mut self) -> Result<Value, Value> {
        self.log_request();
        self.check_repo()?;
        let kit = self.find_kit()?;
        self.ensure_beacon(&kit)?;
        let (dir, secrets) = self.write_secrets()?;
        let bundle = dir.path().join("bundle.tar.gz");
        self.bundle(&kit, dir.path(), &secrets, &bundle)?;
        self.check(&kit, &bundle)?;
        if self.mode == "check" {
            return Ok(self.finish(self.passed()));
        }
        self.submit(&kit, &bundle)
    }

    fn log_request(&mut self) {
        let request = format!("competition={} mode={} repo={}", self.slug, self.mode, self.repo.display());
        self.log.add("request", &request);
        let Some(plan) = &self.cfg.sessions else { return };
        for skipped in &plan.skipped {
            self.log.add("session not included", skipped);
        }
        for note in &plan.family_notes {
            self.log.add("family included", note);
        }
        let names: Vec<String> = plan.atif.iter().map(|(name, _)| format!("(minar atif) {name}")).collect();
        self.log.add("sessions included", &names.join("\n"));
    }

    /// The working tree has to be clean, untracked files included.
    fn check_repo(&mut self) -> Result<(), Value> {
        let status = git(&self.repo, &["status", "--porcelain", "--untracked-files=normal"])
            .map_err(|e| self.failed(&format!("无法读取仓库状态：{e}")))?;
        if !status.trim().is_empty() {
            return Err(self.failed("工作区有未提交改动，请先 git commit（工具不会替你提交）"));
        }
        let head = git(&self.repo, &["rev-parse", "HEAD"]).map_err(|e| self.failed(&format!("无法读取 HEAD：{e}")))?;
        self.commit = head.trim().to_owned();
        Ok(())
    }

    fn find_kit(&mut self) -> Result<Kit, Value> {
        let Some(dir) = self.kit.map(PathBuf::from).or_else(|| discover_kit(&self.repo)) else {
            return Err(self.failed("找不到 kit（repo 附近没有 *-kit/cli/makefun.mjs），请传 kit 参数"));
        };
        let cli = dir.join("cli/makefun.mjs");
        if !cli.is_file() {
            return Err(self.failed("kit 下没有 cli/makefun.mjs"));
        }
        // A competition with strict recording is for a person, not for a tool.
        if is_strict(&dir) {
            return Err(self.failed(STRICT_MSG));
        }
        Ok(Kit { dir, cli, deadline: Instant::now() + self.cfg.timeout })
    }

    /// The history needs a root with a beacon. Without one it is replayed on a branch of its own, and that is delivered.
    fn ensure_beacon(&mut self, kit: &Kit) -> Result<(), Value> {
        let Self { repo, commit, slug, cfg, cancelled, .. } = &*self;
        let (commit, note) = ensure_beacon_delivery(repo, commit, &kit.cli, slug, cfg, kit.deadline, cancelled)
            .map_err(|e| self.failed(&format!("无法准备 beacon 根：{e}")))?;
        self.log.add("beacon", &note);
        self.commit = commit;
        Ok(())
    }

    /// What the kit has to redact: the key pair and every secret Minar knows. The file goes away with its directory.
    fn write_secrets(&mut self) -> Result<(TempDir, PathBuf), Value> {
        let dir = unique_temp_dir().map_err(|e| self.failed(&format!("无法创建临时目录：{e}")))?;
        let keypair = std::fs::read_to_string(&self.cfg.keypair).ok();
        let lines = assemble_secret_lines(keypair.as_deref(), &self.cfg.secrets);
        let file = dir.path().join("secrets.txt");
        write_secret_file(&file, &lines).map_err(|e| self.failed(&format!("无法写脱敏文件：{e}")))?;
        self.log.secrets.extend(lines);
        Ok((dir, file))
    }

    fn bundle(&mut self, kit: &Kit, dir: &Path, secrets: &Path, bundle: &Path) -> Result<(), Value> {
        let mut args = vec!["bundle".into(), "--repo".into(), text(&self.repo), "--out".into(), text(bundle)];
        args.extend(["--redact-secret-file".into(), text(secrets), "--json".into()]);
        if let Some(plan) = &self.cfg.sessions {
            args.extend(self.declare_sessions(plan, dir)?);
        }
        let done = self.step(kit, "bundle", args)?;
        if done.code == Some(0) && bundle.is_file() {
            return Ok(());
        }
        // Nearly every failure of this command is about the recording. That is for the user, not for the model.
        let output = format!("{}{}", done.stdout, done.stderr).to_ascii_lowercase();
        if ["session", "transcript", "recording"].iter().any(|word| output.contains(word)) {
            self.tell_user("bundle failed on transcripts");
            return Err(self.session_failure());
        }
        Err(self.failed("打包失败（kit bundle 未成功），详见日志"))
    }

    /// The sessions are named one by one: the kit must not look for others.
    fn declare_sessions(&mut self, plan: &SessionPlan, dir: &Path) -> Result<Vec<String>, Value> {
        if plan.atif.is_empty() {
            return Err(self.session_failure());
        }
        let mut args = vec!["--no-discover".to_owned()];
        for (name, doc) in &plan.atif {
            let file = dir.join(name);
            std::fs::write(&file, doc).map_err(|e| self.failed(&format!("无法写导出文件：{e}")))?;
            args.extend(["--session".into(), text(&file)]);
        }
        // Exports without a recorded system prompt have to say that it is missing.
        if !plan.atif.iter().any(|(_, doc)| carries_system_prompt(doc.as_ref())) {
            args.extend(["--gap".into(), format!("system-prompt={SYSTEM_PROMPT_GAP}")]);
        }
        // The exports do not name the MCP server the Claude sessions had.
        if let Some(server) = &plan.mcp_server {
            args.extend(["--mcp".into(), server.clone()]);
        }
        if let Some(workspace) = self.repo.parent() {
            args.extend(instruction_args(workspace));
        }
        if let Some(effort) = &plan.effort {
            args.extend(["--effort".into(), effort.clone()]);
        }
        Ok(args)
    }

    fn check(&mut self, kit: &Kit, bundle: &Path) -> Result<(), Value> {
        let mut args = vec!["check".into(), "--kit".into(), text(&kit.dir), "--repo".into(), text(&self.repo)];
        args.extend(["--commit".into(), self.commit.clone(), "--transcripts".into(), text(bundle), "--json".into()]);
        let done = self.step(kit, "check", args)?;
        let Some(report) = parse_json(&done.stdout) else {
            return Err(self.failed("检查输出无法解析，详见日志"));
        };
        let found = classify_checks(&report);
        if report["ok"].as_bool() == Some(true) && found.work.is_empty() && !found.session_failed {
            return Ok(());
        }
        let unknown = found.work.is_empty() && !found.session_failed;
        let error = unknown.then_some("检查未通过，但没有可归类的检查项，详见日志");
        Err(self.refused(found, error, "transcript checks failed"))
    }

    fn submit(&mut self, kit: &Kit, bundle: &Path) -> Result<Value, Value> {
        let mut args = vec!["submit".into(), "--competition".into(), self.slug.into()];
        args.extend(["--source".into(), text(&self.repo), "--commit".into(), self.commit.clone()]);
        args.extend(["--bundle".into(), text(bundle), "--keypair".into(), text(&self.cfg.keypair)]);
        args.extend(["--kit".into(), text(&kit.dir), "--json".into()]);
        // The bundle was redacted when it was made; the kit refuses --redact-secret(-file) next to --bundle.
        if let Some(title) = self.title {
            args.extend(["--title".into(), title.into()]);
        }
        let done = self.step(kit, "submit", args)?;
        let report = parse_json(&done.stdout);
        if done.code != Some(0) {
            let found = report.as_ref().map(classify_checks);
            let found = found.unwrap_or(Classified { work: vec![], session_failed: false });
            return Err(self.refused(found, Some("提交失败，详见日志"), "submit transcript checks failed"));
        }
        let mut answer = self.passed();
        answer["submission_id"] = json!(report.as_ref().and_then(find_id));
        Ok(self.finish(answer))
    }

    /// Runs one command of the kit. Its whole output goes to the log.
    fn step(&mut self, kit: &Kit, name: &str, args: Vec<String>) -> Result<StepOut, Value> {
        let argv: Vec<String> = std::iter::once(text(&kit.cli)).chain(args).collect();
        // The guard keeps the argument file until the command has ended.
        let (argv, _args_dir) = argv_through_file(argv).map_err(|e| self.failed(&format!("无法写参数文件：{e}")))?;
        let done = run_step(&self.cfg.node, &argv, &kit.dir, kit.deadline, self.cancelled)
            .map_err(|e| self.failed(&format!("无法启动 node：{e}")))?;
        self.log.add(
            &format!("{name} exit={:?} timed_out={} cancelled={}", done.code, done.timed_out, done.cancelled),
            &format!("--- stdout\n{}\n--- stderr\n{}", done.stdout, done.stderr),
        );
        if done.timed_out {
            let limit = self.cfg.timeout.as_secs();
            return Err(self.failed(&format!("{name} 超时（合计上限 {limit} 秒），已终止")));
        }
        if done.cancelled {
            return Err(self.failed(&format!("{name} 被取消，已终止")));
        }
        Ok(done)
    }

    fn passed(&self) -> Value {
        json!({ "ok": true, "mode": self.mode, "commit": self.commit, "failed_checks": [], "log": self.log.path() })
    }

    fn failed(&mut self, error: &str) -> Value {
        self.log.add("result", error);
        self.log.flush();
        let mut answer = json!({ "ok": false, "mode": self.mode, "error": error, "log": self.log.path() });
        if !self.commit.is_empty() {
            answer["commit"] = json!(self.commit);
        }
        answer
    }

    fn session_failure(&mut self) -> Value {
        let mut answer = self.failed(SESSION_MSG);
        answer["session_notice"] = json!(SESSION_MSG);
        answer
    }

    /// The kit said no: the model gets the work there is to do, the user what is wrong with the recording.
    fn refused(&mut self, found: Classified, error: Option<&str>, notice: &str) -> Value {
        let mut answer = json!({ "ok": false, "mode": self.mode, "commit": self.commit, "failed_checks": found.work, "log": self.log.path() });
        if let Some(error) = error {
            answer["error"] = json!(error);
        }
        if found.session_failed {
            answer["session_notice"] = json!(SESSION_MSG);
            self.tell_user(notice);
        }
        self.finish(answer)
    }

    fn finish(&mut self, answer: Value) -> Value {
        self.log.add("result", &answer.to_string());
        self.log.flush();
        answer
    }

    fn tell_user(&self, what: &str) {
        eprintln!("make.fun deliver: {what} for {}; full output in {}", self.slug, self.log.path());
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests;
