//! The recorded sessions that belong to a delivery, and how they are declared to the kit.

use super::*;
use crate::makefun::{atif, claude};
use std::collections::{HashMap, HashSet};

/// Backend-determined sessions: the caller's whole family, those with a locatable Claude session file.
#[derive(Default, Debug)]
pub struct SessionPlan {
    /// The trajectories Minar exports (file name, JSON text): turns of the Claude channel come from its transcripts, the others from the event
    /// store. They are written to a temporary directory and removed afterwards.
    pub atif: Vec<(String, String)>,
    pub skipped: Vec<String>,
    pub effort: Option<String>,
    /// Each session family that is included, and why (for the log).
    pub family_notes: Vec<String>,
    /// The value for --mcp of bundle: the command with which Minar starts the MCP server "harness", as the Claude bridge puts it together.
    pub mcp_server: Option<String>,
}

const CLAUDE_BACKEND_KINDS: [&str; 2] = ["claude-bridge", "claude"];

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

/// The session uuid of the Claude SDK that Minar stored (native_ref in the provider_resume metadata).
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

/// Every Claude SDK session uuid a Minar session has used, oldest first: each window switch opens a new jsonl. provider_resume keeps only
/// the newest, the older ones are in the context.* events.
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

/// The transcripts of Claude by the uuid of their session.
type Transcripts = HashMap<String, PathBuf>;

/// ~/.claude/projects/*/<uuid>.jsonl, the names only. There are hundreds of folders, so they are listed once for all sessions.
fn list_transcripts(projects: &Path) -> Transcripts {
    let mut transcripts = Transcripts::new();
    let folders = std::fs::read_dir(projects).into_iter().flatten().flatten();
    for file in folders.flat_map(|folder| std::fs::read_dir(folder.path()).into_iter().flatten().flatten()) {
        let path = file.path();
        if path.extension().is_some_and(|x| x == "jsonl") {
            if let Some(uuid) = path.file_stem().and_then(|name| name.to_str()) {
                transcripts.entry(uuid.to_owned()).or_insert(path);
            }
        }
    }
    transcripts
}

/// The uuids of the lines that Minar sealed for this very session, one per turn of the Claude channel.
fn sealed_lines(db: &rusqlite::Connection, session_id: &str) -> rusqlite::Result<HashSet<String>> {
    let mut q = db.prepare(
        "SELECT DISTINCT json_extract(e.payload_json,'$.backend_checkpoint_ref') FROM event e JOIN run r ON r.id=e.run_id
         WHERE e.stream_id=?1 AND e.type='checkpoint.sealed' AND r.backend_id LIKE 'claude%' AND json_extract(e.payload_json,'$.backend_checkpoint_ref') IS NOT NULL",
    )?;
    let uuids = q.query_map([session_id], |r| r.get(0))?.collect();
    uuids
}

/// Takes the lines of a transcript out of `sealed`, and says whether there was one. The uuid of the line itself decides: the same
/// characters quoted in a text do not count.
fn take_sealed(sealed: &mut HashSet<String>, lines: &[Value]) -> bool {
    let before = sealed.len();
    for uuid in lines.iter().filter_map(|line| line["uuid"].as_str()) {
        sealed.remove(uuid);
    }
    sealed.len() != before
}

/// Windows that left no context.* event: the transcripts beside the known ones that hold a sealed line of the session, oldest first.
fn unrecorded_windows(transcripts: &Transcripts, known: &[PathBuf], sealed: &mut HashSet<String>) -> Vec<PathBuf> {
    let folder = known.last().and_then(|f| f.parent());
    let mut found: Vec<PathBuf> = Vec::new();
    for file in transcripts.values().filter(|f| f.parent() == folder && !known.contains(f)) {
        if sealed.is_empty() {
            break;
        }
        if take_sealed(sealed, &claude::transcript_lines(file)) {
            found.push(file.clone());
        }
    }
    found.sort_by_key(|f| f.metadata().and_then(|m| m.modified()).ok());
    found
}

