//! The recorded sessions that belong to a delivery, and how they are declared to the kit.

use super::*;
use crate::makefun::{atif, claude};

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
pub(super) fn family_ids(db: &rusqlite::Connection, session_id: &str) -> rusqlite::Result<Vec<String>> {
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
pub(super) fn claude_uuid(db: &rusqlite::Connection, session_id: &str) -> Option<String> {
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
pub(super) fn claude_uuids(db: &rusqlite::Connection, session_id: &str) -> Vec<String> {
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
pub(super) fn locate_session_file(projects: &Path, uuid: &str) -> Option<PathBuf> {
    let name = format!("{uuid}.jsonl");
    std::fs::read_dir(projects).ok()?.flatten().map(|e| e.path().join(&name)).find(|p| p.is_file())
}

/// 规范化路径用于比较：统一分隔符、去掉尾部斜杠、忽略大小写。
pub(super) fn norm_path(p: &str) -> String {
    p.replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
}

/// 真实写过 repo 目录下文件的会话：type='file.change' 且 phase='applied' 的事件，按会话统计不同文件数。
/// Sessions that really wrote files under the repo: applied file.change events, distinct files per session.
pub(super) fn repo_authors(db: &rusqlite::Connection, repo: &Path) -> rusqlite::Result<Vec<(String, usize)>> {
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
pub(super) fn families_to_include(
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
pub(super) fn effort_declarable(level: &str) -> bool {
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
        let keep_repo = |changes: &mut Vec<atif::ChangeRow>| {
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
                let windows = atif::claude_windows(db, &id).unwrap_or_default();
                let mut changes = atif::load_changes(db, root_dir, &id, &windows).unwrap_or_default();
                keep_repo(&mut changes);
                let mut seen = std::collections::HashSet::new();
                let (mut assistant, mut user, mut derived, mut exported) = (0, 0, 0, 0);
                for (n, file) in files.iter().enumerate() {
                    let Some((doc, stats)) =
                        claude::build_claude_atif(file, &id, parent.as_deref(), &cwd, &changes, &mut seen)
                    else {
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
        let atif = atif::fetch_input(db, root_dir, &id).ok().flatten().and_then(|mut i| {
            // 只保留作品仓库里的文件改动，仓库外的临时文件不进记录。
            if let Some(repo) = repo {
                let prefix = format!(
                    "{}/",
                    repo.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
                );
                i.changes.retain(|c| c.path.replace('\\', "/").to_ascii_lowercase().starts_with(&prefix));
            }
            atif::build_atif(&i)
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
pub(super) const SYSTEM_PROMPT_GAP: &str =
    "the Minar harness does not record the assembled system prompt in its session log";

pub fn carries_system_prompt(doc: &[u8]) -> bool {
    serde_json::from_slice::<Value>(doc)
        .ok()
        .and_then(|v| v["steps"].as_array().map(|steps| steps.iter().any(|s| s["source"] == "system")))
        .unwrap_or(false)
}

pub(super) fn instruction_args(workspace: &Path) -> Vec<String> {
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
