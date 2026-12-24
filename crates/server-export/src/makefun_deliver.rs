//! h.makefun_deliver：一次调用完成 make.fun 出件（脱敏、打包、检查、可选提交）。
//! h.makefun_deliver: one call to deliver a make.fun entry (redact, bundle, check, optionally submit).
//! 模型不读会话记录；kit 的原始输出只进日志文件，返回给模型的结果只含结论和作品类修复说明。
//! The model never reads transcripts; raw kit output goes to a log file only.
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harness_tools::ToolsError;
use serde_json::{json, Value};

const TOTAL_TIMEOUT: Duration = Duration::from_secs(600);
const SESSION_MSG: &str = "会话记录检查未通过，已记录并通知用户";
const STRICT_MSG: &str = "本场需要录制，已转人工";
const MAX_FIX_CHARS: usize = 1500;

/// 由后端确定的会话清单：调用会话所在的整个会话家族里，能定位到 Claude 会话文件的那些。
/// Backend-determined sessions: the caller's whole family, those with a locatable Claude session file.
#[derive(Default, Debug)]
pub struct SessionPlan {
    /// Minar 导出的 ATIF 轨迹（文件名, JSON 文本）：Claude 通道的回合由 jsonl 解析而来，其余通道的回合取自事件库；运行时写进临时目录，用完删除。
    pub atif: Vec<(String, String)>,
    pub skipped: Vec<String>,
    pub effort: Option<String>,
    /// 每个被纳入的会话家族及原因（写入日志）。
    pub family_notes: Vec<String>,
    /// bundle 的 --mcp 值：Minar 实际用来启动 "harness" MCP 服务器的命令（与 claude bridge 拼装的一致）。
    pub mcp_server: Option<String>,
}

const CLAUDE_BACKEND_KINDS: [&str; 2] = ["claude-bridge", "claude"];

/// 家族 = 根会话下 parent_session_id 递归得到的全部会话（含根）。只查库，不碰文件内容。
/// Family = root plus every descendant via parent_session_id. Store lookups only.
pub fn family_ids(db: &rusqlite::Connection, session_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut root = session_id.to_owned();
    for _ in 0..64 {
        let parent: Option<String> =
            db.query_row("SELECT parent_session_id FROM session WHERE id=?1", [&root], |r| r.get(0)).unwrap_or(None);
        match parent {
            Some(p) if !p.is_empty() => root = p,
            _ => break,
        }
    }
    let mut q = db.prepare(
        "WITH RECURSIVE t(id) AS (SELECT ?1 UNION SELECT s.id FROM session s JOIN t ON s.parent_session_id=t.id) SELECT id FROM t",
    )?;
    let ids = q.query_map([&root], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

/// Minar 存的 Claude SDK session uuid（provider_resume 元数据里的 native_ref）。
pub fn claude_uuid(db: &rusqlite::Connection, session_id: &str) -> Option<String> {
    for kind in CLAUDE_BACKEND_KINDS {
        let raw: Option<String> = db
            .query_row(
                "SELECT value_json FROM meta WHERE key=?1",
                [format!("provider_resume:{kind}:{session_id}")],
                |r| r.get(0),
            )
            .ok();
        let v: Value = serde_json::from_str(raw.as_deref()?).ok()?;
        if let Some(u) = v["native_ref"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
        {
            return Some(u.to_owned());
        }
    }
    None
}

/// 一个 Minar 会话先后用过的全部 Claude SDK session uuid（旧 -> 新）。每次换窗 SDK 都会新开一个 jsonl，
/// provider_resume 只留最新的一个；旧的记在 context.* 事件里。
/// Every Claude SDK session uuid a Minar session has used, oldest first: each window switch opens a new jsonl.
pub fn claude_uuids(db: &rusqlite::Connection, session_id: &str) -> Vec<String> {
    let recorded = || -> rusqlite::Result<Vec<Option<String>>> {
        let mut q = db.prepare(
            "SELECT json_extract(payload_json,'$.old_native_session'), json_extract(payload_json,'$.native'), json_extract(payload_json,'$.new_native_session')
             FROM event WHERE stream_id=?1 AND type IN ('context.bridge_handoff','context.bridge_handoff_cancelled','context.bridge_ledger','context.handoff_advised') ORDER BY seq",
        )?;
        let rows = q
            .query_map([session_id], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?]))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().flatten().collect())
    };
    let mut out: Vec<String> = Vec::new();
    for u in recorded().unwrap_or_default().into_iter().flatten() {
        if !u.is_empty() && u.chars().all(|c| c.is_ascii_hexdigit() || c == '-') && !out.contains(&u) {
            out.push(u);
        }
    }
    if let Some(u) = claude_uuid(db, session_id) {
        out.retain(|x| *x != u);
        out.push(u);
    }
    out
}

/// 没留下 context.* 事件的窗口：用 Minar 封存的检查点锚点（该会话自己的 assistant 行 uuid）在同一项目目录里认出它的 jsonl。
/// Windows that left no context.* event: find their jsonl by the assistant line uuids Minar sealed for this very session.
fn files_by_sealed_anchor(db: &rusqlite::Connection, session_id: &str, known: &[PathBuf]) -> Vec<PathBuf> {
    let anchors = || -> rusqlite::Result<Vec<String>> {
        let mut q = db.prepare(
            "SELECT DISTINCT json_extract(e.payload_json,'$.backend_checkpoint_ref') FROM event e JOIN run r ON r.id=e.run_id
             WHERE e.stream_id=?1 AND e.type='checkpoint.sealed' AND r.backend_id LIKE 'claude%' AND json_extract(e.payload_json,'$.backend_checkpoint_ref') IS NOT NULL",
        )?;
        let rows = q.query_map([session_id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    };
    let mut missing = anchors().unwrap_or_default();
    // 锚点必须是某一行自己的 uuid；正文里引用到同一串字符不算。
    let mut owns_any = |file: &Path| {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        let before = missing.len();
        missing.retain(|a| {
            !text.lines().any(|l| {
                l.contains(a.as_str()) && serde_json::from_str::<Value>(l).is_ok_and(|v| v["uuid"] == a.as_str())
            })
        });
        (before != missing.len(), missing.is_empty())
    };
    for f in known {
        if owns_any(f).1 {
            return Vec::new();
        }
    }
    let Some(dir) = known.last().and_then(|f| f.parent()) else { return Vec::new() };
    let mut found = Vec::new();
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
        if f.extension().is_none_or(|x| x != "jsonl") || known.contains(&f) {
            continue;
        }
        let (hit, done) = owns_any(&f);
        if hit {
            found.push(f);
        }
        if done {
            break;
        }
    }
    found.sort_by_key(|f| f.metadata().and_then(|m| m.modified()).ok());
    found
}

/// ~/.claude/projects/*/<uuid>.jsonl：只看文件是否存在。
pub fn locate_session_file(projects: &Path, uuid: &str) -> Option<PathBuf> {
    let name = format!("{uuid}.jsonl");
    std::fs::read_dir(projects).ok()?.flatten().map(|e| e.path().join(&name)).find(|p| p.is_file())
}

/// 规范化路径用于比较：统一分隔符、去掉尾部斜杠、忽略大小写。
pub fn norm_path(p: &str) -> String {
    p.replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
}

/// 真实写过 repo 目录下文件的会话：type='file.change' 且 phase='applied' 的事件，按会话统计不同文件数。
/// Sessions that really wrote files under the repo: applied file.change events, distinct files per session.
pub fn repo_authors(db: &rusqlite::Connection, repo: &Path) -> rusqlite::Result<Vec<(String, usize)>> {
    let prefix = format!("{}/", norm_path(&repo.to_string_lossy()));
    let has_file_change: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='file_change')",
        [],
        |r| r.get(0),
    )?;
    let has_workspace: bool =
        db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='workspace')", [], |r| {
            r.get(0)
        })?;
    let rows: Vec<(String, String, String)> = if has_file_change {
        let sql = if has_workspace {
            "SELECT e.stream_id, COALESCE(w.path_display, fc.workspace_id), fc.path_key
             FROM file_change fc
             JOIN event e ON e.gseq = COALESCE(fc.completed_gseq, fc.prepared_gseq)
             LEFT JOIN workspace w ON w.id = fc.workspace_id
             WHERE fc.phase = 'applied'
             ORDER BY COALESCE(fc.completed_gseq, fc.prepared_gseq)"
        } else {
            "SELECT e.stream_id, fc.workspace_id, fc.path_key
             FROM file_change fc
             JOIN event e ON e.gseq = COALESCE(fc.completed_gseq, fc.prepared_gseq)
             WHERE fc.phase = 'applied'
             ORDER BY COALESCE(fc.completed_gseq, fc.prepared_gseq)"
        };
        let mut q = db.prepare(sql)?;
        let collected = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        collected
    } else {
        let mut q = db.prepare("SELECT stream_id, payload_json FROM event WHERE type='file.change' ORDER BY gseq")?;
        let mut out = Vec::new();
        for item in q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (sid, raw) = item?;
            let Ok(p) = serde_json::from_str::<Value>(&raw) else { continue };
            if p["phase"].as_str() != Some("applied") {
                continue;
            }
            let Some(key) = p["path_key"].as_str() else { continue };
            let ws = p["workspace_id"].as_str().unwrap_or("");
            out.push((sid, ws.to_owned(), key.to_owned()));
        }
        out
    };
    let mut by: Vec<(String, std::collections::BTreeSet<String>)> = Vec::new();
    for (sid, ws, key) in rows {
        let key = key.replace('\\', "/");
        let abs = if key.starts_with('/') || key.as_bytes().get(1) == Some(&b':') {
            key
        } else {
            format!("{}/{}", ws.replace('\\', "/").trim_end_matches('/'), key)
        };
        let abs = norm_path(&abs);
        if !abs.starts_with(&prefix) {
            continue;
        }
        match by.iter_mut().find(|(s, _)| *s == sid) {
            Some((_, set)) => {
                set.insert(abs);
            }
            None => by.push((sid, std::collections::BTreeSet::from([abs]))),
        }
    }
    Ok(by.into_iter().map(|(s, set)| (s, set.len())).collect())
}