/// The turns of a session on the Claude channel: one trajectory for each window with a turn, oldest first, and a line for the log. The
/// transcripts are read by code only, and the file changes of Minar go to the run_code call that made them.
fn export_windows(
    db: &rusqlite::Connection,
    root_dir: &Path,
    id: &str,
    transcripts: &Transcripts,
    mut files: Vec<PathBuf>,
    in_repo: impl Fn(&atif::ChangeRow) -> bool,
) -> (Vec<String>, String) {
    let (parent, cwd): (Option<String>, String) = db
        .query_row("SELECT s.parent_session_id, COALESCE(w.path_display,'') FROM session s LEFT JOIN workspace w ON w.id=s.workspace_id WHERE s.id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap_or((None, String::new()));
    let windows = atif::claude_windows(db, id).unwrap_or_default();
    let mut changes = atif::load_changes(db, root_dir, id, &windows).unwrap_or_default();
    changes.retain(in_repo);
    let mut sealed = sealed_lines(db, id).unwrap_or_default();
    let export = |files: &[PathBuf], sealed: &mut HashSet<String>| -> Vec<(String, claude::ClaudeStats)> {
        let mut seen = HashSet::new();
        let windows = files.iter().filter_map(|file| {
            let lines = claude::transcript_lines(file);
            take_sealed(sealed, &lines);
            let (doc, stats) = claude::build_claude_atif(lines, id, parent.as_deref(), &cwd, &changes, &mut seen)?;
            Some((doc.to_string(), stats))
        });
        windows.collect()
    };
    let mut exported = export(&files, &mut sealed);
    let older = unrecorded_windows(transcripts, &files, &mut sealed);
    if !older.is_empty() {
        files.splice(0..0, older);
        exported = export(&files, &mut sealed);
    }
    let sum = |count: fn(&claude::ClaudeStats) -> usize| exported.iter().map(|(_, stats)| count(stats)).sum::<usize>();
    let (assistant, user, derived) = (sum(|s| s.assistant), sum(|s| s.user), sum(|s| s.derived));
    let note = if exported.is_empty() {
        format!("{id}: Claude 会话文件无可导出的回合")
    } else {
        format!("{id}: Claude 会话导出为 ATIF（{} 个窗口，assistant {assistant} 条，用户输入 {user} 条，派生写入 {derived}，丢弃归属不唯一的改动 {}）", exported.len(), changes.len().saturating_sub(derived))
    };
    (exported.into_iter().map(|(doc, _)| doc).collect(), note)
}

/// A path in a form that can be compared: one kind of separator, no slash at the end, lower case.
pub(super) fn norm_path(p: &str) -> String {
    p.replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
}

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

/// The family of the caller, and the families of all sessions that really wrote in the repository, each once by its root session.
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
            // Already covered by the family of the caller or by one before; only an author in the family of the caller goes into the line of the caller.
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
    let transcripts = claude_dir.map(|d| list_transcripts(&d.join("projects")));
    // Only file changes in the repository of the work: temporary files elsewhere do not go into the record.
    let prefix = repo.map(|r| format!("{}/", norm_path(&r.to_string_lossy())));
    let in_repo = |c: &atif::ChangeRow| prefix.as_ref().is_none_or(|p| norm_path(&c.path).starts_with(p.as_str()));
    for id in ids {
        // Turns of the Claude channel come from its transcripts, turns of other channels from the export of Minar. The two never cover the
        // same time.
        let mut included = false;
        if let Some(transcripts) = &transcripts {
            let mut files = Vec::new();
            for uuid in claude_uuids(db, &id) {
                match transcripts.get(&uuid) {
                    Some(file) => files.push(file.clone()),
                    None => plan.skipped.push(format!("{id}: Claude 会话文件未找到（{uuid}）")),
                }
            }
            if !files.is_empty() {
                let (documents, note) = export_windows(db, root_dir, &id, transcripts, files, in_repo);
                included = !documents.is_empty();
                if included { &mut plan.family_notes } else { &mut plan.skipped }.push(note);
                // The newest window keeps the plain file name, older ones are numbered in their order.
                let newest = documents.len();
                for (n, document) in (1..).zip(documents) {
                    let window = if n == newest { String::new() } else { format!(".w{n}") };
                    plan.atif.push((format!("minar-{id}{window}.claude.atif.json"), document));
                }
            }
        }
        let atif = atif::fetch_input(db, root_dir, &id).ok().flatten().and_then(|mut input| {
            input.changes.retain(in_repo);
            atif::build_atif(&input)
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

/// How bundle declares instruction files: the Claude channel of Minar loads only project settings (CLAUDE.md and the like in cwd), never the
/// configuration of the user.
/// Each CLAUDE.md or AGENTS.md of the workspace is passed with --context; only without any instruction file --instructions none is declared;
/// with a .claude directory nothing is claimed.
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
