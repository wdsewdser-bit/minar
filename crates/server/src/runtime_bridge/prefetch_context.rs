//! Workspace and session history inputs to prefetch, plus outcome reporting.

use super::*;

const MAX_PREFETCH_CANDIDATES: usize = 64;
/// Only for a directory without git, where the list costs one disk access per file.
const MAX_WALKED_PATHS: usize = 512;
const MAX_PREFETCH_CANDIDATE_BYTES: u64 = 2 * 1024 * 1024;

/// What a session offers to prefetch at the start of a turn.
#[derive(Default)]
pub(super) struct PrefetchInputs {
    pub hot_files: Vec<HotFile>,
    pub ledger_and_notes: String,
    pub recent_turns: Vec<String>,
    pub tool_outputs: Vec<String>,
    pub fs_ms: u64,
    pub db_ms: u64,
}

pub(super) fn normalize_candidate_path(path: &str) -> String {
    let mut key = path.trim().replace('\\', "/");
    while let Some(rest) = key.strip_prefix("./") {
        key = rest.to_owned();
    }
    key
}

fn collect_git_tracked_files(workspace_root: &Path) -> Option<Vec<String>> {
    let out = harness_process::command("git").arg("-C").arg(workspace_root).args(["ls-files", "-z"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let paths = out.stdout.split(|b| *b == 0).filter_map(|raw| std::str::from_utf8(raw).ok());
    Some(paths.map(normalize_candidate_path).filter(|path| !path.is_empty()).collect())
}

fn walk_workspace_recursive(root: &Path, dir: &Path, out: &mut Vec<String>, limit: usize) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for p in children {
        if out.len() >= limit {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if meta.is_dir() {
            // No .gitignore is read here, so the usual names of build output are skipped as well.
            if harness_tools::files::is_skipped_dir(name) || matches!(name, ".next" | "dist") {
                continue;
            }
            walk_workspace_recursive(root, &p, out, limit);
        } else if meta.is_file() {
            if let Ok(rel) = p.strip_prefix(root) {
                let norm = normalize_candidate_path(&rel.to_string_lossy());
                if !norm.is_empty() {
                    out.push(norm);
                }
            }
        }
    }
}

fn collect_tracked_paths(workspace_root: &Path) -> Vec<String> {
    collect_git_tracked_files(workspace_root).filter(|list| !list.is_empty()).unwrap_or_else(|| {
        let mut walked = Vec::new();
        walk_workspace_recursive(workspace_root, workspace_root, &mut walked, MAX_WALKED_PATHS);
        walked
    })
}

#[cfg(test)]
pub(super) fn collect_prefetch_candidates(
    workspace_root: &Path,
    session_files: &[String],
    limit: usize,
) -> Vec<HotFile> {
    let tracked = collect_tracked_paths(workspace_root);
    collect_prefetch_candidates_from_tracked(workspace_root, session_files, tracked, limit)
}

/// The hash of a file, read again only after a change: a session offers the same files on every turn.
fn file_hash(path: &Path, meta: &std::fs::Metadata) -> Option<String> {
    use std::io::Read;
    use std::time::SystemTime;
    const MAX_KNOWN: usize = 4096;
    static KNOWN: std::sync::LazyLock<Mutex<HashMap<PathBuf, (u64, SystemTime, String)>>> =
        std::sync::LazyLock::new(Default::default);
    let modified = meta.modified().ok()?;
    if let Some((len, time, hash)) = KNOWN.lock().expect("file hashes").get(path) {
        if (*len, *time) == (meta.len(), modified) {
            return Some(hash.clone());
        }
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(MAX_PREFETCH_CANDIDATE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_PREFETCH_CANDIDATE_BYTES {
        return None;
    }
    let hash = blake3::hash(&bytes).to_hex().to_string();
    // Two writes within one tick of the file clock look the same, so a file that has just changed is not remembered.
    if modified.elapsed().is_ok_and(|age| age > Duration::from_secs(2)) {
        let mut known = KNOWN.lock().expect("file hashes");
        if known.len() >= MAX_KNOWN {
            known.clear();
        }
        known.insert(path.to_owned(), (meta.len(), modified, hash.clone()));
    }
    Some(hash)
}

fn collect_prefetch_candidates_from_tracked(
    workspace_root: &Path,
    session_files: &[String],
    tracked: Vec<String>,
    limit: usize,
) -> Vec<HotFile> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut hot_files = Vec::new();
    for rel in session_files.iter().map(|path| normalize_candidate_path(path)).chain(tracked) {
        if hot_files.len() >= limit {
            break;
        }
        if rel.is_empty() || !seen.insert(rel.clone()) {
            continue;
        }
        let Ok(wp) = harness_tools::files::resolve_workspace_path(workspace_root, &rel) else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(&wp.abs) else {
            continue;
        };
        if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_PREFETCH_CANDIDATE_BYTES {
            continue;
        }
        if let Some(hash) = file_hash(&wp.abs, &meta) {
            hot_files.push(HotFile { path: wp.key, current_blob_hash: hash });
        }
    }
    hot_files
}

struct ToolEvent {
    seq: i64,
    kind: String,
    raw: String,
    payload: Value,
}

/// Finished tool calls and errors, newest first. The cards of running calls count for `scan` but are left out.
fn recent_tool_events(
    db: &rusqlite::Connection,
    session: &str,
    scan: i64,
) -> std::result::Result<Vec<ToolEvent>, harness_store::StoreError> {
    let mut query = db.prepare(
        "SELECT seq, type, payload_json FROM event WHERE stream_id = ?1 AND type IN ('tool.state', 'error.recorded', 'run.failed') ORDER BY seq DESC LIMIT ?2",
    )?;
    let rows = query.query_map((session, scan), |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
    let mut events = Vec::new();
    for row in rows {
        let (seq, kind, raw) = row?;
        let Ok(payload) = serde_json::from_str::<Value>(&raw) else { continue };
        if kind != "tool.state" || payload["state"] != "running" {
            events.push(ToolEvent { seq, kind, raw, payload });
        }
    }
    Ok(events)
}

pub(super) fn query_session_logs(
    store: &Store,
    session_id: &str,
    limit: usize,
    only_errors: bool,
    keyword: Option<&str>,
) -> std::result::Result<Vec<Value>, harness_store::StoreError> {
    let scan = (limit * 4).clamp(20, 200) as i64;
    let mut out = Vec::new();
    for ToolEvent { seq, kind, raw, payload } in store.read_with(|db| recent_tool_events(db, session_id, scan))? {
        let is_err =
            kind != "tool.state" || payload["state"] == "failed" || payload.get("error").is_some_and(|e| !e.is_null());
        if (only_errors && !is_err) || keyword.is_some_and(|kw| !raw.to_ascii_lowercase().contains(kw)) {
            continue;
        }
        let summary_output =
            payload.get("output").and_then(Value::as_str).map(|s| s.chars().take(1500).collect::<String>());
        out.push(json!({
            "seq": seq,
            "type": kind,
            "tool": payload.get("name"),
            "state": payload.get("state"),
            "error": payload.get("error").or_else(|| payload.get("message_key")),
            "output": summary_output,
        }));
        if out.len() >= limit {
            break;
        }
    }
    out.reverse();
    Ok(out)
}

pub(super) async fn collect_prefetch_bounded(
    features: &HarnessFeatures,
    skip: bool,
    store: Store,
    session_id: String,
    root: PathBuf,
    touched_files: Vec<String>,
    explicit_request: bool,
    recent_turns: Vec<String>,
    slots: Arc<tokio::sync::Semaphore>,
) -> PrefetchInputs {
    if !features.enable_prefetch || skip {
        return Default::default();
    }
    let Ok(permit) = slots.try_acquire_owned() else {
        return Default::default();
    };
    tokio::time::timeout(
        Duration::from_millis(1000),
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            collect_prefetch_context(&store, &session_id, &root, &touched_files, explicit_request, recent_turns)
        }),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or_default()
}

/// The first `limit` texts inside a tool result. Results nest JSON in strings (a run_code return, for example), and an
/// escaped traceback is not readable, so those strings are taken apart as well.
pub(super) fn json_texts(value: &Value, limit: usize) -> Vec<String> {
    fn collect(value: &Value, limit: usize, texts: &mut Vec<String>) {
        if texts.len() >= limit {
            return;
        }
        match value {
            Value::String(s) => match serde_json::from_str::<Value>(s) {
                Ok(nested) => collect(&nested, limit, texts),
                Err(_) => texts.push(s.clone()),
            },
            Value::Array(a) => a.iter().for_each(|v| collect(v, limit, texts)),
            Value::Object(o) => o.values().for_each(|v| collect(v, limit, texts)),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    collect(value, limit, &mut texts);
    texts
}

/// Keeps the head and the end of a long output: the command header and the exception of a traceback.
pub(super) fn prefetch_output_excerpt(output: &str) -> String {
    let parts = serde_json::from_str::<Value>(output).map(|value| json_texts(&value, 64)).unwrap_or_default();
    let decoded = if parts.is_empty() { output.to_owned() } else { parts.join("\n") };
    let chars: Vec<char> = decoded.chars().collect();
    if chars.len() <= 8000 {
        return decoded;
    }
    format!(
        "{}\n[... bounded output ...]\n{}",
        chars[..2000].iter().collect::<String>(),
        chars[chars.len() - 6000..].iter().collect::<String>()
    )
}

pub(super) fn prefetch_recent_turns(window: &[Message]) -> Vec<String> {
    window[window.len().saturating_sub(4)..].iter().map(|m| format!("{:?}: {}", m.role, message_text(m))).collect()
}

pub(super) fn collect_prefetch_context(
    store: &Store,
    session_id: &str,
    workspace_root: &Path,
    touched_files: &[String],
    explicit_request: bool,
    recent_turns: Vec<String>,
) -> PrefetchInputs {
    // The scan of the workspace files and the queries over the history run at the same time: both can be slow.
    let (tracked, (SessionHistory { notes, files, tool_outputs }, db_ms), scan_ms) = std::thread::scope(|s| {
        let fs_handle = s.spawn(|| {
            let t0 = std::time::Instant::now();
            let paths = collect_tracked_paths(workspace_root);
            (paths, t0.elapsed().as_millis() as u64)
        });
        let db_res = collect_prefetch_db(store, session_id);
        let (tracked, scan_ms) = fs_handle.join().unwrap_or_default();
        (tracked, db_res, scan_ms)
    });
    let hash_start = std::time::Instant::now();
    let mut session_files = touched_files.to_vec();
    session_files.extend(files);
    // Repository paths expand a working set, but cannot create one on their own.
    // Keep the index for explicit lookups and traceback frames on a fresh session.
    let framed = prefetch_stack_seeds(&tool_outputs, &tracked);
    let hot_files = if session_files.is_empty() && !explicit_request && framed.is_empty() {
        Vec::new()
    } else {
        // The files of a traceback come before the rest of the repository, which is cut off.
        session_files.extend(framed.into_iter().map(|seed| seed.path));
        collect_prefetch_candidates_from_tracked(workspace_root, &session_files, tracked, MAX_PREFETCH_CANDIDATES)
    };
    let fs_ms = scan_ms.saturating_add(hash_start.elapsed().as_millis() as u64);
    PrefetchInputs { hot_files, ledger_and_notes: notes, recent_turns, tool_outputs, fs_ms, db_ms }
}

#[derive(Default)]
struct SessionHistory {
    notes: String,
    files: Vec<String>,
    tool_outputs: Vec<String>,
}

fn collect_prefetch_db(store: &Store, session_id: &str) -> (SessionHistory, u64) {
    let db_start = std::time::Instant::now();
    let sid = session_id.to_owned();
    let history = store
        .read_with(move |c| {
            let mut lq = c.prepare(
                "SELECT kind, content FROM ledger_note WHERE session_id=?1 ORDER BY updated_at_ms DESC LIMIT 8",
            )?;
            let mut lr = lq.query([&sid])?;
            let mut notes = Vec::new();
            while let Some(r) = lr.next()? {
                notes.push(format!("[{}] {}", r.get::<_, String>(0)?, r.get::<_, String>(1)?));
            }
            let mut fq = c.prepare(
                "SELECT path_display FROM file_workset WHERE session_id=?1 ORDER BY is_pinned DESC, is_hot DESC, last_touched_seq DESC LIMIT 32",
            )?;
            let mut fr = fq.query([&sid])?;
            let mut files = Vec::new();
            while let Some(r) = fr.next()? {
                files.push(r.get::<_, String>(0)?);
            }
            // file_change is workspace-scoped, not session-scoped. The session workset
            // and touched-file snapshot above are the authoritative session candidates.
            let mut tool_outputs = Vec::new();
            for ToolEvent { seq, kind, payload, .. } in recent_tool_events(c, &sid, 16)? {
                let tool = payload["name"].as_str().unwrap_or(&kind);
                let state = payload["state"].as_str().unwrap_or("");
                let err = payload["error"].as_str().or_else(|| payload["message_key"].as_str()).unwrap_or("");
                let excerpt = prefetch_output_excerpt(payload["output"].as_str().unwrap_or(""));
                tool_outputs.push(if err.is_empty() {
                    format!("[seq {seq} {tool} {state}]\n{excerpt}")
                } else {
                    format!("[seq {seq} {tool} {state} ERROR={err}]\n{excerpt}")
                });
            }
            tool_outputs.reverse();
            Ok(SessionHistory { notes: notes.join("\n"), files, tool_outputs })
        })
        .unwrap_or_else(|error| {
            eprintln!("prefetch goes on without the notes and logs of session {session_id}: {error}");
            Default::default()
        });
    (history, db_start.elapsed().as_millis() as u64)
}

/// Writes the prefetch outcome event at the end of a turn. A turn that got nothing injected has none.
pub(super) fn write_prefetch_outcome_with_meta(
    dispatcher: &Dispatcher,
    stream_id: &str,
    input_id: &str,
    run_id: &str,
    status: &str,
    slices: &[harness_types::PrefetchedSlice],
    reads: &[crate::prefetch_outcome::ObservedRead],
    signals: crate::prefetch_outcome::TurnSignals<'_>,
    meta: Option<&crate::prefetch_outcome::PrefetchOutcomeMeta>,
) {
    if slices.is_empty() && meta.is_none_or(|m| m.subagent.is_none()) {
        return;
    }
    let report = crate::prefetch_outcome::classify(slices, reads, signals);
    append_observed_event(
        dispatcher,
        stream_id,
        "prefetch.outcome",
        Some(run_id),
        report.payload_with_meta(input_id, run_id, status, meta),
        None,
        auth::now_ms(),
    );
}