/// 调用者的家族，加上所有真实写过 repo 的会话所在的家族（按根会话去重）。
pub fn families_to_include(
    db: &rusqlite::Connection,
    session_id: &str,
    repo: Option<&Path>,
) -> (Vec<String>, Vec<String>) {
    let mut ids = family_ids(db, session_id).unwrap_or_else(|_| vec![session_id.to_owned()]);
    let caller_ids = ids.clone();
    let mut notes = vec![format!("家族 {session_id}：调用者所在的会话家族（{} 个会话）", ids.len())];
    let Some(repo) = repo else { return (ids, notes) };
    for (author, files) in repo_authors(db, repo).unwrap_or_default() {
        if ids.contains(&author) {
            // 已被调用者的家族或前面纳入的家族覆盖；只有调用者家族里的作者才记到调用者那一行。
            if caller_ids.contains(&author) {
                if let Some(n) = notes.first_mut() {
                    n.push_str(&format!("；{author} 写过 {files} 个仓库文件"));
                }
            }
            continue;
        }
        let fam = family_ids(db, &author).unwrap_or_else(|_| vec![author.clone()]);
        notes.push(format!("家族（经 {author}）：写过 {files} 个仓库文件，共 {} 个会话", fam.len()));
        for id in fam {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    (ids, notes)
}

/// The session's own thinking level is a real provider effort (ChatGPT lists `persistent`
/// beside `max`); declare it as is. Only the kit's placeholder words declare nothing.
fn effort_declarable(level: &str) -> bool {
    !level.is_empty() && !["auto", "custom", "default", "unknown", "null", "n/a"].contains(&level)
}

pub fn plan_sessions(
    db: &rusqlite::Connection,
    root_dir: &Path,
    session_id: &str,
    claude_dir: Option<&Path>,
    repo: Option<&Path>,
) -> SessionPlan {
    let mut plan = SessionPlan::default();
    plan.effort = db
        .query_row("SELECT current_thinking FROM session WHERE id=?1", [session_id], |r| r.get::<_, Option<String>>(0))
        .ok()
        .flatten()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| effort_declarable(s));
    let (ids, notes) = families_to_include(db, session_id, repo);
    plan.family_notes = notes;
    let projects = claude_dir.map(|d| d.join("projects"));
    for id in ids {
        // Claude 通道的回合走 Claude 的 jsonl（只定位路径）；其余通道的回合由 Minar 导出 ATIF。两者时间段不重叠。
        let mut included = false;
        let prefix = repo.map(|r| format!("{}/", norm_path(&r.to_string_lossy())));
        let keep_repo = |changes: &mut Vec<crate::makefun_atif::ChangeRow>| {
            if let Some(prefix) = &prefix {
                changes.retain(|c| norm_path(&c.path).starts_with(prefix.as_str()));
            }
        };
        if let Some(p) = &projects {
            let mut files: Vec<PathBuf> = Vec::new();
            for u in claude_uuids(db, &id) {
                match locate_session_file(p, &u) {
                    Some(f) => files.push(f),
                    None => plan.skipped.push(format!("{id}: Claude 会话文件未找到（{u}）")),
                }
            }
            let mut extra = files_by_sealed_anchor(db, &id, &files);
            extra.append(&mut files);
            let files = extra;
            if !files.is_empty() {
                // Claude 通道的回合：解析 jsonl（只用代码，不输出内容），把 Minar 的文件改动挂到发起它的 run_code 调用上。
                let (parent, cwd): (Option<String>, String) = db
                    .query_row("SELECT s.parent_session_id, COALESCE(w.path_display,'') FROM session s LEFT JOIN workspace w ON w.id=s.workspace_id WHERE s.id=?1", [&id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .unwrap_or((None, String::new()));
                let windows = crate::makefun_atif::claude_windows(db, &id).unwrap_or_default();
                let mut changes = crate::makefun_atif::load_changes(db, root_dir, &id, &windows).unwrap_or_default();
                keep_repo(&mut changes);
                let mut seen = std::collections::HashSet::new();
                let (mut assistant, mut user, mut derived, mut exported) = (0, 0, 0, 0);
                for (n, file) in files.iter().enumerate() {
                    let Some((doc, stats)) = crate::makefun_claude::build_claude_atif(
                        file,
                        &id,
                        parent.as_deref(),
                        &cwd,
                        &changes,
                        &mut seen,
                    ) else {
                        continue;
                    };
                    // 最新窗口沿用原文件名，更早的窗口按先后编号。
                    let name = if n + 1 == files.len() {
                        format!("minar-{id}.claude.atif.json")
                    } else {
                        format!("minar-{id}.w{}.claude.atif.json", n + 1)
                    };
                    plan.atif.push((name, doc.to_string()));
                    assistant += stats.assistant;
                    user += stats.user;
                    derived += stats.derived;
                    exported += 1;
                }
                if exported > 0 {
                    plan.family_notes.push(format!("{id}: Claude 会话导出为 ATIF（{exported} 个窗口，assistant {assistant} 条，用户输入 {user} 条，派生写入 {derived}，丢弃归属不唯一的改动 {}）", changes.len().saturating_sub(derived)));
                    included = true;
                } else {
                    plan.skipped.push(format!("{id}: Claude 会话文件无可导出的回合"));
                }
            }
        }
        let atif = crate::makefun_atif::fetch_input(db, root_dir, &id).ok().flatten().and_then(|mut i| {
            // 只保留作品仓库里的文件改动，仓库外的临时文件不进记录。
            if let Some(repo) = repo {
                let prefix = format!(
                    "{}/",
                    repo.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
                );
                i.changes.retain(|c| c.path.replace('\\', "/").to_ascii_lowercase().starts_with(&prefix));
            }
            crate::makefun_atif::build_atif(&i)
        });
        if let Some(doc) = atif {
            plan.atif.push((format!("minar-{id}.atif.json"), doc.to_string()));
            included = true;
        }
        if !included && !plan.skipped.iter().any(|s| s.starts_with(&format!("{id}:"))) {
            plan.skipped.push(format!("{id}: 无可导出的会话记录，未包含"));
        }
    }
    plan
}

/// bundle 的指令文件声明：Minar 的 Claude 通道只加载 project 级设置（cwd 里的 CLAUDE.md 等），不读用户级配置。
/// 工作区里有 CLAUDE.md / AGENTS.md 就逐个 --context 带上；没有任何指令文件才声明 --instructions none；有 .claude 目录则不替模型下结论。
const SYSTEM_PROMPT_GAP: &str = "the Minar harness does not record the assembled system prompt in its session log";

pub fn carries_system_prompt(doc: &[u8]) -> bool {
    serde_json::from_slice::<Value>(doc)
        .ok()
        .and_then(|v| v["steps"].as_array().map(|steps| steps.iter().any(|s| s["source"] == "system")))
        .unwrap_or(false)
}

pub fn instruction_args(workspace: &Path) -> Vec<String> {
    let mut args = Vec::new();
    for name in ["CLAUDE.md", "AGENTS.md"] {
        let p = workspace.join(name);
        if p.is_file() {
            args.extend(["--context".to_owned(), p.to_string_lossy().into_owned()]);
        }
    }
    if args.is_empty() && !workspace.join(".claude").exists() {
        args.extend(["--instructions".to_owned(), "none".to_owned()]);
    }
    args
}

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

fn find_auto_dir(repo: &Path) -> PathBuf {
    if let Ok(dir) = std::env::var("MAKEFUN_AUTO_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    for dir in repo.ancestors().skip(1) {
        let cand = dir.join(".auto");
        if cand.join("makefun-keypair.json").is_file() {
            return cand;
        }
    }
    harness_server_core::harness_home()
        .map(|home| home.join("makefun").join(".auto"))
        .unwrap_or_else(|_| repo.parent().unwrap_or(repo).join(".auto"))
}

pub fn repo_arg(args: &Value) -> Result<PathBuf, ToolsError> {
    let repo = args["repo"].as_str().filter(|s| !s.trim().is_empty());
    repo.map(PathBuf::from).ok_or_else(|| ToolsError::InvalidArgument("makefun_deliver: 'repo' is required".into()))
}

fn bad(msg: &str) -> ToolsError {
    ToolsError::InvalidArgument(format!("makefun_deliver: {msg}"))
}

struct StepOut {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
    cancelled: bool,
}

fn run_step(
    program: &str,
    args: &[String],
    cwd: &Path,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<StepOut> {
    let mut child = harness_process::command(program)
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        b
    });
    let (mut timed_out, mut was_cancelled) = (false, false);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if cancelled() {
            was_cancelled = true;
        } else if Instant::now() >= deadline {
            timed_out = true;
        }
        if timed_out || was_cancelled {
            harness_process::kill_process_tree(child.id());
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let stdout = String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&t_err.join().unwrap_or_default()).into_owned();
    Ok(StepOut { code: status.and_then(|s| s.code()), stdout, stderr, timed_out, cancelled: was_cancelled })
}

/// 临时目录守卫：Drop 时连同 secret 文件和 bundle 一起删除。
/// Temp dir guard: removed on drop, secret file and bundle included.
struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn unique_temp_dir() -> std::io::Result<TempDir> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("minar-makefun-deliver-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(TempDir(dir))
}

/// 一行一个值（kit 的 --redact-secret-file 格式）：去重，丢掉过短值，值内换行拆成多行。
/// One value per line (the kit's --redact-secret-file format).
pub fn assemble_secret_lines(keypair_text: Option<&str>, extra: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        for l in s.lines() {
            let l = l.trim();
            if l.len() >= 8 && !lines.iter().any(|x| x == l) {
                lines.push(l.to_owned());
            }
        }
    };
    if let Some(text) = keypair_text {
        match serde_json::from_str::<Value>(text) {
            Ok(v) => {
                push(&v.to_string());
                fn leaves(v: &Value, out: &mut Vec<String>) {
                    match v {
                        Value::String(s) => out.push(s.clone()),
                        Value::Array(a) => a.iter().for_each(|x| leaves(x, out)),
                        Value::Object(o) => o.values().for_each(|x| leaves(x, out)),
                        _ => {}
                    }
                }
                let mut strs = Vec::new();
                leaves(&v, &mut strs);
                strs.iter().for_each(|s| push(s));
            }
            Err(_) => push(text),
        }
    }
    extra.iter().for_each(|s| push(s));
    lines
}

fn write_secret_file(path: &Path, lines: &[String]) -> std::io::Result<()> {
    std::fs::write(path, lines.join("\n") + "\n")
}

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = harness_process::command("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("git failed to start: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

const DELIVERY_BRANCH: &str = "makefun/delivery";
const BEACON_FILE: &str = ".makefun/freshness.json";

fn git_env(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
    let mut c = harness_process::command("git");
    c.arg("-C").arg(repo).args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.output().map_err(|e| format!("git failed to start: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// 返回 rev 历史里的根提交，如果它是 beacon 根（树里只有 .makefun/freshness.json）。
/// The root commit of rev's history if it is a beacon root (tree holds only .makefun/freshness.json).
fn beacon_root_of(repo: &Path, rev: &str) -> Option<String> {
    let roots = git(repo, &["rev-list", "--max-parents=0", rev]).ok()?;
    roots
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .find(|root| {
            git(repo, &["ls-tree", "-r", "--name-only", root])
                .is_ok_and(|t| t.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>() == [BEACON_FILE])
        })
        .map(str::to_owned)
}

/// 保证交付的提交建在 beacon 根上；没有就用 kit 的 init 造一个，把 HEAD 历史按树原样重放到 makefun/delivery 分支（只加 .makefun/freshness.json）。
/// 全程只用底层命令和临时索引文件，不碰当前分支、索引和工作区。返回 (交付提交, 日志说明)。
fn ensure_beacon_delivery(
    repo: &Path,
    head: &str,
    kit_cli: &Path,
    slug: &str,
    cfg: &DeliverConfig,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<(String, String), String> {
    if beacon_root_of(repo, head).is_some() {
        return Ok((head.to_owned(), "HEAD history already has a beacon root; delivering HEAD".to_owned()));
    }
    let branch_ref = format!("refs/heads/{DELIVERY_BRANCH}");
    let existing = git(repo, &["rev-parse", "--verify", "-q", &branch_ref]).ok().map(|s| s.trim().to_owned());
    let reused = existing.as_deref().and_then(|b| beacon_root_of(repo, b));
    let (beacon, created) = match reused {
        Some(b) => (b, false),
        None => {
            let tmp = unique_temp_dir().map_err(|e| format!("无法创建临时目录：{e}"))?;
            git(&tmp.0, &["init", "-q", "-b", "main"])?;
            let argv: Vec<String> = vec![
                kit_cli.to_string_lossy().into_owned(),
                "init".into(),
                "--competition".into(),
                slug.to_owned(),
                "--license".into(),
                "MIT".into(),
                "--keypair".into(),
                cfg.keypair.to_string_lossy().into_owned(),
            ];
            let out =
                run_step(&cfg.node, &argv, &tmp.0, deadline, cancelled).map_err(|e| format!("无法启动 node：{e}"))?;
            if out.timed_out {
                return Err(format!("init 超时（合计上限 {} 秒），已终止", cfg.timeout.as_secs()));
            }
            if out.cancelled {
                return Err("init 被取消，已终止".to_owned());
            }
            if out.code != Some(0) {
                return Err(format!("kit init 失败：{}{}", out.stdout.trim(), out.stderr.trim()));
            }
            // init 先提交 beacon 根，再在其上提交 LICENSE：只取第一个根提交当 beacon，LICENSE 提交丢弃（作品历史自带 LICENSE）。
            git(repo, &["fetch", "-q", &tmp.0.to_string_lossy(), "HEAD"])?;
            let sha =
                git(&tmp.0, &["rev-list", "--max-parents=0", "HEAD"])?.lines().next().unwrap_or("").trim().to_owned();
            if beacon_root_of(repo, &sha).as_deref() != Some(sha.as_str()) {
                return Err("kit init 产生的提交不是 beacon 根".to_owned());
            }
            (sha, true)
        }
    };
    let beacon_blob = git(repo, &["rev-parse", &format!("{beacon}:{BEACON_FILE}")])?.trim().to_owned();
    let beacon_time: i64 = git(repo, &["log", "-1", "--format=%ct", &beacon])?.trim().parse().unwrap_or(0);
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let commit_time = format!("{} +0000", now.max(beacon_time + 1));
    let prefix = &beacon[..beacon.len().min(12)];
    let map_ref = |orig: &str| format!("refs/makefun/map/{prefix}/{orig}");
    let index_tmp = unique_temp_dir().map_err(|e| format!("无法创建临时目录：{e}"))?;
    let index_file = index_tmp.0.join("index");
    let index_s = index_file.to_string_lossy().into_owned();
    let order = git(repo, &["rev-list", "--reverse", "--topo-order", head])?;
    let mut mapped = 0usize;
    let mut made = 0usize;
    for orig in order.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if git(repo, &["rev-parse", "--verify", "-q", &map_ref(orig)]).is_ok() {
            mapped += 1;
            continue;
        }
        let meta = git(repo, &["log", "-1", "--format=%P%n%an%n%ae%n%aI%n%cn%n%ce", orig])?;
        let mut ml = meta.lines();
        let parents: Vec<String> = ml.next().unwrap_or("").split_whitespace().map(str::to_owned).collect();
        let (an, ae, ad, cn, ce) = (
            ml.next().unwrap_or(""),
            ml.next().unwrap_or(""),
            ml.next().unwrap_or(""),
            ml.next().unwrap_or(""),
            ml.next().unwrap_or(""),
        );
        let msg = git(repo, &["log", "-1", "--format=%B", orig])?;
        let envs = [("GIT_INDEX_FILE", index_s.as_str())];
        git_env(repo, &["read-tree", orig], &envs)?;
        git_env(
            repo,
            &["update-index", "--add", "--cacheinfo", &format!("100644,{beacon_blob},{BEACON_FILE}")],
            &envs,
        )?;
        let tree = git_env(repo, &["write-tree"], &envs)?.trim().to_owned();
        let mut args: Vec<String> = vec!["commit-tree".into(), tree];
        if parents.is_empty() {
            args.extend(["-p".into(), beacon.clone()]);
        }
        for p in &parents {
            let np = git(repo, &["rev-parse", &map_ref(p)])?.trim().to_owned();
            args.extend(["-p".into(), np]);
        }
        args.extend(["-m".into(), msg.trim_end().to_owned()]);
        let argr: Vec<&str> = args.iter().map(String::as_str).collect();
        let new = git_env(
            repo,
            &argr,
            &[
                ("GIT_AUTHOR_NAME", an),
                ("GIT_AUTHOR_EMAIL", ae),
                ("GIT_AUTHOR_DATE", ad),
                ("GIT_COMMITTER_NAME", cn),
                ("GIT_COMMITTER_EMAIL", ce),
                ("GIT_COMMITTER_DATE", &commit_time),
            ],
        )?
        .trim()
        .to_owned();
        git(repo, &["update-ref", &map_ref(orig), &new])?;
        made += 1;
    }
    let tip = git(repo, &["rev-parse", &map_ref(head)])?.trim().to_owned();
    git(repo, &["update-ref", &branch_ref, &tip])?;
    let note = format!(
        "beacon root {} {} ({}); replayed {made} new commit(s), {mapped} already mapped; delivered {tip} on {DELIVERY_BRANCH} (HEAD was {head})",
        beacon,
        if created { "created" } else { "reused" },
        BEACON_FILE
    );
    Ok((tip, note))
}

fn discover_kit(repo: &Path) -> Option<PathBuf> {
    for dir in repo.ancestors().skip(1).take(3) {
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        names.sort();
        for p in names {
            let is_kit = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("-kit") || n == "kit");
            if is_kit && p.join("cli/makefun.mjs").is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn is_strict(kit: &Path) -> bool {
    std::fs::read_to_string(kit.join("competition.yaml")).is_ok_and(|text| {
        text.lines().any(|l| {
            let l = l.trim();
            l.strip_prefix("strict_transcripts:")
                .is_some_and(|v| v.split('#').next().unwrap_or("").trim().eq_ignore_ascii_case("true"))
        })
    })
}

fn parse_json(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        return Some(v);
    }
    let (a, b) = (text.find('{')?, text.rfind('}')?);
    serde_json::from_str(text.get(a..=b)?).ok()
}

/// 会话记录类检查项：模型不能看到修复说明。
/// Transcript-class checks: their fix text never reaches the model.
pub fn is_session_check(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    id.starts_with("thinking_")
        || id.starts_with("transcripts_")
        || ["session", "transcript", "recording"].iter().any(|w| id.contains(w))
}

pub struct Classified {
    pub work: Vec<Value>,
    pub session_failed: bool,
}

/// 从 thinking_reproduces 的失败原因里安全提取“入口文件”相对路径（严格字符白名单，不透传原始文本）。
fn extract_entrypoint_path<'a>(reason: &'a str, suffix: &str) -> Option<&'a str> {
    let prefix = "the entrypoint ";
    let mut rest = reason;
    while let Some(i) = rest.find(prefix) {
        let after = &rest[i + prefix.len()..];
        if let Some(j) = after.find(suffix) {
            let path = after[..j].trim();
            let safe = !path.is_empty()
                && path.len() <= 200
                && !path.contains("..")
                && path.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'));
            if safe {
                return Some(path);
            }
        }
        rest = after;
    }
    None
}

/// thinking_reproduces 既检查整体会话原创占比，也检查作品入口文件是否修改过 starter。
/// 若失败原因包含明确的作品入口问题，构造一条受控的作品侧修复项返回模型（绝不透传 kit 原始 fix/reason）；
/// 返回 (work_item, also_session_failed)：仅当同时存在整体原创率不足或未写入超标时才置 session_failed。
fn classify_reproduces_work_issue(reason: &str) -> Option<(Value, bool)> {
    let also_session = reason.contains(", under the ") || reason.contains(", over the ");
    if let Some(path) = extract_entrypoint_path(reason, " is not counted (kit)")
        .or_else(|| extract_entrypoint_path(reason, " is identical to"))
        .or_else(|| extract_entrypoint_path(reason, " has no authored line (0 counted"))
    {
        return Some((
            json!({
                "check": "entrypoint_authored",
                "fix": format!(
                    "仓库入口文件 `{path}` 仍与 starter 模板一致，尚未包含你编写的代码行。请直接修改并 git commit `{path}`（写入属于本作品的入口逻辑，不要原样保留 starter），然后重新调用 h.makefun_deliver。"
                ),
            }),
            also_session,
        ));
    }
    if let Some(path) = extract_entrypoint_path(reason, " has no authored line (") {
        return Some((
            json!({
                "check": "entrypoint_authored",
                "fix": format!(
                    "仓库入口文件 `{path}` 缺少由你直接编辑写入的代码行（可能由脚本生成或复制覆盖）。请亲自编辑修改并 git commit `{path}`，然后重新调用 h.makefun_deliver。"
                ),
            }),
            also_session,
        ));
    }
    if reason.contains("the snapshot has no entrypoint (") {
        return Some((
            json!({
                "check": "entrypoint_missing",
                "fix": "仓库根目录缺少比赛要求的入口文件。请创建并 git commit 入口文件，然后重新调用 h.makefun_deliver。",
            }),
            also_session,
        ));
    }
    if reason.contains("the snapshot has no counted line") {
        return Some((
            json!({
                "check": "entrypoint_authored",
                "fix": "仓库中没有可统计的作品源码行。请确认作品代码已 git commit 到仓库，然后重新调用 h.makefun_deliver。",
            }),
            also_session,
        ));
    }
    None
}

/// 失败原因里点名的、放在第三方目录下却不是压缩版的库文件及其未写入行数。
/// 只取安全路径；其余原文一概不透传。
fn unminified_vendor_files(reason: &str) -> Vec<(&str, u64)> {
    let Some(i) = reason.find("most in ") else { return Vec::new() };
    let mut found = Vec::new();
    for item in reason[i + "most in ".len()..].split(", ").flat_map(|s| s.split(" and ")) {
        let Some((path, tail)) = item.trim().split_once(" (") else { continue };
        let Some(lines) = tail.split_once(" absent").and_then(|(n, _)| n.parse::<u64>().ok()) else { continue };
        let lower = path.to_ascii_lowercase();
        let (dirs, name) = lower.rsplit_once('/').unwrap_or(("", &lower));
        let vendored = dirs.split('/').any(|d| matches!(d, "vendor" | "node_modules" | "bower_components"));
        let script = [".js", ".mjs", ".cjs", ".css"].iter().any(|e| name.ends_with(e));
        let minified = [".min.js", ".min.mjs", ".min.cjs", ".min.css"].iter().any(|e| name.ends_with(e));
        let safe = path.len() <= 200
            && !path.contains("..")
            && path.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b'@'));
        if vendored && script && !minified && safe {
            found.push((path, lines));
        }
    }
    found
}

/// 去掉这些库文件的行数后，原创占比和未写入占比是否都达标。解析不出数字时按不达标处理。
fn share_passes_without(reason: &str, vendor_lines: u64) -> bool {
    let percent = |prefix: &str| -> Option<f64> { reason.split_once(prefix)?.1.split_once('%')?.0.parse().ok() };
    let share_ok = || -> Option<bool> {
        let Some(required) = percent(", under the ") else { return Some(true) };
        let (authored, rest) = reason.split_once("accounts for ")?.1.split_once(" of ")?;
        let total: u64 = rest.split(' ').next()?.parse().ok()?;
        let left = total.checked_sub(vendor_lines).filter(|n| *n > 0)?;
        Some(authored.parse::<f64>().ok()? * 100.0 >= required * left as f64)
    };
    let unwritten_ok = || -> Option<bool> {
        let Some(allowed) = percent(", over the ") else { return Some(true) };
        let (head, _) = reason.split_once(" counted lines of text files are unwritten")?;
        let total: u64 = head.rsplit(' ').next()?.parse().ok()?;
        let unwritten: u64 = head.rsplit(' ').nth(2)?.parse().ok()?;
        let left = total.checked_sub(vendor_lines).filter(|n| *n > 0)?;
        Some(unwritten.checked_sub(vendor_lines)? as f64 * 100.0 <= allowed * left as f64)
    };
    share_ok() == Some(true) && unwritten_ok() == Some(true)
}

/// 未压缩的第三方库会被计入行数。返回 (修复项, 换成压缩版后占比是否仍不达标)。
fn vendored_library_issue(reason: &str) -> Option<(Value, bool)> {
    let files = unminified_vendor_files(reason);
    if files.is_empty() {
        return None;
    }
    let names = files.iter().map(|(p, _)| format!("`{p}`")).collect::<Vec<_>>().join("、");
    let lines = files.iter().map(|(_, n)| n).sum();
    Some((
        json!({
            "check": "vendored_library_not_minified",
            "fix": format!(
                "第三方库 {names} 是未压缩源码，比赛会把它的 {lines} 行计入作品行数，拉低你编写的代码占比。请换成该库官方发布的压缩文件（*.min.js，内容不要改动）；当前版本没有官方压缩文件时，换用仍提供压缩文件的最近版本（例如 three.js 从 0.186 起不再提供，可用 0.185.1）。然后更新引用路径、删除未压缩文件，确认作品运行正常后 git commit，再重新调用 h.makefun_deliver。不要自行压缩或改名你自己写的代码。"
            ),
        }),
        !share_passes_without(reason, lines),
    ))
}

pub fn classify_checks(report: &Value) -> Classified {
    let mut work = Vec::new();
    let mut session_failed = false;
    for c in report["checks"].as_array().into_iter().flatten() {
        if c["status"] != "fail" {
            continue;
        }
        let id = c["check"].as_str().unwrap_or("unknown");
        if id.eq_ignore_ascii_case("thinking_reproduces") {
            let reason = c["reason"].as_str().unwrap_or("");
            let entry = classify_reproduces_work_issue(reason);
            let vendor = vendored_library_issue(reason);
            if entry.is_some() || vendor.is_some() {
                // 库行数能解释占比不足时，这是作品侧可修的问题，不算会话记录失败。
                session_failed |= match (&entry, &vendor) {
                    (_, Some((_, still_short))) => *still_short,
                    (Some((_, also_session)), None) => *also_session,
                    (None, None) => false,
                };
                work.extend(entry.into_iter().chain(vendor).map(|(item, _)| item));
                continue;
            }
        }
        if is_session_check(id) {
            session_failed = true;
            continue;
        }
        let fix = c["fix"].as_str().or_else(|| c["reason"].as_str()).unwrap_or("");
        let fix: String = fix.chars().take(MAX_FIX_CHARS).collect();
        work.push(json!({ "check": id, "fix": fix }));
    }
    Classified { work, session_failed }
}

fn find_id(v: &Value) -> Option<String> {
    let keys = ["submission_id", "entry_id", "id"];
    let get = |o: &Value| keys.iter().find_map(|k| o[k].as_str().map(str::to_owned));
    if let Some(id) = get(v) {
        return Some(id);
    }
    v.as_object()?.values().filter(|x| x.is_object()).find_map(get)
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
mod tests {
    use super::*;

    #[test]
    fn session_thinking_level_is_declared_as_effort_unless_placeholder() {
        for level in ["persistent", "max", "high", "none", "minimal"] {
            assert!(effort_declarable(level), "{level}");
        }
        for level in ["", "auto", "default", "unknown", "custom", "null", "n/a"] {
            assert!(!effort_declarable(level), "{level}");
        }
    }

    /// 最小的合法 Claude jsonl：一条用户输入加一条 assistant 消息。
    const VALID_JSONL: &str = concat!(
        r#"{"type":"user","uuid":"u","sessionId":"s","timestamp":"2026-12-15T05:00:01.000Z","message":{"role":"user","content":"hi"}}"#,
        "\n",
        r#"{"type":"assistant","uuid":"a","sessionId":"s","timestamp":"2026-12-15T05:00:02.000Z","message":{"id":"m","model":"claude-x","usage":{"input_tokens":1,"output_tokens":1},"content":[{"type":"text","text":"ok"}]}}"#,
        "\n",
    );

    const FAKE_CLI: &str = r#"
import fs from 'node:fs';
import path from 'node:path';
const a = process.argv.slice(2);
const kit = path.resolve(path.dirname(process.argv[1]), '..');
const cfg = JSON.parse(fs.readFileSync(path.join(kit, 'fake.json'), 'utf8'));
const arg = (n) => { const i = a.indexOf(n); return i < 0 ? null : a[i + 1]; };
fs.appendFileSync(path.join(kit, 'calls.log'), a.join(' ') + '\n');
if (a[0] === 'init') {
  const { execFileSync } = await import('node:child_process');
  fs.mkdirSync('.makefun');
  fs.writeFileSync('.makefun/freshness.json', '{"beacon":true}\n');
  execFileSync('git', ['add', '-A']);
  execFileSync('git', ['-c', 'user.name=kit', '-c', 'user.email=k@k', '-c', 'commit.gpgsign=false', 'commit', '-q', '-m', 'beacon']);
} else if (a[0] === 'bundle') {
  if (cfg.hang) { await new Promise((r) => setTimeout(r, 30000)); }
  const sf = arg('--redact-secret-file');
  fs.writeFileSync(path.join(kit, 'seen-secrets.txt'), fs.readFileSync(sf));
  fs.writeFileSync(path.join(kit, 'seen-path.txt'), sf);
  fs.writeFileSync(arg('--out'), 'B');
  console.log('bundled SECRET-TRANSCRIPT-TEXT');
} else if (a[0] === 'check') {
  console.log(JSON.stringify(cfg.check));
  process.exit(cfg.check.ok ? 0 : 1);
} else if (a[0] === 'submit') {
  console.log(JSON.stringify({ submission_id: 'sub-123' }));
}
"#;

    struct Fx {
        _tmp: tempfile::TempDir,
        repo: PathBuf,
        kit: PathBuf,
        cfg: DeliverConfig,
    }

    fn sh(dir: &Path, args: &[&str]) {
        let out = harness_process::command("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn fixture(check: Value, extra: impl FnOnce(&Path)) -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let repo = root.join("work/repo");
        let kit = root.join("work/demo-kit");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(kit.join("cli")).unwrap();
        std::fs::write(kit.join("cli/makefun.mjs"), FAKE_CLI).unwrap();
        std::fs::write(kit.join("fake.json"), json!({ "check": check, "hang": false }).to_string()).unwrap();
        std::fs::create_dir_all(root.join("auto")).unwrap();
        std::fs::write(root.join("auto/makefun-keypair.json"), "[11,22,33,44,55,66,77,88,99]").unwrap();
        std::fs::write(repo.join("main.ts"), "console.log(1)\n").unwrap();
        sh(&repo, &["init", "-q"]);
        sh(&repo, &["add", "-A"]);
        sh(
            &repo,
            &["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"],
        );
        extra(&kit);
        let cfg = DeliverConfig {
            sessions: None,
            keypair: root.join("auto/makefun-keypair.json"),
            log_dir: root.join("auto/deliver-logs"),
            secrets: vec!["sk-provider-secret-value".to_owned()],
            timeout: Duration::from_secs(60),
            node: "node".to_owned(),
        };
        Fx { _tmp: tmp, repo, kit, cfg }
    }

    fn call(fx: &Fx, mode: &str) -> Value {
        let args = json!({ "competition": "demo-comp", "repo": fx.repo, "mode": mode, "title": "T" });
        deliver(&args, &fx.cfg, &|| false).unwrap()
    }

    fn ok_report() -> Value {
        json!({ "ok": true, "checks": [{ "check": "entrypoint", "status": "pass" }] })
    }

    fn mixed_report() -> Value {
        json!({ "ok": false, "checks": [
            { "check": "screenshot_caps", "status": "fail", "reason": "r", "fix": "Add a fourth screenshot under screenshots/." },
            { "check": "thinking_policy", "status": "fail", "reason": "r", "fix": "SESSION-FIX-TEXT rebuild thinking" },
            { "check": "transcripts_present", "status": "fail", "reason": "r", "fix": "SESSION-FIX-TEXT bundle again" },
            { "check": "license_osi", "status": "pass", "fix": null }
        ]})
    }

    #[test]
    fn explicit_sessions_are_passed_with_no_discover_and_counted() {
        let mut fx = fixture(ok_report(), |_| {});
        fx.cfg.sessions = Some(SessionPlan {
            atif: vec![("minar-x.claude.atif.json".into(), "{}".into()), ("minar-y.atif.json".into(), "{}".into())],
            skipped: vec!["c: 非 Claude 通道，未包含".into()],
            effort: Some("high".into()),
            family_notes: vec!["家族 x：测试".into()],
            mcp_server: Some("harness=stdio:node /x/harness-tools.mjs".into()),
        });
        let v = call(&fx, "check");
        assert_eq!(v["ok"], true);
        assert_eq!(v["sessions_included"], 2);
        assert_eq!(v["sessions_skipped"], 1);
        let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
        let bundle = calls.lines().find(|l| l.starts_with("bundle ")).unwrap();
        assert!(
            bundle.contains("--no-discover")
                && bundle.contains("--session")
                && bundle.contains("--effort high")
                && bundle.contains("minar-x.claude.atif.json")
                && bundle.contains("minar-y.atif.json")
                && !bundle.contains(".jsonl")
                && bundle.contains("--mcp harness=stdio:node /x/harness-tools.mjs")
        );
        // 导出文件在临时目录，用完删除，且不进日志。
        let log0 = std::fs::read_to_string(v["log"].as_str().unwrap()).unwrap();
        assert!(!log0.contains("\"{}\""));
        let log = std::fs::read_to_string(v["log"].as_str().unwrap()).unwrap();
        assert!(log.contains("未包含"));
        // 没有任何会话文件：不跑 bundle，按会话类失败处理。
        fx.cfg.sessions = Some(SessionPlan::default());
        let v = call(&fx, "check");
        assert_eq!(v["session_notice"], SESSION_MSG);
    }

    #[test]
    fn makefun_system_step_omits_missing_prompt_gap() {
        let mut fx = fixture(ok_report(), |_| {});
        let prompt =
            json!({"steps":[{"step_id":1,"source":"system","message":"real prompt","extra":{"system_prompt":true}}]});
        fx.cfg.sessions =
            Some(SessionPlan { atif: vec![("minar-s.atif.json".into(), prompt.to_string())], ..Default::default() });
        assert_eq!(call(&fx, "check")["ok"], true);
        let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
        assert!(!calls.lines().find(|l| l.starts_with("bundle ")).unwrap().contains("--gap system-prompt="));
        fx.cfg.sessions = Some(SessionPlan {
            atif: vec![("minar-s.atif.json".into(), json!({"steps":[]}).to_string())],
            ..Default::default()
        });
        assert_eq!(call(&fx, "check")["ok"], true);
        let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
        assert!(calls.lines().rev().find(|l| l.starts_with("bundle ")).unwrap().contains("--gap system-prompt="));
    }

    #[test]
    fn family_and_claude_uuid_lookup() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE session(id TEXT, parent_session_id TEXT, current_thinking TEXT);
             CREATE TABLE meta(key TEXT PRIMARY KEY, value_json TEXT);
             INSERT INTO session VALUES('root',NULL,'high'),('kid',  'root','low'),('grand','kid','low'),('other',NULL,'low'),('codex-kid','root','low');
             INSERT INTO meta VALUES('provider_resume:claude-bridge:root','{\"native_ref\":\"aaaa-1111\"}'),
               ('provider_resume:claude-bridge:kid','{\"native_ref\":\"bbbb-2222\"}'),
               ('provider_resume:claude-bridge:grand','{\"native_ref\":\"cccc-3333\"}'),
               ('provider_resume:claude-bridge:other','{\"native_ref\":\"dddd-4444\"}');",
        )
        .unwrap();
        let mut fam = family_ids(&db, "grand").unwrap();
        fam.sort();
        assert_eq!(fam, vec!["codex-kid", "grand", "kid", "root"]);
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("projects/p1");
        std::fs::create_dir_all(&proj).unwrap();
        for u in ["aaaa-1111", "cccc-3333"] {
            std::fs::write(proj.join(format!("{u}.jsonl")), VALID_JSONL).unwrap();
        }
        let plan = plan_sessions(&db, dir.path(), "root", Some(dir.path()), None);
        assert_eq!(plan.atif.len(), 2);
        assert_eq!(plan.skipped.len(), 2); // kid 文件缺失 + codex-kid 非 Claude
        assert_eq!(plan.effort.as_deref(), Some("high"));
        assert!(plan.skipped.iter().any(|s| s.contains("codex-kid") && s.contains("未包含")));
    }

    #[test]
    fn author_families_are_included_and_other_dirs_are_not() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE session(id TEXT, parent_session_id TEXT, current_thinking TEXT);
             CREATE TABLE meta(key TEXT PRIMARY KEY, value_json TEXT);
             CREATE TABLE event(gseq INTEGER PRIMARY KEY AUTOINCREMENT, stream_id TEXT, type TEXT, payload_json TEXT);
             INSERT INTO session VALUES('a',NULL,'high'),('a1','a','low'),('b',NULL,'high'),('c',NULL,'low'),('c1','c','low');
             INSERT INTO meta VALUES('provider_resume:claude-bridge:a','{\"native_ref\":\"aaaa-1\"}'),
               ('provider_resume:claude-bridge:a1','{\"native_ref\":\"aaaa-2\"}'),
               ('provider_resume:claude-bridge:b','{\"native_ref\":\"bbbb-1\"}'),
               ('provider_resume:claude-bridge:c','{\"native_ref\":\"cccc-1\"}'),
               ('provider_resume:claude-bridge:c1','{\"native_ref\":\"cccc-2\"}');
             INSERT INTO event(stream_id,type,payload_json) VALUES
               ('a1','file.change','{\"phase\":\"applied\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\"Comp/REPO/game/x.js\"}'),
               ('a1','file.change','{\"phase\":\"applied\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\"Comp\\\\repo\\\\game\\\\y.js\"}'),
               ('a1','file.change','{\"phase\":\"prepared\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\"Comp/repo/game/z.js\"}'),
               ('b','file.change','{\"phase\":\"applied\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\"Comp/repo/main.ts\"}'),
               ('c1','file.change','{\"phase\":\"applied\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\"Comp/repo-other/q.js\"}'),
               ('c','file.change','{\"phase\":\"applied\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\".tmp/scratch.js\"}');",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("projects/p");
        std::fs::create_dir_all(&proj).unwrap();
        for u in ["aaaa-1", "aaaa-2", "bbbb-1", "cccc-1", "cccc-2"] {
            std::fs::write(proj.join(format!("{u}.jsonl")), VALID_JSONL).unwrap();
        }
        let repo = Path::new("d:/make.fun/w/comp/repo");
        let authors = repo_authors(&db, repo).unwrap();
        assert_eq!(authors, vec![("a1".to_owned(), 2), ("b".to_owned(), 1)]);
        let plan = plan_sessions(&db, dir.path(), "b", Some(dir.path()), Some(repo));
        let names: Vec<String> = plan.atif.iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(names.len(), 3, "{names:?}");
        for n in ["minar-a.claude.atif.json", "minar-a1.claude.atif.json", "minar-b.claude.atif.json"] {
            assert!(names.contains(&n.to_owned()), "{n} missing");
        }
        assert!(!names.iter().any(|n| n.starts_with("minar-c")));
        assert!(plan.family_notes.iter().any(|n| n.contains("a1") && n.contains("2 个仓库文件")));
        assert!(plan.family_notes.iter().any(|n| n.contains("b 写过 1 个仓库文件")));
        // 不给 repo 时只带调用者自己的家族。
        let solo = plan_sessions(&db, dir.path(), "b", Some(dir.path()), None);
        assert_eq!(solo.atif.len(), 1);
    }

    #[test]
    fn every_claude_window_of_a_session_is_exported_once() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            r#"CREATE TABLE session(id TEXT, parent_session_id TEXT, current_thinking TEXT);
             CREATE TABLE meta(key TEXT PRIMARY KEY, value_json TEXT);
             CREATE TABLE run(id TEXT, session_id TEXT, backend_id TEXT, started_at_ms INTEGER, ended_at_ms INTEGER);
             CREATE TABLE event(gseq INTEGER PRIMARY KEY AUTOINCREMENT, stream_id TEXT, seq INTEGER, type TEXT, run_id TEXT, payload_json TEXT);
             INSERT INTO session VALUES('s',NULL,'high'),('t',NULL,'high');
             INSERT INTO run VALUES('r1','s','claude-bridge',1,2);
             INSERT INTO meta VALUES('provider_resume:claude-bridge:s','{"native_ref":"cccc-3"}');
             INSERT INTO event(stream_id,seq,type,run_id,payload_json) VALUES
               ('s',1,'checkpoint.sealed','r1','{"backend_checkpoint_ref":"line-0"}'),
               ('s',2,'context.bridge_ledger','r1','{"native":"aaaa-1"}'),
               ('s',3,'context.bridge_handoff','r1','{"old_native_session":"bbbb-2","new_native_session":"cccc-3"}'),
               ('t',1,'context.bridge_ledger','r9','{"native":"dddd-4"}');"#,
        )
        .unwrap();
        assert_eq!(claude_uuids(&db, "s"), vec!["aaaa-1", "bbbb-2", "cccc-3"]);
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("projects/p");
        std::fs::create_dir_all(&proj).unwrap();
        let turn = |n: &str, min: u32| {
            VALID_JSONL
                .replace(r#""uuid":"a""#, &format!(r#""uuid":"line-{n}""#))
                .replace(r#""id":"m""#, &format!(r#""id":"m{n}""#))
                .replace("T05:00", &format!("T05:{min:02}"))
        };
        std::fs::write(proj.join("eeee-0.jsonl"), turn("0", 0)).unwrap(); // 只有封存锚点记录过它
        std::fs::write(proj.join("aaaa-1.jsonl"), turn("1", 1)).unwrap();
        std::fs::write(proj.join("bbbb-2.jsonl"), turn("2", 2)).unwrap();
        std::fs::write(proj.join("cccc-3.jsonl"), turn("2", 2) + &turn("3", 3)).unwrap(); // 分叉：抄了上一窗口的历史
        std::fs::write(proj.join("dddd-4.jsonl"), turn("4", 4).replace("hi", "quotes line-0")).unwrap(); // 别的会话，正文提到锚点
        let plan = plan_sessions(&db, dir.path(), "s", Some(dir.path()), None);
        let ids: Vec<Vec<String>> = plan
            .atif
            .iter()
            .map(|(_, d)| {
                let v: Value = serde_json::from_str(d).unwrap();
                v["steps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|s| s["source"] == "agent")
                    .map(|s| s["extra"]["message_id"].as_str().unwrap().to_owned())
                    .collect()
            })
            .collect();
        assert_eq!(ids, vec![vec!["m0"], vec!["m1"], vec!["m2"], vec!["m3"]]);
        let names: std::collections::HashSet<&String> = plan.atif.iter().map(|(n, _)| n).collect();
        assert_eq!(names.len(), 4);
        assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
        // 旧窗口的文件丢了要如实记下，不静默漏掉。
        std::fs::remove_file(proj.join("aaaa-1.jsonl")).unwrap();
        let plan = plan_sessions(&db, dir.path(), "s", Some(dir.path()), None);
        assert_eq!(plan.atif.len(), 3);
        assert!(plan.skipped.iter().any(|s| s.contains("aaaa-1")));
    }

    #[test]
    fn instruction_args_follow_what_the_workspace_really_holds() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(instruction_args(dir.path()), vec!["--instructions", "none"]);
        std::fs::write(dir.path().join("CLAUDE.md"), "x").unwrap();
        let a = instruction_args(dir.path());
        assert_eq!(a[0], "--context");
        assert!(a[1].ends_with("CLAUDE.md"));
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(other.path().join(".claude")).unwrap();
        assert!(instruction_args(other.path()).is_empty());
    }

    #[test]
    fn classify_separates_work_and_session_checks() {
        let c = classify_checks(&mixed_report());
        assert!(c.session_failed);
        assert_eq!(c.work.len(), 1);
        assert_eq!(c.work[0]["check"], "screenshot_caps");
        assert!(c.work[0]["fix"].as_str().unwrap().contains("fourth screenshot"));
        for id in ["thinking_x", "transcripts_present", "session_ids", "recording_missing", "bad_transcript_form"] {
            assert!(is_session_check(id), "{id}");
        }
        for id in ["play_link", "entry_size", "offline", "dossier_size"] {
            assert!(!is_session_check(id), "{id}");
        }
    }

    #[test]
    fn classify_surfaces_kit_starter_entrypoint_as_work_check_without_leaking_raw_fix() {
        let report = json!({
            "checks": [
                {
                    "check": "thinking_reproduces",
                    "status": "fail",
                    "reason": "the agent's own writing accounts for 5038 of 5051 counted lines (99.7%: 5038 authored, 0 copied, 6 pasted, 0 read, 7 absent; left out: 1 kit starter file as handed out); 7 of 5051 counted lines of text files are unwritten (0.1%: 7 absent, 0 read in files an import command brought in), at most 20% allowed; the entrypoint main.ts is not counted (kit): it is the kit's starter main.ts as handed out, byte for byte, so your agent wrote no line of it",
                    "fix": "SECRET_KIT_INTERNAL_GUIDANCE_MUST_NOT_LEAK"
                }
            ]
        });
        let c = classify_checks(&report);
        assert!(!c.session_failed, "starter-only entrypoint issue should not trigger session_notice");
        assert_eq!(c.work.len(), 1);
        assert_eq!(c.work[0]["check"], "entrypoint_authored");
        let fix = c.work[0]["fix"].as_str().unwrap();
        assert!(fix.contains("main.ts"), "{fix}");
        assert!(!fix.contains("SECRET_KIT_INTERNAL_GUIDANCE_MUST_NOT_LEAK"), "raw kit fix must never leak");
    }

    #[test]
    fn classify_keeps_session_failed_when_reproduces_share_also_fails() {
        let report = json!({
            "checks": [
                {
                    "check": "thinking_reproduces",
                    "status": "fail",
                    "reason": "the agent's own writing accounts for 10 of 100 counted lines (10.0%: 10 authored), under the 50% required; the entrypoint main.ts is not counted (kit): it is the kit's starter main.ts",
                    "fix": "INTERNAL_SHARE_FIX"
                }
            ]
        });
        let c = classify_checks(&report);
        assert!(c.session_failed);
        assert_eq!(c.work.len(), 1);
        assert_eq!(c.work[0]["check"], "entrypoint_authored");
        assert!(!c.work[0]["fix"].as_str().unwrap().contains("INTERNAL_SHARE_FIX"));
    }

    #[test]
    fn classify_keeps_pure_share_failure_as_session_only() {
        let report = json!({
            "checks": [
                {
                    "check": "thinking_reproduces",
                    "status": "fail",
                    "reason": "the agent's own writing accounts for 10 of 100 counted lines (10.0%), under the 50% required",
                    "fix": "INTERNAL_ONLY"
                }
            ]
        });
        let c = classify_checks(&report);
        assert!(c.session_failed);
        assert!(c.work.is_empty());
    }

    #[test]
    fn classify_names_unminified_vendored_library() {
        let report = |reason: &str| json!({ "checks": [{ "check": "thinking_reproduces", "status": "fail", "reason": reason, "fix": "INTERNAL" }] });
        // 真实失败原因：three.js 源码把占比拉低到 11.8%。
        let real = "the agent's own writing accounts for 5464 of 46161 counted lines (11.8%: 5464 authored, 0 copied, 0 pasted, 1 read, 40696 absent; left out: 1086 kit starter lines and 1 kit starter file as handed out), under the 30% required; 40690 of 46155 counted lines of text files are unwritten (88.1%: 40690 absent, 0 read in files an import command brought in), over the 40% allowed (10 or more unwritten lines), most in game/vendor/three/three.core.js (30883 absent), game/vendor/three/three.module.js (9660 absent), game/fonts/LilitaOne-OFL.txt (74 absent) and game/fonts/BarlowCondensed-OFL.txt (73 absent)";
        let c = classify_checks(&report(real));
        assert!(!c.session_failed);
        assert_eq!(c.work.len(), 1);
        assert_eq!(c.work[0]["check"], "vendored_library_not_minified");
        let fix = c.work[0]["fix"].as_str().unwrap();
        assert!(
            fix.contains("game/vendor/three/three.core.js") && fix.contains("three.module.js") && fix.contains("40543"),
            "{fix}"
        );
        assert!(!fix.contains("LilitaOne") && !fix.contains("INTERNAL"), "{fix}");

        // 去掉库行数后仍不达标：两种提示都要给。
        let c = classify_checks(&report(&real.replace("accounts for 5464 of", "accounts for 546 of")));
        assert!(c.session_failed);
        assert_eq!(c.work.len(), 1);

        // 压缩版、自己的代码、不安全路径都不算未压缩的库。
        for path in ["game/vendor/three/three.core.min.js", "game/src/three.core.js", "game/vendor/../x.js"] {
            let c = classify_checks(&report(
                &real
                    .replace("game/vendor/three/three.core.js", path)
                    .replace("game/vendor/three/three.module.js", "game/a.js"),
            ));
            assert!(c.session_failed && c.work.is_empty(), "{path}");
        }
    }

    #[test]
    fn classify_surfaces_missing_entrypoint_and_rejects_unsafe_path() {
        let missing = json!({
            "checks": [{
                "check": "thinking_reproduces",
                "status": "fail",
                "reason": "the agent's own writing accounts for 100 of 100 counted lines (100.0%); the snapshot has no entrypoint (main.ts or main.js)",
                "fix": "INTERNAL_MISSING"
            }]
        });
        let c = classify_checks(&missing);
        assert!(!c.session_failed);
        assert_eq!(c.work.len(), 1);
        assert_eq!(c.work[0]["check"], "entrypoint_missing");

        let unsafe_path = json!({
            "checks": [{
                "check": "thinking_reproduces",
                "status": "fail",
                "reason": "the entrypoint ../secret.txt is not counted (kit): bad",
                "fix": "INTERNAL_UNSAFE"
            }]
        });
        let c2 = classify_checks(&unsafe_path);
        assert!(c2.session_failed);
        assert!(c2.work.is_empty());
    }

    #[test]
    fn secret_lines_cover_keypair_and_known_keys() {
        let lines = assemble_secret_lines(
            Some(r#"{"secret":"abcdefghijkl","pub":"short"}"#),
            &["sk-provider-secret-value".into(), "tiny".into(), "abcdefghijkl".into()],
        );
        assert!(lines.contains(&"abcdefghijkl".to_owned()));
        assert!(lines.contains(&"sk-provider-secret-value".to_owned()));
        assert!(lines.iter().any(|l| l.starts_with('{') && l.contains("secret")));
        assert!(!lines.iter().any(|l| l == "tiny" || l == "short"));
        assert_eq!(lines.iter().filter(|l| *l == "abcdefghijkl").count(), 1);
    }

    fn gitout(dir: &Path, args: &[&str]) -> String {
        let out = harness_process::command("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn commit_file(repo: &Path, name: &str, body: &str) {
        std::fs::write(repo.join(name), body).unwrap();
        sh(repo, &["add", "-A"]);
        sh(
            repo,
            &[
                "-c",
                "user.name=agent",
                "-c",
                "user.email=a@a",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                name,
            ],
        );
    }

    #[test]
    fn missing_beacon_root_is_built_on_delivery_branch_and_reused() {
        let fx = fixture(ok_report(), |_| {});
        commit_file(&fx.repo, "a.txt", "a\n");
        let head = gitout(&fx.repo, &["rev-parse", "HEAD"]);
        let branch = gitout(&fx.repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let v = call(&fx, "check");
        assert_eq!(v["ok"], true, "{v}");
        let d1 = v["commit"].as_str().unwrap().to_owned();
        assert_ne!(d1, head);
        // 当前分支、HEAD 不动；交付提交在 makefun/delivery 上，根是 beacon。
        assert_eq!(gitout(&fx.repo, &["rev-parse", "HEAD"]), head);
        assert_eq!(gitout(&fx.repo, &["rev-parse", "--abbrev-ref", "HEAD"]), branch);
        assert_eq!(gitout(&fx.repo, &["rev-parse", "makefun/delivery"]), d1);
        assert!(beacon_root_of(&fx.repo, &d1).is_some());
        // 除 freshness.json 外内容逐字节相同。
        let diff = gitout(&fx.repo, &["diff", "--name-status", &head, &d1]);
        assert_eq!(diff, "A\t.makefun/freshness.json");
        assert_eq!(gitout(&fx.repo, &["log", "-1", "--format=%an", &d1]), "agent");
        let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
        assert!(calls.contains(&format!("--commit {d1}")));
        assert!(std::fs::read_to_string(fx.cfg.log_dir.read_dir().unwrap().next().unwrap().unwrap().path())
            .unwrap()
            .contains("created"));
        let beacon1 = beacon_root_of(&fx.repo, &d1).unwrap();
        // 新提交：沿用同一个 beacon，只重放新提交。
        commit_file(&fx.repo, "b.txt", "b\n");
        let v = call(&fx, "check");
        let d2 = v["commit"].as_str().unwrap().to_owned();
        assert_eq!(beacon_root_of(&fx.repo, &d2).unwrap(), beacon1);
        assert_eq!(gitout(&fx.repo, &["rev-parse", &format!("{d2}~1")]), d1);
        assert_eq!(calls.matches("init ").count(), 1);
        let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
        assert_eq!(calls.lines().filter(|l| l.starts_with("init ")).count(), 1);
    }

    #[test]
    fn head_with_beacon_root_is_delivered_as_is() {
        let fx = fixture(ok_report(), |_| {});
        // 把 fixture 的普通根换成 beacon 根。
        sh(&fx.repo, &["checkout", "-q", "--orphan", "bc"]);
        sh(&fx.repo, &["rm", "-rfq", "."]);
        std::fs::create_dir_all(fx.repo.join(".makefun")).unwrap();
        std::fs::write(fx.repo.join(".makefun/freshness.json"), "{}\n").unwrap();
        sh(&fx.repo, &["add", "-A"]);
        sh(
            &fx.repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "beacon",
            ],
        );
        commit_file(&fx.repo, "a.txt", "a\n");
        let head = gitout(&fx.repo, &["rev-parse", "HEAD"]);
        let v = call(&fx, "check");
        assert_eq!(v["commit"], head);
        assert!(gitout(&fx.repo, &["branch", "--list", "makefun/delivery"]).is_empty());
    }

    /// 手动：MAKEFUN_REAL_REPO / MAKEFUN_REAL_KIT / MAKEFUN_REAL_SLUG / MAKEFUN_REAL_KEYPAIR 指向真实副本，只跑 beacon 构建器。
    #[test]
    #[ignore]
    fn real_beacon_build() {
        let e = |k: &str| std::env::var(k).unwrap();
        let repo = PathBuf::from(e("MAKEFUN_REAL_REPO"));
        let kit = PathBuf::from(e("MAKEFUN_REAL_KIT"));
        let cfg = DeliverConfig {
            sessions: None,
            keypair: PathBuf::from(e("MAKEFUN_REAL_KEYPAIR")),
            log_dir: std::env::temp_dir(),
            secrets: vec![],
            timeout: Duration::from_secs(120),
            node: "node".to_owned(),
        };
        let head = git(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        let r = ensure_beacon_delivery(
            &repo,
            &head,
            &kit.join("cli/makefun.mjs"),
            &e("MAKEFUN_REAL_SLUG"),
            &cfg,
            Instant::now() + cfg.timeout,
            &|| false,
        );
        println!("RESULT {r:?}");
        assert!(r.is_ok());
    }

    #[test]
    fn dirty_workspace_is_rejected_without_running_kit() {
        let fx = fixture(ok_report(), |_| {});
        std::fs::write(fx.repo.join("main.ts"), "changed\n").unwrap();
        let v = call(&fx, "check");
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("git commit"));
        assert!(!fx.kit.join("calls.log").exists());
    }

    #[test]
    fn check_mode_hides_session_fix_and_keeps_work_fix_and_cleans_secret_file() {
        let fx = fixture(mixed_report(), |_| {});
        let v = call(&fx, "check");
        let text = v.to_string();
        assert_eq!(v["ok"], false);
        assert_eq!(v["failed_checks"].as_array().unwrap().len(), 1);
        assert!(text.contains("fourth screenshot"));
        assert_eq!(v["session_notice"], SESSION_MSG);
        assert!(!text.contains("SESSION-FIX-TEXT") && !text.contains("SECRET-TRANSCRIPT-TEXT"));
        assert!(!text.contains("thinking_policy") && !text.contains("transcripts_present"));
        // 脱敏文件：内容齐全，用完删除。
        let seen = std::fs::read_to_string(fx.kit.join("seen-secrets.txt")).unwrap();
        assert!(seen.contains("sk-provider-secret-value") && seen.contains("[11,22,33,44,55,66,77,88,99]"));
        let secret_path = std::fs::read_to_string(fx.kit.join("seen-path.txt")).unwrap();
        assert!(!Path::new(secret_path.trim()).exists());
        // 完整输出在日志里，日志中密钥已打码。
        let log = std::fs::read_to_string(v["log"].as_str().unwrap()).unwrap();
        assert!(log.contains("SESSION-FIX-TEXT") && log.contains("SECRET-TRANSCRIPT-TEXT"));
        // check 模式不提交。
        let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
        assert!(calls.contains("bundle") && calls.contains("check") && !calls.contains("submit"));
    }

    #[test]
    fn submit_runs_only_after_passing_check() {
        let fx = fixture(mixed_report(), |_| {});
        let v = call(&fx, "submit");
        assert_eq!(v["ok"], false);
        assert!(!std::fs::read_to_string(fx.kit.join("calls.log")).unwrap().contains("submit "));

        let fx = fixture(ok_report(), |_| {});
        let v = call(&fx, "submit");
        assert_eq!(v["ok"], true);
        assert_eq!(v["submission_id"], "sub-123");
        assert_eq!(v["commit"].as_str().unwrap().len(), 40);
        let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
        let submit = calls.lines().find(|l| l.starts_with("submit ")).unwrap();
        for part in ["--competition demo-comp", "--source", "--commit", "--bundle", "--keypair", "--kit", "--title T"] {
            assert!(submit.contains(part), "{part} missing in {submit}");
        }
        assert!(!submit.contains("--redact-secret"), "submit with --bundle must not pass redaction flags: {submit}");
    }

    #[test]
    fn strict_competition_is_handed_to_a_human() {
        let fx = fixture(ok_report(), |kit| {
            std::fs::write(kit.join("competition.yaml"), "rules:\n  strict_transcripts: true\n").unwrap()
        });
        let v = call(&fx, "submit");
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"], STRICT_MSG);
        assert!(!fx.kit.join("calls.log").exists());
    }

    #[test]
    fn timeout_kills_the_subprocess_and_fails() {
        let mut fx = fixture(ok_report(), |_| {});
        std::fs::write(fx.kit.join("fake.json"), json!({ "check": ok_report(), "hang": true }).to_string()).unwrap();
        fx.cfg.timeout = Duration::from_secs(1);
        let started = Instant::now();
        let v = call(&fx, "check");
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("超时"));
    }
    /// 手动跑：对真实 kit 的 check --json 输出做分类，只打印 id:status 与分类。
    #[test]
    #[ignore]
    fn real_report_classification() {
        let Ok(p) = std::env::var("MAKEFUN_REAL_REPORT") else { return };
        let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        for c in v["checks"].as_array().unwrap() {
            println!("CHK {}:{}", c["check"].as_str().unwrap(), c["status"].as_str().unwrap());
        }
        let c = classify_checks(&v);
        println!(
            "CLS work={:?} session_failed={}",
            c.work.iter().map(|w| w["check"].as_str().unwrap().to_owned()).collect::<Vec<_>>(),
            c.session_failed
        );
    }

    /// 手动跑：MAKEFUN_REAL_REPO=<repo> cargo test real_kit_check -- --ignored --nocapture（只 check，绝不提交）。
    #[test]
    #[ignore]
    fn real_kit_check() {
        let Ok(repo) = std::env::var("MAKEFUN_REAL_REPO") else { return };
        let slug = std::env::var("MAKEFUN_REAL_SLUG").unwrap();
        // 测试进程没有注入构建版本；给出线上正在跑的那个提交，否则 kit 会拒绝 "unknown"。
        if let Ok(commit) = std::env::var("MAKEFUN_REAL_COMMIT") {
            harness_server_core::error::set_backend_build_commit(Box::leak(commit.into_boxed_str()));
        }
        let mut cfg = DeliverConfig::production(Path::new(&repo), Vec::new());
        if let Ok(db) = std::env::var("MAKEFUN_REAL_DB") {
            // 以真实 Minar 会话身份：MAKEFUN_REAL_DB=<harness sqlite>，MAKEFUN_REAL_SESSION=<session id>
            let conn = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            // The live server writes the same WAL database; wait instead of reading a busy error as None.
            conn.busy_timeout(Duration::from_secs(10)).unwrap();
            let sid = std::env::var("MAKEFUN_REAL_SESSION").unwrap();
            let dir = harness_providers::claude_bridge::resolve_claude_config_dir(None);
            let root = PathBuf::from(std::env::var("MAKEFUN_REAL_DATA").unwrap());
            let mut plan = plan_sessions(
                &conn,
                &root,
                &sid,
                dir.as_deref(),
                Some(Path::new(&std::env::var("MAKEFUN_REAL_PLAN_REPO").unwrap_or_else(|_| repo.clone()))),
            );
            for n in plan.family_notes.iter().chain(&plan.skipped) {
                println!("NOTE {n}");
            }
            plan.mcp_server = harness_providers::agy_bridge::default_mcp_server_script().map(|s| {
                let node_bin = harness_providers::claude_bridge::resolve_node_bin(None);
                let node = harness_process::path_for_node(&node_bin);
                format!(
                    "harness=stdio:{} {}",
                    node.to_string_lossy(),
                    harness_process::path_for_node(&s).to_string_lossy()
                )
            });
            println!("MCP {:?}", plan.mcp_server);
            println!(
                "PLAN jsonl={} atif={} skipped={} effort={:?}",
                0,
                plan.atif.len(),
                plan.skipped.len(),
                plan.effort
            );
            if let Ok(dump) = std::env::var("MAKEFUN_REAL_DUMP") {
                for (name, doc) in &plan.atif {
                    std::fs::write(Path::new(&dump).join(name), doc).unwrap();
                }
            }
            cfg.sessions = Some(plan);
        }
        let mut args = json!({ "competition": slug, "repo": repo, "mode": "check" });
        if let Ok(kit) = std::env::var("MAKEFUN_REAL_KIT") {
            args["kit"] = json!(kit);
        }
        let v = deliver(&args, &cfg, &|| false).unwrap();
        println!("RESULT {}", v);
        if let Some(log) = v["log"].as_str().and_then(|p| std::fs::read_to_string(p).ok()) {
            for l in log.lines().filter(|l| l.contains("the agent's own writing accounts for")) {
                println!("AUTHORED {}", l.trim());
            }
        }
    }
}
