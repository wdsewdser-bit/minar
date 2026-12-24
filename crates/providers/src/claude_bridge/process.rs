use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_types::ProviderError;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::config::*;
use super::protocol::classify_claude_error;
#[cfg(test)]
use super::protocol::ClaudeStreamParser;
use super::session::CACHE_PREFIX_CHANGED;
/// 终止子进程树 / Kill process tree（共享实现在 harness-process）。
pub use harness_process::kill_process_tree;
#[cfg(test)]
use harness_types::{BackendEvent, ModelEvent};

/// 已启动的 Claude Node 桥接进程抽象 / Spawned Claude Node bridge handle.
pub struct SpawnedClaudeBridge {
    pub stdin: Box<dyn Write + Send>,
    pub stdout: Box<dyn Read + Send>,
    pub kill: Arc<dyn Fn() + Send + Sync>,
}

/// Claude Node 桥接启动抽象（支持测试注入离线 Mock / Fixture）/ Process runner trait for `ClaudeBridge`.
pub trait ClaudeBridgeRunner: Send + Sync + 'static {
    fn supports_hot_attach(&self) -> bool {
        false
    }

    /// Only a keeper-owned SDK turn carries a stable bridge identity. Probes
    /// remain anonymous, so they can never be mistaken for a parked query.
    fn spawn_session(
        &self,
        _session_id: &str,
        node: &Path,
        script: &Path,
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        self.spawn(node, script, cwd, env)
    }

    fn attach_session(&self, _session_id: &str) -> Result<SpawnedClaudeBridge, ProviderError> {
        Err(ProviderError::CapabilityUnsupported { capability: "running Claude bridge attach".into() })
    }

    fn spawn(
        &self,
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError>;
}

/// 真实系统 Node 桥接启动器 / Production `ClaudeBridgeRunner` spawning `node bridge/claude/main.mjs`.
pub struct SystemClaudeBridgeRunner;

/// Opt in with a mounted file; the parent never exports the credential.
pub fn claude_api_key_mode() -> bool {
    std::env::var_os("HARNESS_CLAUDE_API_KEY_FILE").is_some()
}

pub(super) fn read_claude_api_key(path: &Path) -> Result<String, ProviderError> {
    let invalid = || ProviderError::Protocol { message: "Claude API key file is unreadable or invalid".into() };
    let raw = std::fs::read_to_string(path).map_err(|_| invalid())?;
    parse_claude_api_key(&raw)
}

pub(super) fn parse_claude_api_key(raw: &str) -> Result<String, ProviderError> {
    let invalid = || ProviderError::Protocol { message: "Claude API key file is unreadable or invalid".into() };
    let key = raw.trim_end_matches(['\r', '\n']);
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid());
    }
    Ok(key.to_owned())
}

#[test]
fn claude_api_key_file_fails_closed() {
    for bad in ["", "  ", "dummy\nsecond"] {
        assert!(parse_claude_api_key(bad).is_err());
    }
    assert_eq!(parse_claude_api_key("offline-example\r\n").unwrap(), "offline-example");
}

impl ClaudeBridgeRunner for SystemClaudeBridgeRunner {
    fn spawn(
        &self,
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        Self::spawn_system(node_bin, script_path, cwd, env_vars, false)
    }
}

impl SystemClaudeBridgeRunner {
    /// The keeper must own the whole Windows tree through the bridge's own Job.
    /// Do not fall back to an unmanaged spawn when it cannot be created or assigned.
    pub fn spawn_keeper_owned(
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        Self::spawn_system(node_bin, script_path, cwd, env_vars, true)
    }

