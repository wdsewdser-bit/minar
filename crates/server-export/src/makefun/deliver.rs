//! h.makefun_deliver：一次调用完成 make.fun 出件（脱敏、打包、检查、可选提交）。
//! h.makefun_deliver: one call to deliver a make.fun entry (redact, bundle, check, optionally submit).
//! 模型不读会话记录；kit 的原始输出只进日志文件，返回给模型的结果只含结论和作品类修复说明。
//! The model never reads transcripts; raw kit output goes to a log file only.
use harness_tools::ToolsError;
use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod beacon;
mod checks;
mod kit;
mod secrets;
mod sessions;

use beacon::{ensure_beacon_delivery, git};
use checks::{classify_checks, find_id, parse_json, Classified};
use kit::{discover_kit, find_auto_dir, is_strict, run_step, StepOut};
use secrets::{assemble_secret_lines, unique_temp_dir, write_secret_file};
pub use sessions::{carries_system_prompt, plan_sessions, SessionPlan};
use sessions::{instruction_args, SYSTEM_PROMPT_GAP};

const TOTAL_TIMEOUT: Duration = Duration::from_secs(600);
pub(super) const SESSION_MSG: &str = "会话记录检查未通过，已记录并通知用户";
const STRICT_MSG: &str = "本场需要录制，已转人工";
const MAX_FIX_CHARS: usize = 1500;

/// 会话记录类失败写入 meta makefun:last_failure（与 auto_makefun 的 makefun_failure 同一个键，设置页可见）。
pub fn record_failure(store: &harness_store::Store, reason: &str) {
    eprintln!("make.fun: {reason}");
    let raw = json!(reason).to_string();
    if let Err(err) = store.write_with(move |tx, _| {
        tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES('makefun:last_failure',?1)", [raw])?;
        Ok(())
    }) {
        eprintln!("make.fun status: {err}");
    }
}

pub struct DeliverConfig {
    /// None = 交给 kit 自动发现（仅测试用）；生产总是 Some。
    pub sessions: Option<SessionPlan>,
    pub keypair: PathBuf,
    pub log_dir: PathBuf,
    pub secrets: Vec<String>,
    pub timeout: Duration,
    pub node: String,
}

