//! What the checks of the kit say, sorted into work to do and problems of the recording.

use super::*;

pub(super) fn parse_json(text: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        return Some(v);
    }
    let (a, b) = (text.find('{')?, text.rfind('}')?);
    serde_json::from_str(text.get(a..=b)?).ok()
}

/// Transcript-class checks: their fix text never reaches the model.
pub(super) fn is_session_check(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    id.starts_with("thinking_")
        || id.starts_with("transcripts_")
        || ["session", "transcript", "recording"].iter().any(|w| id.contains(w))
}

pub(super) struct Classified {
    pub work: Vec<Value>,
    pub session_failed: bool,
}

/// The relative path of the entry file, taken from the reason of a failed thinking_reproduces: a strict set of characters, never the
/// original text.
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

/// thinking_reproduces checks the share of own code in the whole session, and also whether the entry file of the work differs from the starter.
/// When the reason names a clear problem of the entry file, the model gets an item of work in our words, never the fix or reason of the kit.
/// Returns (work_item, also_session_failed): session_failed only when the share of own code or of unwritten code fails too.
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

/// The library files that the reason names: in a third-party directory but not minified, with the number of their unwritten lines.
/// Only safe paths are taken; nothing else of the original text is passed on.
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

/// Whether the shares of own and of unwritten code pass once the lines of these libraries are left out. A number that cannot be read counts
/// as a failure.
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

/// A library that is not minified counts as lines of the work. Returns (item to fix, whether the shares still fail with minified files).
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

pub(super) fn classify_checks(report: &Value) -> Classified {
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
                // The lines of libraries explain the low share: the work can fix that, it is no failure of the session records.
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

pub(super) fn find_id(v: &Value) -> Option<String> {
    let keys = ["submission_id", "entry_id", "id"];
    let get = |o: &Value| keys.iter().find_map(|k| o[k].as_str().map(str::to_owned));
    if let Some(id) = get(v) {
        return Some(id);
    }
    v.as_object()?.values().filter(|x| x.is_object()).find_map(get)
}