    pub(super) fn spawn_system(
        node_bin: &Path,
        script_path: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
        #[cfg_attr(not(windows), allow(unused_variables))] require_job: bool,
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        if !script_path.is_file() {
            return Err(ProviderError::Protocol {
                message: format!("claude-bridge script not found: {}", script_path.display()),
            });
        }
        let api_file = std::env::var_os("HARNESS_CLAUDE_API_KEY_FILE");
        let oauth_file = std::env::var_os("HARNESS_CLAUDE_OAUTH_TOKEN_FILE");
        if api_file.is_some() && oauth_file.is_some() {
            return Err(ProviderError::Protocol { message: "choose only one mounted Claude credential".into() });
        }
        let api_key = api_file.map(|file| read_claude_api_key(Path::new(&file))).transpose()?;
        let oauth_token = oauth_file
            .map(|file| {
                read_claude_api_key(Path::new(&file)).map_err(|_| ProviderError::Protocol {
                    message: "Claude OAuth token file is unreadable or invalid".into(),
                })
            })
            .transpose()?;
        let cleaned_script = harness_process::path_for_node(script_path);
        let node_bin = harness_process::path_for_node(node_bin);
        // Node 桥接进程同样放进 kill-on-close Job Object（其内部 claude 子进程一并纳入）。
        let build_cmd = || {
            let mut cmd = harness_process::command(node_bin.as_os_str());
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
            cmd.arg(cleaned_script.as_os_str());
            for key in [
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_BASE_URL",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                "ANTHROPIC_DEFAULT_OPUS_MODEL",
                "ANTHROPIC_DEFAULT_SONNET_MODEL",
                "ANTHROPIC_MODEL",
                "ANTHROPIC_SMALL_FAST_MODEL",
                "CLAUDE_CODE_SUBAGENT_MODEL",
            ] {
                cmd.env_remove(key);
            }
            if cwd.is_dir() {
                cmd.current_dir(harness_process::path_for_node(cwd).as_ref());
            }
            for (k, v) in env_vars {
                if k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR") {
                    cmd.env(k, harness_process::path_for_node(Path::new(v)).as_os_str());
                } else {
                    cmd.env(k, v);
                }
            }
            if let Some(token) = &oauth_token {
                // Resolve mounted benchmark credentials only at the bridge boundary.
                // Never put them on a process command line or into provider logs.
                for name in [
                    "HARNESS_CLAUDE_OAUTH_TOKEN_FILE",
                    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
                    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
                    "ANTHROPIC_AUTH_TOKEN",
                    "ANTHROPIC_API_KEY",
                    "HARNESS_CLAUDE_API_KEY_MODE",
                    "CLAUDE_CODE_USE_BEDROCK",
                    "CLAUDE_CODE_USE_VERTEX",
                    "CLAUDE_CODE_USE_FOUNDRY",
                ] {
                    cmd.env_remove(name);
                }
                cmd.env("CLAUDE_CODE_OAUTH_TOKEN", token);
            }
            if let Some(key) = &api_key {
                for name in [
                    "CLAUDE_CODE_OAUTH_TOKEN",
                    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
                    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
                    "ANTHROPIC_AUTH_TOKEN",
                    "ANTHROPIC_BASE_URL",
                    "CLAUDE_CODE_USE_BEDROCK",
                    "CLAUDE_CODE_USE_VERTEX",
                    "CLAUDE_CODE_USE_FOUNDRY",
                    "HARNESS_CLAUDE_API_KEY_FILE",
                ] {
                    cmd.env_remove(name);
                }
                cmd.env("ANTHROPIC_API_KEY", key).env("HARNESS_CLAUDE_API_KEY_MODE", "1");
            }
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            cmd
        };

        #[cfg(windows)]
        let mut job = None;
        #[cfg(windows)]
        let spawn = if require_job {
            crate::process_job::spawn_child_own_job(build_cmd).map(|(child, own)| {
                job = Some(own);
                child
            })
        } else {
            crate::process_job::spawn_child(build_cmd)
        };
        #[cfg(not(windows))]
        let spawn = crate::process_job::spawn_child(build_cmd);
        let mut child: Child = spawn.map_err(|e| ProviderError::Transport {
            message: format!("failed to spawn claude-bridge ({} {}): {e}", node_bin.display(), script_path.display()),
            retryable: false,
        })?;

        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| ProviderError::Transport {
            message: "claude-bridge stdin pipe unavailable".to_owned(),
            retryable: false,
        })?;
        let stdout = child.stdout.take().ok_or_else(|| ProviderError::Transport {
            message: "claude-bridge stdout pipe unavailable".to_owned(),
            retryable: false,
        })?;
        let stderr = child.stderr.take();

        let child_arc = Arc::new(Mutex::new(Some(child)));
        let child_reap = Arc::clone(&child_arc);
        std::thread::spawn(move || {
            if let Some(stderr) = stderr {
                drain_claude_stderr(BufReader::new(stderr), |line, truncated| {
                    let suffix = if truncated { " [truncated]" } else { "" };
                    let safe = redact_claude_stderr_line(line, api_key.as_deref(), oauth_token.as_deref());
                    eprintln!("[claude-bridge {pid}] {safe}{suffix}");
                });
            }
            if let Some(mut c) = child_reap.lock().expect("child").take() {
                if let Ok(status) = c.wait() {
                    eprintln!("[claude-bridge {pid}] exited: {status}");
                }
            }
        });

        let child_kill = Arc::clone(&child_arc);
        let kill_fn: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            // 区分服务端主动结束与进程自行退出 / Tell a requested kill apart from a crash.
            eprintln!("[claude-bridge {pid}] kill requested");
            #[cfg(windows)]
            if let Some(job) = &job {
                // The reaper thread usually owns `Child`; confirm exit through the job.
                let _ = job.terminate(1);
                if !job.wait_until_empty(Duration::from_secs(2)) {
                    eprintln!("[claude-bridge {pid}] job still has processes after terminate");
                }
            } else {
                kill_process_tree(pid);
            }
            #[cfg(not(windows))]
            kill_process_tree(pid);
            if let Some(mut c) = child_kill.lock().expect("child").take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        });

        Ok(SpawnedClaudeBridge { stdin: Box::new(stdin), stdout: Box::new(stdout), kill: kill_fn })
    }
}

/// Preserve local stderr diagnostics, including arbitrary Node loader errors.
/// Windows output need not be UTF-8. Drain every byte without constructing an
/// unbounded line or copying it into session events.
pub(super) fn drain_claude_stderr(mut stderr: impl BufRead, mut emit: impl FnMut(&str, bool)) {
    const LINE_BYTES: usize = 2000;
    let mut line = Vec::with_capacity(LINE_BYTES);
    let mut truncated = false;
    loop {
        let buf = match stderr.fill_buf() {
            Ok(buf) if !buf.is_empty() => buf,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            _ => break,
        };
        let newline = buf.iter().position(|byte| *byte == b'\n');
        let end = newline.unwrap_or(buf.len());
        let keep = end.min(LINE_BYTES - line.len());
        line.extend_from_slice(&buf[..keep]);
        truncated |= keep < end;
        stderr.consume(end + usize::from(newline.is_some()));
        if newline.is_some() {
            emit(String::from_utf8_lossy(&line).trim_end(), truncated);
            line.clear();
            truncated = false;
        }
    }
    if !line.is_empty() || truncated {
        emit(String::from_utf8_lossy(&line).trim_end(), truncated);
    }
}