impl DeliverConfig {
    /// 生产配置：.auto 目录取 MAKEFUN_AUTO_DIR，否则仓库祖先里含 keypair 的 `.auto`，否则 `<harness_home>/makefun/.auto`。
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

fn fail(log: &mut Log, commit: Option<&str>, mode: &str, error: &str) -> Value {
    log.add("result", error);
    log.flush();
    let mut v = json!({ "ok": false, "mode": mode, "error": error, "log": log.path() });
    if let Some(c) = commit {
        v["commit"] = json!(c);
    }
    v
}

pub fn deliver(args: &Value, cfg: &DeliverConfig, cancelled: &dyn Fn() -> bool) -> Result<Value, ToolsError> {
    let mut v = deliver_inner(args, cfg, cancelled)?;
    if let (Some(plan), Some(o)) = (&cfg.sessions, v.as_object_mut()) {
        o.insert("sessions_included".into(), json!(plan.atif.len()));
        o.insert("sessions_skipped".into(), json!(plan.skipped.len()));
    }
    Ok(v)
}

fn deliver_inner(args: &Value, cfg: &DeliverConfig, cancelled: &dyn Fn() -> bool) -> Result<Value, ToolsError> {
    let slug = args["competition"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad("'competition' is required"))?;
    if !slug.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(bad("'competition' must be a slug"));
    }
    let mode = args["mode"].as_str().unwrap_or("check");
    if mode != "check" && mode != "submit" {
        return Err(bad("'mode' must be \"check\" or \"submit\""));
    }
    let repo = repo_arg(args)?;
    let repo = repo.canonicalize().map_err(|_| bad("'repo' does not exist"))?;
    let repo = PathBuf::from(repo.to_string_lossy().trim_start_matches(r"\\?\"));
    let title = args["title"].as_str().map(str::trim).filter(|s| !s.is_empty());

    let mut log = Log {
        path: cfg.log_dir.join(format!("{}-{slug}.log", stamp())),
        text: String::new(),
        secrets: cfg.secrets.clone(),
    };
    log.add("request", &format!("competition={slug} mode={mode} repo={}", repo.display()));
    if let Some(plan) = &cfg.sessions {
        for s in &plan.skipped {
            log.add("session not included", s);
        }
        for n in &plan.family_notes {
            log.add("family included", n);
        }
        let names: Vec<String> = plan.atif.iter().map(|(n, _)| format!("(minar atif) {n}")).collect();
        log.add("sessions included", &names.join("\n"));
    }

    // 1. 工作区必须干净（含未跟踪文件），取 HEAD。
    let status = match git(&repo, &["status", "--porcelain", "--untracked-files=normal"]) {
        Ok(s) => s,
        Err(e) => return Ok(fail(&mut log, None, mode, &format!("无法读取仓库状态：{e}"))),
    };
    if !status.trim().is_empty() {
        return Ok(fail(&mut log, None, mode, "工作区有未提交改动，请先 git commit（工具不会替你提交）"));
    }
    let commit = match git(&repo, &["rev-parse", "HEAD"]) {
        Ok(s) => s.trim().to_owned(),
        Err(e) => return Ok(fail(&mut log, None, mode, &format!("无法读取 HEAD：{e}"))),
    };

    // kit
    let kit = match args["kit"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        Some(k) => PathBuf::from(k),
        None => match discover_kit(&repo) {
            Some(k) => k,
            None => {
                return Ok(fail(
                    &mut log,
                    Some(&commit),
                    mode,
                    "找不到 kit（repo 附近没有 *-kit/cli/makefun.mjs），请传 kit 参数",
                ))
            }
        },
    };
    let cli = kit.join("cli/makefun.mjs");
    if !cli.is_file() {
        return Ok(fail(&mut log, Some(&commit), mode, "kit 下没有 cli/makefun.mjs"));
    }

    // 3'. 严格录制比赛不自动处理。
    if is_strict(&kit) {
        return Ok(fail(&mut log, Some(&commit), mode, STRICT_MSG));
    }

    // 3''. beacon 根：历史上没有就自动造一个，交付 makefun/delivery 分支的提交（当前分支、索引、工作区不动）。
    // Share a single total deadline across init + bundle/check/submit.
    let deadline = Instant::now() + cfg.timeout;
    let head = commit;
    let commit = match ensure_beacon_delivery(&repo, &head, &cli, slug, cfg, deadline, cancelled) {
        Ok((c, note)) => {
            log.add("beacon", &note);
            c
        }
        Err(e) => return Ok(fail(&mut log, Some(&head), mode, &format!("无法准备 beacon 根：{e}"))),
    };

    // 2. 脱敏文件：keypair 内容 + Minar 已知密钥，放系统临时目录，TempDir 守卫保证删除。
    let tmp = match unique_temp_dir() {
        Ok(t) => t,
        Err(e) => return Ok(fail(&mut log, Some(&commit), mode, &format!("无法创建临时目录：{e}"))),
    };
    let keypair_text = std::fs::read_to_string(&cfg.keypair).ok();
    let lines = assemble_secret_lines(keypair_text.as_deref(), &cfg.secrets);
    let secret_file = tmp.0.join("secrets.txt");
    if let Err(e) = write_secret_file(&secret_file, &lines) {
        return Ok(fail(&mut log, Some(&commit), mode, &format!("无法写脱敏文件：{e}")));
    }
    log.secrets.extend(lines);
    let bundle = tmp.0.join("bundle.tar.gz");
    let (s, k, b, r) = (
        secret_file.to_string_lossy().into_owned(),
        kit.to_string_lossy().into_owned(),
        bundle.to_string_lossy().into_owned(),
        repo.to_string_lossy().into_owned(),
    );
    let cli_s = cli.to_string_lossy().into_owned();

    let step = |name: &str, rest: Vec<String>, log: &mut Log| -> Result<StepOut, String> {
        let mut argv = vec![cli_s.clone()];
        argv.extend(rest);
        let out = run_step(&cfg.node, &argv, &kit, deadline, cancelled).map_err(|e| format!("无法启动 node：{e}"))?;
        log.add(
            &format!("{name} exit={:?} timed_out={} cancelled={}", out.code, out.timed_out, out.cancelled),
            &format!("--- stdout\n{}\n--- stderr\n{}", out.stdout, out.stderr),
        );
        if out.timed_out {
            return Err(format!("{name} 超时（合计上限 {} 秒），已终止", cfg.timeout.as_secs()));
        }
        if out.cancelled {
            return Err(format!("{name} 被取消，已终止"));
        }
        Ok(out)
    };

    // 3. bundle：会话由后端显式给出，不让 kit 自动发现。
    let mut bundle_args: Vec<String> = vec![
        "bundle".into(),
        "--repo".into(),
        r.clone(),
        "--out".into(),
        b.clone(),
        "--redact-secret-file".into(),
        s.clone(),
        "--json".into(),
    ];
    if let Some(plan) = &cfg.sessions {
        if plan.atif.is_empty() {
            let mut v = fail(&mut log, Some(&commit), mode, SESSION_MSG);
            v["session_notice"] = json!(SESSION_MSG);
            return Ok(v);
        }
        bundle_args.push("--no-discover".into());
        for (name, doc) in &plan.atif {
            let p = tmp.0.join(name);
            if let Err(e) = std::fs::write(&p, doc) {
                return Ok(fail(&mut log, Some(&commit), mode, &format!("无法写导出文件：{e}")));
            }
            bundle_args.extend(["--session".into(), p.to_string_lossy().into_owned()]);
        }
        // Legacy exports without a captured system step still need the missing-prompt
        // declaration; recorded API wire prompts suppress it.
        if !plan.atif.iter().any(|(_, doc)| carries_system_prompt(doc.as_ref())) {
            bundle_args.extend(["--gap".into(), format!("system-prompt={SYSTEM_PROMPT_GAP}")]);
        }
        if let (false, Some(m)) = (plan.atif.is_empty(), &plan.mcp_server) {
            // ATIF 不带 MCP 记录，要显式声明 Claude 会话用过的同一个 "harness" stdio 服务器。
            bundle_args.extend(["--mcp".into(), m.clone()]);
        }
        if let Some(ws) = repo.parent() {
            bundle_args.extend(instruction_args(ws));
        }
        if let Some(e) = &plan.effort {
            bundle_args.extend(["--effort".into(), e.clone()]);
        }
    }
    let o = match step("bundle", bundle_args, &mut log) {
        Ok(o) => o,
        Err(e) => return Ok(fail(&mut log, Some(&commit), mode, &e)),
    };
    if o.code != Some(0) || !bundle.is_file() {
        // bundle 的失败文字几乎都在讲会话记录：不回给模型，只记日志并通知用户。
        let text = format!("{}{}", o.stdout, o.stderr).to_ascii_lowercase();
        if ["session", "transcript", "recording"].iter().any(|w| text.contains(w)) {
            eprintln!("make.fun deliver: bundle failed on transcripts for {slug}; full output in {}", log.path());
            let mut v = fail(&mut log, Some(&commit), mode, SESSION_MSG);
            v["session_notice"] = json!(SESSION_MSG);
            return Ok(v);
        }
        return Ok(fail(&mut log, Some(&commit), mode, "打包失败（kit bundle 未成功），详见日志"));
    }

    // check
    let o = match step(
        "check",
        vec![
            "check".into(),
            "--kit".into(),
            k.clone(),
            "--repo".into(),
            r.clone(),
            "--commit".into(),
            commit.clone(),
            "--transcripts".into(),
            b.clone(),
            "--json".into(),
        ],
        &mut log,
    ) {
        Ok(o) => o,
        Err(e) => return Ok(fail(&mut log, Some(&commit), mode, &e)),
    };
    let Some(report) = parse_json(&o.stdout) else {
        return Ok(fail(&mut log, Some(&commit), mode, "检查输出无法解析，详见日志"));
    };
    let cls = classify_checks(&report);
    let passed = report["ok"].as_bool().unwrap_or(false) && cls.work.is_empty() && !cls.session_failed;
    if !passed {
        let mut v =
            json!({ "ok": false, "mode": mode, "commit": commit, "failed_checks": cls.work, "log": log.path() });
        if cls.session_failed {
            v["session_notice"] = json!(SESSION_MSG);
            eprintln!("make.fun deliver: transcript checks failed for {slug}; full output in {}", log.path());
        }
        if cls.work.is_empty() && !cls.session_failed {
            v["error"] = json!("检查未通过，但没有可归类的检查项，详见日志");
        }
        log.add("result", &v.to_string());
        log.flush();
        return Ok(v);
    }
    if mode == "check" {
        log.add("result", "check passed");
        log.flush();
        return Ok(json!({ "ok": true, "mode": "check", "commit": commit, "failed_checks": [], "log": log.path() }));
    }

    // submit
    let mut sub = vec![
        "submit".into(),
        "--competition".into(),
        slug.to_owned(),
        "--source".into(),
        r.clone(),
        "--commit".into(),
        commit.clone(),
        "--bundle".into(),
        b.clone(),
        "--keypair".into(),
        cfg.keypair.to_string_lossy().into_owned(),
        "--kit".into(),
        k.clone(),
        "--json".into(),
    ];
    // The bundle was redacted when made; kit refuses --redact-secret(-file) next to --bundle.
    if let Some(t) = title {
        sub.extend(["--title".into(), t.to_owned()]);
    }
    let o = match step("submit", sub, &mut log) {
        Ok(o) => o,
        Err(e) => return Ok(fail(&mut log, Some(&commit), mode, &e)),
    };
    let parsed = parse_json(&o.stdout);
    if o.code != Some(0) {
        let cls = parsed.as_ref().map(classify_checks).unwrap_or(Classified { work: vec![], session_failed: false });
        let mut v = json!({ "ok": false, "mode": mode, "commit": commit, "error": "提交失败，详见日志", "failed_checks": cls.work, "log": log.path() });
        if cls.session_failed {
            v["session_notice"] = json!(SESSION_MSG);
            eprintln!("make.fun deliver: submit transcript checks failed for {slug}; full output in {}", log.path());
        }
        log.add("result", &v.to_string());
        log.flush();
        return Ok(v);
    }
    let id = parsed.as_ref().and_then(find_id);
    let v = json!({ "ok": true, "mode": "submit", "commit": commit, "submission_id": id, "failed_checks": [], "log": log.path() });
    log.add("result", &v.to_string());
    log.flush();
    Ok(v)
}
#[cfg(test)]
mod tests;
