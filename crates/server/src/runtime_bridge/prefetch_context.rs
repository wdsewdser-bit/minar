//! Workspace and session history inputs to prefetch, plus outcome reporting.

use super::*;

const MAX_PREFETCH_CANDIDATES: usize = 64;
const MAX_PREFETCH_CANDIDATE_BYTES: u64 = 2 * 1024 * 1024;

pub(super) fn normalize_candidate_path(path: &str) -> String {
    let mut key = path.trim().replace('\\', "/");
    while let Some(rest) = key.strip_prefix("./") {
        key = rest.to_owned();
    }
    key
}

fn collect_git_tracked_files(workspace_root: &Path, limit: usize) -> Option<Vec<String>> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .args(["ls-files", "-z"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut files = Vec::new();
    for raw in out.stdout.split(|b| *b == 0) {
        if raw.is_empty() {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(raw) {
            let norm = normalize_candidate_path(s);
            if !norm.is_empty() {
                files.push(norm);
                if files.len() >= limit {
                    break;
                }
            }
        }
    }
    Some(files)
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
            if matches!(name, ".git" | "target" | "node_modules" | ".next" | "dist") {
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

fn collect_tracked_paths(workspace_root: &Path, scan_cap: usize) -> Vec<String> {
    collect_git_tracked_files(workspace_root, scan_cap)
        .filter(|list| !list.is_empty())
        .unwrap_or_else(|| {
            let mut walked = Vec::new();
            walk_workspace_recursive(workspace_root, workspace_root, &mut walked, scan_cap);
            walked
        })
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn collect_prefetch_candidates(
    workspace_root: &Path,
    session_files: &[String],
    limit: usize,
) -> Vec<HotFile> {
    let scan_cap = limit.saturating_mul(8).max(256);
    let tracked = collect_tracked_paths(workspace_root, scan_cap);
    collect_prefetch_candidates_from_tracked(workspace_root, session_files, tracked, limit)
}

fn collect_prefetch_candidates_from_tracked(
    workspace_root: &Path,
    session_files: &[String],
    tracked: Vec<String>,
    limit: usize,
) -> Vec<HotFile> {
    use std::io::Read;
    let mut ordered_paths: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for path in session_files {
        let norm = normalize_candidate_path(path);
        if !norm.is_empty() && seen.insert(norm.clone()) {
            ordered_paths.push(norm);
        }
    }
    for path in tracked {
        if seen.insert(path.clone()) {
            ordered_paths.push(path);
        }
    }

    let mut hot_files = Vec::new();
    for rel in ordered_paths {
        if hot_files.len() >= limit {
            break;
        }
        let Ok(wp) = harness_tools::files::resolve_workspace_path(workspace_root, &rel) else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(&wp.abs) else {
            continue;
        };
        if !meta.is_file()
            || meta.file_type().is_symlink()
            || meta.len() > MAX_PREFETCH_CANDIDATE_BYTES
        {
            continue;
        }
        let read_bounded = || -> std::io::Result<Vec<u8>> {
            let file = std::fs::File::open(&wp.abs)?;
            let mut bytes = Vec::new();
            file.take(MAX_PREFETCH_CANDIDATE_BYTES + 1)
                .read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        if let Ok(bytes) = read_bounded() {
            if bytes.len() as u64 <= MAX_PREFETCH_CANDIDATE_BYTES {
                let hash = blake3::hash(&bytes).to_hex().to_string();
                hot_files.push(HotFile {
                    path: wp.key,
                    current_blob_hash: hash,
                });
            }
        }
    }
    hot_files
}

pub(super) fn query_session_logs(
    store: &Store,
    session_id: &str,
    limit: usize,
    only_errors: bool,
    keyword: Option<&str>,
) -> Vec<Value> {
    let sid = session_id.to_owned();
    let scan_limit = (limit * 4).clamp(20, 200) as i64;
    let rows: Vec<(i64, String, String)> = store
        .read_with(move |c| {
            let mut q = c.prepare(
                "SELECT seq, type, payload_json FROM event WHERE stream_id = ?1 AND type IN ('tool.state', 'error.recorded', 'run.failed') ORDER BY seq DESC LIMIT ?2",
            )?;
            let mapped = q.query_map((&sid, scan_limit), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?;
            mapped
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(harness_store::StoreError::from)
        })
        .unwrap_or_default();

    let mut out = Vec::new();
    for (seq, ev_type, raw) in rows {
        let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if ev_type == "tool.state" && payload["state"] == "running" {
            continue;
        }
        let is_err = ev_type != "tool.state"
            || payload["state"] == "failed"
            || payload.get("error").is_some_and(|e| !e.is_null());
        if only_errors && !is_err {
            continue;
        }
        if let Some(kw) = keyword {
            if !raw.to_ascii_lowercase().contains(kw) {
                continue;
            }
        }
        let summary_output = payload
            .get("output")
            .and_then(Value::as_str)
            .map(|s| s.chars().take(1500).collect::<String>());
        out.push(json!({
            "seq": seq,
            "type": ev_type,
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
    out
}

pub(super) async fn collect_prefetch_bounded(
    features: &HarnessFeatures,
    skip: bool,
    store: Store,
    session_id: String,
    root: PathBuf,
    touched_files: Vec<String>,
    slots: Arc<tokio::sync::Semaphore>,
) -> (Vec<HotFile>, String, Vec<String>, Vec<String>, u64, u64) {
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
            collect_prefetch_context(&store, &session_id, &root, &touched_files)
        }),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or_default()
}

// Keep both the command header and trailing exception when run_code wraps long output.
pub(super) fn prefetch_output_excerpt(output: &str) -> String {
    // Flatten structured run_code results before bounding; truncating serialized JSON
    // first would leave escaped traceback lines that cannot be parsed as frames.
    fn flatten(value: &Value, parts: &mut Vec<String>, depth: usize) {
        if depth > 6 || parts.len() >= 64 {
            return;
        }
        match value {
            Value::String(s) => {
                if let Ok(nested) = serde_json::from_str::<Value>(s) {
                    flatten(&nested, parts, depth + 1);
                } else {
                    parts.push(s.clone());
                }
            }
            Value::Array(a) => {
                for v in a {
                    flatten(v, parts, depth + 1);
                }
            }
            Value::Object(o) => {
                for v in o.values() {
                    flatten(v, parts, depth + 1);
                }
            }
            _ => {}
        }
    }
    let mut parts = Vec::new();
    if let Ok(value) = serde_json::from_str::<Value>(output) {
        flatten(&value, &mut parts, 0);
    }
    let decoded = if parts.is_empty() {
        output.to_owned()
    } else {
        parts.join("\n")
    };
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

pub(super) fn collect_prefetch_context(
    store: &Store,
    session_id: &str,
    workspace_root: &Path,
    touched_files: &[String],
) -> (Vec<HotFile>, String, Vec<String>, Vec<String>, u64, u64) {
    // 并发执行工作区文件扫描（git ls-files / walk）与 SQLite 历史查询，缩短准备耗时。
    let scan_cap = MAX_PREFETCH_CANDIDATES.saturating_mul(8).max(256);
    let (tracked, ((ledger_text, recent_turns, db_files, tool_logs), db_ms), scan_ms) =
        std::thread::scope(|s| {
            let fs_handle = s.spawn(|| {
                let t0 = std::time::Instant::now();
                let paths = collect_tracked_paths(workspace_root, scan_cap);
                (paths, t0.elapsed().as_millis() as u64)
            });
            let db_res = collect_prefetch_db(store, session_id);
            let (tracked, scan_ms) = fs_handle.join().unwrap_or_default();
            (tracked, db_res, scan_ms)
        });
    let hash_start = std::time::Instant::now();
    let mut session_files = touched_files.to_vec();
    session_files.extend(db_files);
    let hot_files = collect_prefetch_candidates_from_tracked(
        workspace_root,
        &session_files,
        tracked,
        MAX_PREFETCH_CANDIDATES,
    );
    let fs_ms = scan_ms.max(0).saturating_add(hash_start.elapsed().as_millis() as u64);
    return (
        hot_files,
        ledger_text,
        recent_turns,
        tool_logs,
        fs_ms,
        db_ms,
    );
}

fn collect_prefetch_db(
    store: &Store,
    session_id: &str,
) -> ((String, Vec<String>, Vec<String>, Vec<String>), u64) {
    let db_start = std::time::Instant::now();
    let sid = session_id.to_owned();
    let (ledger_text, hashes, db_files, tool_logs): (String, Vec<String>, Vec<String>, Vec<String>) = store
        .read_with(move |c| {
            let mut lq = c.prepare(
                "SELECT kind, content FROM ledger_note WHERE session_id=?1 ORDER BY updated_at_ms DESC LIMIT 8",
            )?;
            let mut lr = lq.query([&sid])?;
            let mut notes = Vec::new();
            while let Some(r) = lr.next()? {
                notes.push(format!("[{}] {}", r.get::<_, String>(0)?, r.get::<_, String>(1)?));
            }
            let mut mq = c.prepare(
                "SELECT body_hash FROM message WHERE session_id=?1 ORDER BY finalized_seq DESC LIMIT 4",
            )?;
            let mut mr = mq.query([&sid])?;
            let mut body_hashes = Vec::new();
            while let Some(r) = mr.next()? {
                body_hashes.push(r.get::<_, String>(0)?);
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
            let mut eq = c.prepare(
                "SELECT seq, type, payload_json FROM event WHERE stream_id=?1 AND type IN ('tool.state', 'error.recorded', 'run.failed') ORDER BY seq DESC LIMIT 16",
            )?;
            let mut er = eq.query([&sid])?;
            let mut tlogs = Vec::new();
            while let Some(r) = er.next()? {
                let seq: i64 = r.get(0)?;
                let etype: String = r.get(1)?;
                let raw: String = r.get(2)?;
                if let Ok(payload) = serde_json::from_str::<Value>(&raw) {
                    if etype == "tool.state" && payload["state"] == "running" {
                        continue;
                    }
                    let tool = payload["name"].as_str().unwrap_or(&etype);
                    let state = payload["state"].as_str().unwrap_or("");
                    let err = payload["error"].as_str().or_else(|| payload["message_key"].as_str()).unwrap_or("");
                    let out = payload["output"].as_str().unwrap_or("");
                    let excerpt = prefetch_output_excerpt(out);
                    let line = if err.is_empty() {
                        format!("[seq {seq} {tool} {state}]\n{excerpt}")
                    } else {
                        format!("[seq {seq} {tool} {state} ERROR={err}]\n{excerpt}")
                    };
                    tlogs.push(line);
                }
            }
            tlogs.reverse();
            Ok((notes.join("\n"), body_hashes, files, tlogs))
        })
        .unwrap_or_default();
    let recent_turns: Vec<String> = hashes
        .into_iter()
        .filter_map(|h| store.get_blob(&h).ok().flatten())
        .filter_map(|b| serde_json::from_slice::<Message>(&b).ok())
        .map(|m| format!("{:?}: {}", m.role, message_text(&m)))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let db_ms = db_start.elapsed().as_millis() as u64;
    ((ledger_text, recent_turns, db_files, tool_logs), db_ms)
}

/// 回合结束写入预取效果事件；本回合没有注入切片时不写。
/// Write the prefetch outcome event at turn end; never write when nothing was injected.
#[allow(dead_code)]
pub(super) fn write_prefetch_outcome(
    dispatcher: &Dispatcher,
    stream_id: &str,
    input_id: &str,
    run_id: &str,
    status: &str,
    slices: &[harness_types::PrefetchedSlice],
    reads: &[crate::prefetch_outcome::ObservedRead],
    signals: crate::prefetch_outcome::TurnSignals<'_>,
) {
    write_prefetch_outcome_with_meta(
        dispatcher, stream_id, input_id, run_id, status, slices, reads, signals, None,
    );
}

#[allow(clippy::too_many_arguments)]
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