#[test]
fn claude_stderr_preserves_loader_errors_after_invalid_utf8_and_large_lines() {
    let mut stderr = vec![0xff; 200_000];
    stderr.extend_from_slice(b"\nUnexpected loader failure: synthetic fixture\r\nlast diagnostic");
    let mut captured = Vec::new();
    drain_claude_stderr(BufReader::with_capacity(257, &stderr[..]), |line, truncated| {
        captured.push((line.to_owned(), truncated));
    });
    assert_eq!(captured.len(), 3);
    assert_eq!(captured[0], ("�".repeat(2000), true));
    assert_eq!(captured[1], ("Unexpected loader failure: synthetic fixture".into(), false));
    assert_eq!(captured[2], ("last diagnostic".into(), false));
}

#[cfg(test)]
mod ui2_quota_tests {
    use super::*;
    #[test]
    fn ui2_quota_cache_whitelists_fields_and_retains_last_values() {
        let cache = Mutex::new(QuotaCache::default());
        update_quota_cache(
            &cache,
            &json!({"token":"SECRET","windows":[{"id":"five_hour","used_percent":35.0,"reset_at_ms":200,"observed_at_ms":100,"source":"claude:usage","token":"SECRET"}],"observed_at_ms":100,"stale":false}),
        );
        assert!(!cache.lock().unwrap().reading.to_string().contains("SECRET"));
        update_quota_cache(&cache, &json!({"windows":[],"stale":true}));
        let v = &cache.lock().unwrap().reading;
        assert_eq!(v["windows"][0]["used_percent"], 35.0);
        assert_eq!(v["observed_at_ms"], 100);
        assert_eq!(v["stale"], true);
    }
    /// Ultra 20x 只有周额度：新的 claude:usage 快照没有 five_hour 时，旧的 five_hour 必须消失；限流事件仍按 id 合并。
    #[test]
    fn ultra_snapshot_without_five_hour_drops_stale_window() {
        let cache = Mutex::new(QuotaCache::default());
        update_quota_cache(
            &cache,
            &json!({"windows":[{"id":"five_hour","used_percent":35.0,"observed_at_ms":100,"source":"claude:usage"},{"id":"seven_day","used_percent":10.0,"observed_at_ms":100,"source":"claude:usage"}],"observed_at_ms":100,"stale":false}),
        );
        update_quota_cache(
            &cache,
            &json!({"windows":[{"id":"seven_day","used_percent":12.0,"observed_at_ms":200,"source":"claude:usage"}],"observed_at_ms":200,"stale":false}),
        );
        {
            let v = &cache.lock().unwrap().reading;
            let ids: Vec<&str> = v["windows"].as_array().unwrap().iter().map(|w| w["id"].as_str().unwrap()).collect();
            assert_eq!(ids, vec!["seven_day"]);
        }
        update_quota_cache(
            &cache,
            &json!({"windows":[{"id":"seven_day_opus","used_percent":5.0,"observed_at_ms":300,"source":"claude:rate_limit_event"}],"observed_at_ms":300,"stale":false}),
        );
        let v = &cache.lock().unwrap().reading;
        assert_eq!(v["windows"].as_array().unwrap().len(), 2);
    }
    /// 空闲会话进程缓存的旧读数不得盖掉新读数。
    #[test]
    fn superseded_turn_sample_does_not_replace_account_reading() {
        let cache = Mutex::new(QuotaCache::default());
        let w = |id: &str, used: f64, at: i64| json!({"id":id,"used_percent":used,"observed_at_ms":at,"source":"claude:usage"});
        apply_turn_sample(
            &cache,
            &json!({"windows":[w("five_hour",28.0,100),w("seven_day",53.0,100)],"observed_at_ms":100,"stale":false}),
        );
        apply_turn_sample(
            &cache,
            &json!({"windows":[w("five_hour",21.0,200)],"observed_at_ms":200,"stale":false,"superseded":true}),
        );
        let v = &cache.lock().unwrap().reading;
        assert_eq!(v["windows"].as_array().unwrap().len(), 2);
        assert_eq!(v["windows"][0]["used_percent"], 28.0);
        assert_eq!(v["windows"][1]["used_percent"], 53.0);
        assert_eq!(v["observed_at_ms"], 100);
    }
    #[test]
    fn account_promotes_newest_started_sample_in_either_reply_order() {
        let reading = |order: &str, observed: u64, values: &[(&str, f64)]| {
            json!({
                "sample_order": order, "observed_at_ms": observed, "stale": false,
                "windows": values.iter().map(|(id, used)| json!({
                    "id": id, "used_percent": used, "reset_at_ms": null, "observed_at_ms": observed, "source": "claude:usage"
                })).collect::<Vec<_>>()
            })
        };
        // Separate bridges need not flag each other's samples as superseded.
        for old_replies_first in [true, false] {
            let old = reading("9999999999999999", if old_replies_first { 100 } else { 200 }, &[("five_hour", 21.0)]);
            let new = reading(
                "10000000000000000",
                if old_replies_first { 200 } else { 100 },
                &[("five_hour", 28.0), ("seven_day", 53.0)],
            );
            let replies = if old_replies_first { [&old, &new] } else { [&new, &old] };
            for promote in [update_quota_cache, apply_turn_sample] {
                let cache = Mutex::new(QuotaCache::default());
                for sample in replies {
                    promote(&cache, sample);
                }
                let account = &cache.lock().unwrap().reading;
                assert_eq!(account["windows"], new["windows"]);
                assert_eq!(account["observed_at_ms"], new["observed_at_ms"]);
            }
        }
    }
    #[test]
    fn older_snapshot_does_not_replace_newer_reading() {
        let cache = Mutex::new(QuotaCache::default());
        let frame = |used: f64, at: i64, stale: bool| json!({"windows":[{"id":"five_hour","used_percent":used,"observed_at_ms":at,"source":"claude:usage"}],"observed_at_ms":at,"stale":stale});
        update_quota_cache(&cache, &frame(41.0, 200, false));
        update_quota_cache(&cache, &frame(5.0, 100, true));
        let v = &cache.lock().unwrap().reading;
        assert_eq!(v["windows"][0]["used_percent"], 41.0);
        assert_eq!(v["observed_at_ms"], 200);
        assert_eq!(v["stale"], false);
    }
    #[test]
    fn weekly_event_from_another_bridge_does_not_republish_its_old_five_hour_reading() {
        let usage = |id: &str, used: f64, at: i64| {
            json!({
                "id": id, "used_percent": used, "observed_at_ms": at,
                "reset_at_ms": at + 18_000_000, "source": "claude:usage"
            })
        };
        let frame = |at: i64, windows: Vec<Value>| {
            json!({
                "sample_order": at.to_string(), "observed_at_ms": at, "stale": false, "windows": windows
            })
        };
        let old = usage("five_hour", 35.0, 100);
        let new = usage("five_hour", 95.0, 200);
        let weekly = json!({
            "id": "seven_day", "used_percent": 13.0, "observed_at_ms": 300,
            "reset_at_ms": 600_000_300, "source": "claude:rate_limit_event"
        });
        // A running pre-update bridge may still bundle cached windows into a delta.
        for delta in [
            vec![weekly.clone()],
            vec![old.clone(), weekly.clone()],
            vec![usage("five_hour", 35.0, 300), weekly.clone()],
        ] {
            let cache = Mutex::new(QuotaCache::default());
            update_quota_cache(&cache, &frame(100, vec![old.clone()]));
            update_quota_cache(&cache, &frame(200, vec![new.clone(), usage("seven_day", 12.0, 200)]));
            update_quota_cache(&cache, &frame(300, delta));
            {
                let reading = &cache.lock().unwrap().reading;
                assert_eq!(reading["windows"], json!([new, weekly]));
                assert_eq!(reading["observed_at_ms"], 300);
                assert_eq!(reading["stale"], false);
            }
            // A later real usage response omitting five_hour still removes it.
            let full = usage("seven_day", 14.0, 400);
            let mut cached_event = weekly.clone();
            cached_event["id"] = json!("seven_day_opus");
            update_quota_cache(&cache, &frame(400, vec![cached_event, full.clone()]));
            assert_eq!(cache.lock().unwrap().reading["windows"], json!([full]));
        }
    }
}
pub(super) struct QuotaCache {
    pub(super) reading: Value,
    pub(super) sample_order: Option<u128>,
}

impl Default for QuotaCache {
    fn default() -> Self {
        Self { reading: json!({"windows":[],"observed_at_ms":null,"stale":true}), sample_order: None }
    }
}

pub(super) fn sample_order(value: &Value) -> Option<u128> {
    value["sample_order"].as_str()?.parse().ok()
}

pub(super) fn apply_turn_sample(cache: &Mutex<QuotaCache>, value: &Value) {
    // A local superseded flag is only meaningful for legacy bridges without ordering.
    if value["stale"] == false && (sample_order(value).is_some() || value["superseded"] != true) {
        update_quota_cache(cache, value);
    }
}
pub(super) fn update_quota_cache(cache: &Mutex<QuotaCache>, value: &Value) {
    let mut windows:Vec<Value>=value["windows"].as_array().into_iter().flatten().filter_map(|w|{
        let id=w["id"].as_str()?;
        if !matches!(id,"five_hour"|"seven_day"|"seven_day_opus"|"seven_day_sonnet"|"seven_day_oauth_apps"){return None;}
        let used=w["used_percent"].as_f64()?.clamp(0.0,100.0);
        Some(json!({"id":id,"used_percent":used,"reset_at_ms":w["reset_at_ms"].as_i64(),"observed_at_ms":w["observed_at_ms"].as_i64(),"source":if w["source"]=="claude:rate_limit_event"{"claude:rate_limit_event"}else{"claude:usage"}}))
    }).collect();
    // During hot handoff an older bridge may bundle its local cache with an
    // event. Each SDK projection stamps all windows of one update together.
    // Keep only that batch; on a mixed same-ms tie prefer the non-destructive delta.
    if windows.iter().any(|w| w["source"] == "claude:rate_limit_event") {
        let latest = windows.iter().filter_map(|w| w["observed_at_ms"].as_i64()).max();
        let is_latest = |w: &Value| w["observed_at_ms"].as_i64() == latest;
        let is_event = |w: &Value| w["source"] == "claude:rate_limit_event";
        let delta = windows.iter().any(|w| is_latest(w) && is_event(w));
        windows.retain(|w| is_latest(w) && is_event(w) == delta);
    }
    let mut cache = cache.lock().expect("quota");
    let order = sample_order(value);
    match (order, cache.sample_order) {
        (Some(new), Some(old)) if new < old => return,
        (None, Some(_)) => return, // An unstamped frame cannot displace an ordered reading.
        (None, None) => {
            // Compatibility for bridges without an order: compare observation times.
            let newest = |list: &[Value]| list.iter().filter_map(|w| w["observed_at_ms"].as_i64()).max();
            if matches!((newest(&windows), cache.reading["windows"].as_array().and_then(|a| newest(a))), (Some(new), Some(old)) if new < old)
            {
                return;
            }
        }
        _ => {}
    }
    if !windows.is_empty() {
        cache.sample_order = order;
    }
    let current = &mut cache.reading;
    if !windows.is_empty() {
        // claude:usage 是完整快照：整体替换旧窗口，套餐没有的窗口（如 Ultra 20x 无 5 小时）不残留；
        // rate_limit_event 只带单个窗口，继续按 id 合并。
        // A claude:usage update is a full snapshot (Ultra 20x has no five_hour); rate_limit_event stays a per-id merge.
        let snapshot = windows.iter().any(|w| w["source"] == "claude:usage");
        let mut merged: std::collections::BTreeMap<String, Value> = if snapshot {
            Default::default()
        } else {
            current["windows"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|w| Some((w["id"].as_str()?.to_owned(), w.clone())))
                .collect()
        };
        for w in windows {
            let id = w["id"].as_str().unwrap().to_owned();
            if merged.get(&id).is_none_or(|old| old["observed_at_ms"].as_i64() <= w["observed_at_ms"].as_i64()) {
                merged.insert(id, w);
            }
        }
        current["windows"] = json!(merged.into_values().collect::<Vec<_>>());
        current["observed_at_ms"] = json!(value["observed_at_ms"].as_i64());
    }
    current["stale"] = json!(value["stale"].as_bool().unwrap_or(true));
}
pub(super) enum BridgeOutputFrame {
    Event(Value),
    StdoutClosed(Option<String>),
}

pub(super) type RpcResult = Result<Value, ProviderError>;

pub(super) type TurnChannel = (u64, mpsc::UnboundedSender<BridgeOutputFrame>);

type PendingRpcs = Mutex<HashMap<String, oneshot::Sender<RpcResult>>>;

/// One request line on its way to the bridge.
pub(super) struct StdinFrame {
    rpc_id: String,
    op: String,
    line: String,
}

/// Writes requests on a thread of its own: once Node stops reading, a frame larger than the pipe
/// buffer blocks until the process is gone, and an async worker must not wait for that.
fn spawn_stdin_writer(
    mut stdin: Box<dyn Write + Send>,
    pending: Arc<PendingRpcs>,
) -> std::sync::mpsc::Sender<StdinFrame> {
    let (tx, rx) = std::sync::mpsc::channel::<StdinFrame>();
    std::thread::spawn(move || {
        for frame in rx {
            // The caller gave up while the frame was still queued: do not act on it later.
            if !pending.lock().expect("pending_rpcs").contains_key(&frame.rpc_id) {
                continue;
            }
            let Err(e) = stdin.write_all(frame.line.as_bytes()).and_then(|_| stdin.flush()) else { continue };
            if let Some(reply) = pending.lock().expect("pending_rpcs").remove(&frame.rpc_id) {
                let _ = reply.send(Err(ProviderError::Transport {
                    message: format!("failed to write RPC {} to claude-bridge: {e}", frame.op),
                    retryable: true,
                }));
            }
        }
    });
    tx
}

/// Withdraws a request when its caller leaves, by timeout or by dropping the future. A stale
/// entry would make every later hot handoff of this process look unsafe.
struct PendingRpc<'a> {
    rpcs: &'a PendingRpcs,
    id: String,
}

impl Drop for PendingRpc<'_> {
    fn drop(&mut self) {
        self.rpcs.lock().expect("pending_rpcs").remove(&self.id);
    }
}

/// Counts the kills in progress, no matter which thread runs them or who waits. `ClaudeBridge::shutdown`
/// waits for all of them: the service exits right after it, and an unfinished kill leaves the process behind.
#[derive(Clone, Default)]
pub(super) struct RunningKills(Arc<watch::Sender<()>>);

impl RunningKills {
    /// The kill counts as running until the returned value is dropped.
    pub(super) fn begin(&self) -> watch::Receiver<()> {
        self.0.subscribe()
    }

    pub(super) async fn finished(&self) {
        self.0.closed().await;
    }
}

pub(super) struct BridgeProcessClient {
    pub(super) stdin: std::sync::mpsc::Sender<StdinFrame>,
    pub(super) pending_rpcs: Arc<PendingRpcs>,
    pub(super) active_turn_tx: Arc<Mutex<Option<TurnChannel>>>,
    pub(super) kill_fn: Arc<dyn Fn() + Send + Sync>,
    pub(super) kills: RunningKills,
    pub(super) closed: Arc<AtomicBool>,
    pub(super) req_seq: AtomicU64,
    // A planned detach closes the IPC attachment, never the keeper-owned process.
    pub(super) detached: AtomicBool,
    pub(super) terminated: Mutex<bool>,
}

impl BridgeProcessClient {
    pub(super) fn start(spawned: SpawnedClaudeBridge, quota: Arc<Mutex<QuotaCache>>, kills: RunningKills) -> Arc<Self> {
        Self::start_with_channel(spawned, quota, kills, None, 1)
    }

    pub(super) fn start_with_channel(
        spawned: SpawnedClaudeBridge,
        quota: Arc<Mutex<QuotaCache>>,
        kills: RunningKills,
        channel: Option<TurnChannel>,
        next_rpc: u64,
    ) -> Arc<Self> {
        let pending_rpcs: Arc<PendingRpcs> = Arc::default();
        let active_turn_tx: Arc<Mutex<Option<TurnChannel>>> = Arc::new(Mutex::new(channel));
        let closed = Arc::new(AtomicBool::new(false));

        let client = Arc::new(Self {
            stdin: spawn_stdin_writer(spawned.stdin, Arc::clone(&pending_rpcs)),
            pending_rpcs: Arc::clone(&pending_rpcs),
            active_turn_tx: Arc::clone(&active_turn_tx),
            kill_fn: spawned.kill,
            kills,
            closed: Arc::clone(&closed),
            detached: AtomicBool::new(false),
            req_seq: AtomicU64::new(next_rpc),
            terminated: Mutex::new(false),
        });

        let stdout = spawned.stdout;
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let mut eof_detail: Option<String> = None;
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                            eprintln!("[claude-bridge] malformed stdout frame ({} bytes)", trimmed.len());
                            continue;
                        };
                        let msg_type = val.get("type").and_then(Value::as_str).unwrap_or("");
                        if msg_type == "response" {
                            if let Some(id) = val.get("id").and_then(Value::as_str) {
                                let tx = pending_rpcs.lock().expect("pending_rpcs").remove(id);
                                if let Some(tx) = tx {
                                    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
                                    if ok {
                                        let _ = tx.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                                    } else {
                                        let err = val.get("error").unwrap_or(&Value::Null);
                                        let code = err.get("code").and_then(Value::as_str).unwrap_or("BRIDGE_ERROR");
                                        let msg =
                                            err.get("message").and_then(Value::as_str).unwrap_or("Bridge RPC failed");
                                        let mapped = if code == "KEEPALIVE_PREFIX_CHANGED" {
                                            ProviderError::CapabilityUnsupported {
                                                capability: CACHE_PREFIX_CHANGED.into(),
                                            }
                                        } else if code == "REWIND_UNAVAILABLE" {
                                            ProviderError::CapabilityUnsupported {
                                                capability: format!("rewind_to: {msg}"),
                                            }
                                        } else if code == "NO_TRANSPORT_AVAILABLE" {
                                            ProviderError::CapabilityUnsupported {
                                                capability: format!("claude_bridge: {msg}"),
                                            }
                                        } else if code == "UNSAFE_REWIND_ANCHOR" {
                                            ProviderError::Protocol { message: format!("[{code}] {msg}") }
                                        } else {
                                            classify_claude_error(&format!("[{code}] {msg}"), false)
                                        };
                                        let _ = tx.send(Err(mapped));
                                    }
                                }
                            }
                        } else if msg_type == "event" && val["event"] == "quota" {
                            update_quota_cache(&quota, &val["data"]);
                        } else if msg_type == "event" {
                            if let Some((_, tx)) = active_turn_tx.lock().expect("active_turn_tx").as_ref() {
                                let _ = tx.send(BridgeOutputFrame::Event(val));
                            } else if val["event"] != "state_changed" {
                                eprintln!("[claude-bridge] event outside active turn: {}", val["event"]);
                            }
                        }
                    }
                    Err(e) => {
                        eof_detail = Some(format!("claude-bridge stdout read error: {e}"));
                        break;
                    }
                }
            }
            closed.store(true, Ordering::Release);
            let pending: Vec<_> = pending_rpcs.lock().expect("pending_rpcs").drain().collect();
            for (_, tx) in pending {
                let _ = tx.send(Err(ProviderError::Transport {
                    message: eof_detail
                        .clone()
                        .unwrap_or_else(|| "claude-bridge exited before RPC response".to_owned()),
                    retryable: true,
                }));
            }
            if let Some((_, tx)) = active_turn_tx.lock().expect("active_turn_tx").take() {
                let _ = tx.send(BridgeOutputFrame::StdoutClosed(eof_detail));
            }
        });

        client
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(super) fn install_turn_channel(
        &self,
    ) -> Result<(u64, mpsc::UnboundedReceiver<BridgeOutputFrame>), ProviderError> {
        let mut slot = self.active_turn_tx.lock().expect("active_turn_tx");
        if slot.is_some() {
            return Err(ProviderError::Protocol {
                message: "claude-bridge still has an active turn channel".to_owned(),
            });
        }
        let owner = self.req_seq.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        *slot = Some((owner, tx));
        Ok((owner, rx))
    }

    pub(super) fn clear_turn_channel(&self, owner: u64) {
        let mut slot = self.active_turn_tx.lock().expect("active_turn_tx");
        if slot.as_ref().is_some_and(|(id, _)| *id == owner) {
            *slot = None;
        }
    }

    pub(super) fn contract() -> &'static Value {
        static CONTRACT: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        CONTRACT.get_or_init(|| {
            serde_json::from_str(include_str!("../../../../bridge/claude/protocol.json"))
                .expect("Claude bridge contract")
        })
    }

    pub(super) fn protocol_version() -> &'static str {
        Self::contract()["version"].as_str().expect("protocol version")
    }

    pub(super) fn check_protocol(result: Value) -> Result<Value, ProviderError> {
        // Legacy injected runners predate version negotiation.
        if let Some(version) = result.get("protocol_version") {
            if version.as_str() != Some(Self::protocol_version()) {
                return Err(ProviderError::Protocol {
                    message: format!(
                        "Claude bridge protocol mismatch: expected {}, received {version}",
                        Self::protocol_version()
                    ),
                });
            }
        }
        Ok(result)
    }

    pub(super) async fn call_rpc(&self, op: &str, params: Value, timeout: Duration) -> Result<Value, ProviderError> {
        if self.is_closed() {
            return Err(ProviderError::Transport {
                message: "claude-bridge process is already closed".to_owned(),
                retryable: true,
            });
        }
        if !Self::contract()["operations"].as_array().unwrap().iter().any(|name| name == op) {
            return Err(ProviderError::Protocol { message: format!("Unknown Claude bridge operation: {op}") });
        }
        let id = format!("req-{}", self.req_seq.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.pending_rpcs.lock().expect("pending_rpcs").insert(id.clone(), tx);
        let request = PendingRpc { rpcs: &self.pending_rpcs, id };

        let line = format!(
            "{}\n",
            json!({
                "id": request.id,
                "op": op,
                "protocol_version": Self::protocol_version(),
                "params": params,
            })
        );
        // A write error arrives as the reply. The writer only ends with this client.
        let _ = self.stdin.send(StdinFrame { rpc_id: request.id.clone(), op: op.to_owned(), line });

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) if op == "initialize" => res.and_then(Self::check_protocol),
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(ProviderError::Transport {
                message: format!("claude-bridge closed while awaiting {op}"),
                retryable: true,
            }),
            Err(_) => Err(ProviderError::Transport {
                message: format!("claude-bridge RPC {op} timed out after {:?}", timeout),
                retryable: true,
            }),
        }
    }

    /// Asks the bridge to stop the current turn. Nobody waits for the reply: the caller's loop
    /// must stay able to take a second cancel, which kills a bridge that no longer answers.
    pub(super) fn interrupt(self: &Arc<Self>, reason: &'static str, timeout: Duration) {
        let client = Arc::clone(self);
        tokio::spawn(async move {
            let _ = client.call_rpc("interrupt", json!({ "reason": reason }), timeout).await;
        });
    }

    /// Kills the process tree and returns once it is gone, without blocking an async worker.
    pub(super) async fn kill(self: &Arc<Self>) {
        let _ = tokio::task::spawn_blocking(self.kill_work()).await;
    }

    /// Starts the kill for a caller that cannot wait; a later `kill` still waits until the tree is gone.
    pub(super) fn kill_detached(self: &Arc<Self>) {
        std::thread::spawn(self.kill_work());
    }

    fn kill_work(self: &Arc<Self>) -> impl FnOnce() + Send + 'static {
        self.closed.store(true, Ordering::Release);
        let client = Arc::clone(self);
        let running = self.kills.begin();
        move || {
            client.kill_blocking();
            drop(running);
        }
    }

    /// Can take two seconds. Only for threads that may block.
    pub(super) fn kill_blocking(&self) {
        self.closed.store(true, Ordering::Release);
        // A second caller must wait for the first kill-and-reap, not just its start.
        let mut terminated = self.terminated.lock().expect("process termination");
        if !*terminated && !self.detached.load(Ordering::Acquire) {
            (self.kill_fn)();
            *terminated = true;
        }
    }
}

#[test]
fn bridge_contract_and_truncation() {
    let contract: Value = serde_json::from_str(include_str!("../../../../bridge/claude/protocol.json")).unwrap();
    let node = include_str!("../../../../bridge/claude/main.mjs");
    let ops: Vec<_> =
        node.lines().filter_map(|l| l.trim().strip_prefix("case \"")?.split_once("\":").map(|p| p.0)).collect();
    assert_eq!(json!(ops), contract["operations"]);
    assert!(matches!(
        BridgeProcessClient::check_protocol(json!({"protocol_version":"wrong"})),
        Err(ProviderError::Protocol { .. })
    ));
    let mut parser = ClaudeStreamParser::new().with_defer_finished(true);
    parser.feed_value(&json!({"type":"result","subtype":"success","stop_reason":"max_tokens"}));
    parser.feed_value(&json!({"type":"event","event":"turn_completed","data":{"is_error":false}}));
    let events = parser.flush_on_idle();
    assert!(events.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished {finish_reason, native_finish_reason: Some(raw)})) if finish_reason == "length" && raw == "max_tokens")));
}

impl Drop for BridgeProcessClient {
    fn drop(&mut self) {
        if *self.terminated.get_mut().expect("process termination") || self.detached.load(Ordering::Acquire) {
            return;
        }
        // The last owner is usually an async task, and its worker must not wait for the tree.
        let kill = Arc::clone(&self.kill_fn);
        let running = self.kills.begin();
        std::thread::spawn(move || {
            kill();
            drop(running);
        });
    }
}

// Owns the installed channel until the background turn task takes over. Dropping
// run_turn while send_turn is awaiting its response must also stop the query: the
// request may already have been accepted, even though its acknowledgement is lost.
pub(super) struct StartingClaudeTurn {
    pub(super) client: Arc<BridgeProcessClient>,
    pub(super) channel_owner: u64,
    pub(super) tool_cancel: CancellationToken,
    pub(super) armed: bool,
}

impl Drop for StartingClaudeTurn {
    fn drop(&mut self) {
        if self.armed {
            self.tool_cancel.cancel();
            self.client.kill_detached();
            self.client.clear_turn_channel(self.channel_owner);
        }
    }
}

pub(super) struct McpBundle {
    pub(super) mcp_servers: Value,
    pub(super) mcp_config_path: PathBuf,
}

pub(super) fn build_mcp_bundle(
    session_id: &str,
    config: &ClaudeBridgeConfig,
    mcp_env: Option<&ClaudeMcpSessionEnv>,
    mcp_config_slot: &mut Option<PathBuf>,
) -> Result<Option<McpBundle>, ProviderError> {
    let Some(mcp) = mcp_env else {
        return Ok(None);
    };
    let Some(script) = config.mcp_server_script.as_deref() else {
        return Ok(None);
    };
    let node_bin = resolve_node_bin(config.node_bin.as_deref());
    let cleaned_script = harness_process::path_for_node(script);
    let node_bin = harness_process::path_for_node(&node_bin);
    let mut mcp_servers = json!({
        "harness": {
            "command": node_bin.to_string_lossy(),
            "args": [cleaned_script.to_string_lossy()],
            "alwaysLoad": true,
            "env": {
                "HARNESS_MCP_ENDPOINT": mcp.endpoint,
                "HARNESS_MCP_TOKEN": mcp.token,
                "HARNESS_MCP_BUILTINS_ONLY": "true",
                "HARNESS_READONLY": mcp.readonly.to_string(),
                "HARNESS_DISABLE_SUBAGENT": mcp.disable_subagent.to_string(),
                "HARNESS_SESSION_LOGS": mcp.allow_session_logs.to_string(),
                "HARNESS_BROWSER_ENABLED": (!mcp.disable_browser).to_string(),
            }
        }
    });
    if let Some(id) = &mcp.catalog_id {
        mcp_servers["harness"]["env"]["HARNESS_MCP_CATALOG"] = json!(id);
    }
    // Claude adds mcp__<server>__ itself. Give it an unqualified tools/list for each
    // logical server, using the same pinned catalog and permission-gated loopback.
    if let Some(id) = mcp.catalog_id.as_ref().filter(|_| !mcp.readonly) {
        let base = mcp_servers["harness"].clone();
        for name in &mcp.catalog_tools {
            let Some((server, _)) = harness_tools::mcp::parse_mcp_tool_name(name) else { continue };
            if server == "harness" || mcp_servers.get(server).is_some() {
                continue;
            }
            let mut scoped = base.clone();
            scoped["env"]["HARNESS_MCP_CATALOG"] = json!(id);
            scoped["env"]["HARNESS_MCP_SERVER"] = json!(server);
            mcp_servers[server] = scoped;
        }
    }
    let cfg_path = std::env::temp_dir().join(format!(
        "harness-claude-mcp-{}-{}.json",
        std::process::id(),
        sanitize_path_token(session_id)
    ));
    let payload = serde_json::to_string_pretty(&json!({ "mcpServers": mcp_servers }))
        .map_err(|e| ProviderError::Protocol { message: format!("serialize claude mcp config failed: {e}") })?;
    std::fs::write(&cfg_path, payload).map_err(|e| ProviderError::Transport {
        message: format!("write claude mcp config {} failed: {e}", cfg_path.display()),
        retryable: false,
    })?;
    *mcp_config_slot = Some(cfg_path.clone());
    Ok(Some(McpBundle { mcp_servers, mcp_config_path: cfg_path }))
}

pub(super) fn redact_claude_stderr_line<'a>(
    line: &'a str,
    api_key: Option<&str>,
    oauth_token: Option<&str>,
) -> std::borrow::Cow<'a, str> {
    let mut out = std::borrow::Cow::Borrowed(line);
    for secret in [api_key, oauth_token].into_iter().flatten() {
        if !secret.is_empty() && out.contains(secret) {
            out = std::borrow::Cow::Owned(out.replace(secret, "[REDACTED]"));
        }
    }
    out
}
