//! Real keeper + two brain processes + locked SDK, but a loopback scripted provider.
#[path = "support/free_port.rs"]
mod free_port;

use free_port::free_port;
use futures_util::{SinkExt, StreamExt};
use harness_cli::config::{AppConfig, ProviderConfig};
use harness_store::{Store, StoreConfig};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const KEY: &str = "sk-ant-minar-synthetic-not-a-secret";
const HARNESS: &str = env!("CARGO_BIN_EXE_harness");
type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        // Not entry.file_type(): in a git worktree node_modules may be a link to the one of another checkout.
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &dest);
        } else if fs::hard_link(entry.path(), &dest).is_err() {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

fn stage(root: &Path, repo: &Path, label: &str) -> PathBuf {
    let release = root.join(label);
    fs::create_dir_all(release.join("web/dist")).unwrap();
    fs::write(release.join("web/dist/index.html"), "synthetic").unwrap();
    fs::write(
        release.join("deploy-release.json"),
        json!({"commit":label,"hot_protocol":harness_server::runtime_bridge::HOT_HANDOFF_VERSION}).to_string(),
    )
    .unwrap();
    let exe = release.join(if cfg!(windows) { "harness.exe" } else { "harness" });
    fs::hard_link(HARNESS, &exe).unwrap();
    copy_tree(&repo.join("bridge"), &release.join("bridge"));
    copy_tree(&repo.join("runners/run-code"), &release.join("runners/run-code"));
    release
}

async fn rpc(ws: &mut Ws, id: &str, method: &str, params: Value) -> Value {
    ws.send(Message::Text(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string().into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Message::Text(raw) = ws.next().await.unwrap().unwrap() {
                let response: Value = serde_json::from_str(&raw).unwrap();
                if response["id"] == id {
                    assert!(response["error"].is_null(), "{method}: {response}");
                    return response["result"].clone();
                }
            }
        }
    })
    .await
    .expect("RPC did not complete")
}

fn cmd(id: &str) -> Value {
    json!({"id":id,"created_at_ms":harness_server::auth::now_ms()})
}

fn keeper_status(endpoint: &str) -> Value {
    let output = Command::new(HARNESS).args(["keeper", "status", endpoint]).output().unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
}

async fn connect(port: u16, http: &str, cookie: &str, instance: &str) -> Ws {
    let mut request = format!("ws://127.0.0.1:{port}/rpc").into_client_request().unwrap();
    request.headers_mut().insert("Origin", http.parse().unwrap());
    request.headers_mut().insert("Cookie", cookie.parse().unwrap());
    request.headers_mut().insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    rpc(
        &mut ws,
        "init",
        "initialize",
        json!({"client":{"name":"hot-deploy","version":"1"},
        "protocol":{"major":1,"min_minor":0,"max_minor":0},"client_instance_id":instance}),
    )
    .await;
    ws
}

fn turn_records(store: &Store, sid: &str) -> Vec<(String, Option<String>, String)> {
    store
        .read_with(|conn| {
            let mut stmt =
                conn.prepare("SELECT type,run_id,payload_json FROM event WHERE stream_id=?1 ORDER BY seq")?;
            let rows = stmt
                .query_map([sid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .unwrap()
}

fn process_running(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        if stat.rsplit_once(") ").is_some_and(|(_, tail)| tail.starts_with("Z ")) {
            return false; // orphan has exited; container PID 1 has not reaped it yet
        }
    }
    harness_tools::is_process_alive(pid)
}

async fn fixture_report(report: &Path, expected_requests: u64, gate: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(50), async {
        loop {
            if let Ok(raw) = fs::read(report) {
                if let Ok(wire) = serde_json::from_slice::<Value>(&raw) {
                    assert!(wire["error"].is_null(), "fixture provider error: {wire}");
                    if wire["requests"].as_u64().is_some_and(|n| n >= expected_requests) && wire["gate"] == gate {
                        return wire;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing {gate} fixture gate: {:?}", fs::read_to_string(report)))
}

async fn chromium_pid(profile: &Path) -> u64 {
    let active = fs::read_to_string(profile.join("DevToolsActivePort")).unwrap();
    let mut lines = active.lines();
    let port = lines.next().unwrap().parse::<u16>().unwrap();
    let path = lines.next().unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}{path}")).await.unwrap();
    ws.send(Message::Text(json!({"id": 1, "method": "SystemInfo.getProcessInfo"}).to_string().into())).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(message) = ws.next().await {
            if let Message::Text(raw) = message.unwrap() {
                let result: Value = serde_json::from_str(&raw).unwrap();
                if result["id"] == 1 {
                    return result["result"]["processInfo"]
                        .as_array()
                        .unwrap_or_else(|| panic!("missing Chromium process info: {result}"))
                        .iter()
                        .find(|process| process["type"] == "browser")
                        .expect("no browser process in CDP result")["id"]
                        .as_u64()
                        .unwrap();
                }
            }
        }
        panic!("CDP socket closed before browser PID reply");
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci, a local IPC endpoint and Chrome/Edge; no real upstream calls"]
async fn hot_deploy_transfers_claude_daemon_and_chromium_together() {
    run_hot_deploy(FixtureMode::KeeperProcesses).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci, and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_retains_a_busy_claude_run_across_two_brain_processes() {
    run_hot_deploy(FixtureMode::BridgeRefresh).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_approval_resolves_on_new_brain_without_repeating_write() {
    run_hot_deploy(FixtureMode::Approval).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_keeper_daemon_wait_reattaches_to_the_same_launch() {
    run_hot_deploy(FixtureMode::KeeperWait).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_keeper_bash_keeps_process_and_notifies_owner_once() {
    run_hot_deploy(FixtureMode::KeeperBash).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_keeper_run_code_reattaches_an_active_inner_bash() {
    run_hot_deploy(FixtureMode::KeeperRunCode).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_keeper_run_code_timer_preserves_js_state_and_notifies_once() {
    run_hot_deploy(FixtureMode::TimerKeeperRunCode).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_keeper_run_code_cancels_original_inner_bash_tree() {
    run_hot_deploy(FixtureMode::CancelKeeperRunCode).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_foreground_dispatch_preserves_private_child_and_parent_reply() {
    run_hot_deploy(FixtureMode::Child).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_background_child_finishes_original_job_and_notifies_idle_owner_once() {
    run_hot_deploy(FixtureMode::BackgroundChild).await;
}

// The child never reaches a tool-batch boundary: it sits inside one streamed message while the
// deploy rendezvous runs, so only a mid-stream adoption by the new brain can switch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_adopts_a_claude_child_stalled_inside_one_model_message() {
    run_hot_deploy(FixtureMode::ThinkingChild).await;
}

// Subagents that always have a command running: the switch has to take the running commands over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_takes_over_the_commands_of_three_busy_children() {
    run_hot_deploy(FixtureMode::BusyChildren).await;
}

async fn external_hot(new: &Path, endpoint: &str) {
    let output =
        Command::new(HARNESS).args(["deploy", "--hot"]).arg(new).args(["--keeper-ipc", endpoint]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let queued: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(queued["status"], "queued", "{queued}");
    let id = queued["deploy_id"].as_u64().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(230);
    loop {
        let output = Command::new(HARNESS).args(["keeper", "status", endpoint, &id]).output().unwrap();
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        match status["status"]["status"].as_str() {
            Some("switched") => return,
            Some("queued") => {}
            _ => panic!("handoff did not transfer the wait: {status}"),
        }
        assert!(Instant::now() < deadline, "still waiting for handoff: {status}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[derive(Clone, Copy, PartialEq)]
enum FixtureMode {
    BridgeRefresh,
    KeeperProcesses,
    Approval,
    KeeperWait,
    KeeperBash,
    KeeperRunCode,
    CancelKeeperRunCode,
    TimerKeeperRunCode,
    Child,
    BackgroundChild,
    ThinkingChild,
    BusyChildren,
}

/// Every started child ran one turn to its end. Of a background child the parent has one settled job and one delivered
/// notice. Returns the records of the child.
fn check_child(store: &Store, parent: &str, started: &str, background: bool) -> Vec<(String, Option<String>, String)> {
    let started: Value = serde_json::from_str(started).unwrap();
    let child_id = started["child_id"].as_str().unwrap();
    if background {
        let counts = store.read_with(|db| {
            let jobs: u64 = db.query_row("SELECT COUNT(*) FROM job WHERE session_id=?1 AND kind='subagent' AND json_extract(spec_json,'$.child_id')=?2", (parent,child_id), |r| r.get(0))?;
            let receipts: u64 = db.query_row("SELECT COUNT(*) FROM job j JOIN job_notification n ON n.id='notif-subagent-'||j.id
                WHERE j.session_id=?1 AND json_extract(j.spec_json,'$.child_id')=?2 AND j.state='succeeded'
                AND n.session_id=?1 AND n.kind='job.subagent' AND n.delivered_at IS NOT NULL", (parent,child_id), |r| r.get(0))?;
            Ok((jobs, receipts))
        }).unwrap();
        assert_eq!(counts, (1, 1), "must settle and deliver the original parent job exactly once");
    }
    let child = turn_records(store, child_id);
    let runs: Vec<_> = child.iter().filter(|(kind, _, _)| kind == "run.started").collect();
    let terminals: Vec<_> = child
        .iter()
        .filter(|(kind, _, _)| matches!(kind.as_str(), "run.finished" | "run.failed" | "run.cancelled"))
        .collect();
    assert_eq!((runs.len(), terminals.len()), (1, 1), "{child:?}");
    assert_eq!(terminals[0].0, "run.finished");
    assert_eq!(runs[0].1, terminals[0].1);
    child
}

async fn run_hot_deploy(mode: FixtureMode) {
    let with_processes = mode == FixtureMode::KeeperProcesses;
    let with_approval = mode == FixtureMode::Approval;
    let with_refresh = mode == FixtureMode::BridgeRefresh;
    let thinking = mode == FixtureMode::ThinkingChild;
    let busy = mode == FixtureMode::BusyChildren;
    let background = mode == FixtureMode::BackgroundChild || thinking || busy;
    let with_child = mode == FixtureMode::Child || background;
    let children = if busy { 3 } else { 1 };
    let with_keeper_wait = mode == FixtureMode::KeeperWait;
    let cancel_run_code = mode == FixtureMode::CancelKeeperRunCode;
    let timer = mode == FixtureMode::TimerKeeperRunCode;
    let with_keeper_run_code = mode == FixtureMode::KeeperRunCode || cancel_run_code || timer;
    let with_keeper_bash = mode == FixtureMode::KeeperBash || with_keeper_run_code;
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
    let bridge = repo.join("bridge/claude");
    assert!(
        bridge.join("node_modules/@anthropic-ai/claude-agent-sdk").is_dir(),
        "Run npm ci --include=optional in bridge/claude"
    );
    // Beside the built binary, so that the staged releases are hard links: node_modules alone has 350 MB.
    let tmp = tempfile::tempdir_in(Path::new(HARNESS).parent().unwrap()).unwrap();
    let root = tmp.path();
    let old = stage(root, &repo, OLD);
    let new = stage(root, &repo, NEW);
    let bridge_turns = root.join("bridge-turns.jsonl");
    if with_refresh {
        for (release, version) in [(&old, OLD), (&new, NEW)] {
            let path = release.join("bridge/claude/main.mjs");
            let body = fs::read_to_string(&path).unwrap().replace(
                "emitEvent: (ev) => {",
                &format!(
                    "emitEvent: (ev) => {{\n          if (ev.event === 'turn_completed') appendFileSync({}, JSON.stringify({{version:{}, pid:process.pid, native:ev.data.session_id, cacheRead:ev.data.usage.perRequest[0]?.cache_read}}) + '\\n');",
                    json!(harness_process::path_for_node(&bridge_turns)), json!(version),
                )
            );
            let body = if version == OLD {
                // The protocol-6 bridge currently deployed has no readiness bit.
                body.replace("await sendResponse(id, session.getStatus());",
                    "const status = session.getStatus(); delete status.hot_replace_ready; await sendResponse(id, status);")
            } else {
                body
            };
            // The staged JS was hard-linked; only the local fixture copy is patched.
            fs::remove_file(&path).unwrap();
            fs::write(path, "import { appendFileSync } from 'node:fs';\n".to_owned() + &body).unwrap();
        }
    }
    let auth = root.join("auth");
    let data = root.join("data");
    let home = root.join("home");
    let work = root.join("workspace");
    let report = root.join("wire.json");
    let profile = root.join("browser-profile");
    let before_gate = root.join("allow-deploy");
    let after_gate = root.join("expected-log-pairs");
    fs::create_dir_all(&auth).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("fixture.txt"), "after-go fixture").unwrap();

    if with_processes || with_keeper_wait {
        fs::write(work.join("synthetic-hot-dev-server.cjs"), include_str!("fixtures/hot-dev-server.cjs")).unwrap();
    }
    if with_keeper_bash {
        fs::write(work.join("synthetic-hot-bash.cjs"), include_str!("fixtures/hot-bash.cjs")).unwrap();
        if cancel_run_code {
            fs::write(work.join("track-hot-child"), "").unwrap();
        }
        if timer {
            // Complete the side effect before the timer. Replaying JS would append a second PID.
            fs::write(work.join("finish-hot-bash"), "").unwrap();
            fs::write(work.join("timer-gate.txt"), "waiting").unwrap();
        }
    }
    if busy {
        fs::write(work.join("synthetic-busy-step.cjs"), include_str!("fixtures/busy-step.cjs")).unwrap();
    }
    let mut upstream_cmd = Command::new("node");
    upstream_cmd
        .arg(harness_process::path_for_node(&bridge.join("hot-deploy-e2e-upstream.mjs")).as_os_str())
        .arg(harness_process::path_for_node(&report).as_os_str())
        .arg(harness_process::path_for_node(&new).as_os_str());
    if with_processes {
        for gate in [&before_gate, &after_gate] {
            upstream_cmd.arg(harness_process::path_for_node(gate).as_os_str());
        }
    }
    if with_child {
        upstream_cmd
            .arg(if busy {
                "--busy-children"
            } else if thinking {
                "--thinking-child"
            } else if background {
                "--background-child"
            } else {
                "--child"
            })
            .arg(harness_process::path_for_node(&after_gate).as_os_str());
    }
    if with_refresh {
        upstream_cmd.arg("--bridge-refresh");
    }
    if with_approval {
        upstream_cmd.arg("--approval");
    }
    if with_keeper_wait {
        upstream_cmd.arg("--keeper-wait");
    }
    if with_keeper_bash {
        upstream_cmd.arg(if cancel_run_code {
            "--cancel-keeper-runcode"
        } else if timer {
            "--timer-keeper-runcode"
        } else if with_keeper_run_code {
            "--keeper-runcode"
        } else {
            "--keeper-bash"
        });
    }
    let mut upstream = ChildGuard(upstream_cmd.stdout(Stdio::piped()).spawn().unwrap());
    let mut origin = String::new();
    BufReader::new(upstream.0.stdout.take().unwrap()).read_line(&mut origin).unwrap();
    let origin = origin.trim();
    assert!(origin.starts_with("http://127.0.0.1:"));

    // The production bridge deliberately discards inherited Anthropic auth and
    // endpoint env. The locked SDK loads project settings for this isolated cwd;
    // use that real path without changing the provider's production launcher.
    let project = work.join(".claude");
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("settings.json"),
        json!({"env":{"ANTHROPIC_BASE_URL": origin, "ANTHROPIC_API_KEY": KEY}}).to_string(),
    )
    .unwrap();

    let mut config = AppConfig::default();
    config.providers = vec![ProviderConfig {
        id: "claude-bridge".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://claude-bridge".into(),
        api_key_env: String::new(),
        models: vec!["claude-haiku-5-5".into()],
        ..Default::default()
    }];
    for tier in [&mut config.tiers.low, &mut config.tiers.med, &mut config.tiers.high, &mut config.tiers.xhigh] {
        tier.primary.provider_id = "claude-bridge".into();
        tier.primary.model_id = "claude-haiku-5-5".into();
    }
    let mut config = serde_json::to_value(config).unwrap();
    config["schema_version"] = json!(AppConfig::CURRENT_SCHEMA_VERSION);
    let cfg = auth.join("config.json");
    fs::write(&cfg, config.to_string()).unwrap();

    let port = free_port();
    let http = format!("http://127.0.0.1:{port}");
    #[cfg(windows)]
    let endpoint = format!(r"\\.\pipe\minar-hot-e2e-{}", root.file_name().unwrap().to_string_lossy());
    #[cfg(unix)]
    let pipe_dir = tempfile::tempdir().unwrap(); // Unix socket names have a short OS limit.
    #[cfg(unix)]
    let endpoint = pipe_dir.path().join("keeper.sock").to_string_lossy().into_owned();

    let mut keeper_command = Command::new(HARNESS);
    for (key, _) in env::vars() {
        let upper = key.to_ascii_uppercase();
        if upper.starts_with("ANTHROPIC_")
            || upper.starts_with("CLAUDE_CODE_")
            || upper.ends_with("_PROXY")
            || upper == "CLAUDE_CONFIG_DIR"
        {
            keeper_command.env_remove(key);
        }
    }
    let mut keeper = ChildGuard(
        keeper_command
            .args(["keeper", "run", &endpoint, "--brain"])
            .arg(&old)
            .args(["--", "--data-dir"])
            .arg(&data)
            .arg("--auth-dir")
            .arg(&auth)
            .arg("--config")
            .arg(&cfg)
            .args(["--port", &port.to_string(), "--no-open"])
            .env_remove("HARNESS_RUN_CODE_RUNNER")
            .env("HARNESS_BROWSER_PROFILE", &profile)
            .env("HOME", harness_process::path_for_node(&home).as_os_str())
            // 空的用户目录里 AGY 是没登录的，别去碰真的那个 / Under an empty home AGY is signed out: keep the real one out of this.
            .env("HARNESS_AGY_BIN", home.join("no-agy.exe"))
            .env("USERPROFILE", harness_process::path_for_node(&home).as_os_str())
            .env("CLAUDE_CONFIG_DIR", harness_process::path_for_node(&home.join("claude")).as_os_str())
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("DISABLE_TELEMETRY", "1")
            .env("DISABLE_ERROR_REPORTING", "1")
            // This scripted fixture calls classic tools directly, without a
            // preliminary ToolSearch round trip.
            .env("ENABLE_TOOL_SEARCH", "false")
            .env("NO_PROXY", "127.0.0.1")
            .env("HARNESS_LIVE_SMOKE", "0")
            .spawn()
            .unwrap(),
    );
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(3)).build().unwrap();
    let start = Instant::now() + Duration::from_secs(40);
    let old_pid = loop {
        if client.get(format!("{http}/healthz")).send().await.is_ok_and(|r| r.status().is_success()) {
            let state = keeper_status(&endpoint);
            if state["brain_commit"] == OLD {
                if let Some(pid) = state["brain_pid"].as_u64() {
                    break pid;
                }
            }
        }
        assert!(keeper.0.try_wait().unwrap().is_none(), "keeper exited before opening the isolated test listener");
        assert!(Instant::now() < start, "old brain did not come up");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let key = fs::read_to_string(auth.join("auth.key")).unwrap();
    let resp = client
        .post(format!("{http}/auth/pair/consume"))
        .header("origin", &http)
        .header("content-type", "application/json")
        .body(json!({"code_or_token":key.trim(),"label":"synthetic hot deploy","client_kind":"web"}).to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let cookie = resp.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
    let mut ws = connect(port, &http, cookie, "hot-deploy-synthetic-old").await;
    let policy_id =
        if with_processes || with_keeper_wait || with_child || with_keeper_bash { "auto_approve" } else { "default" };
    let session = rpc(&mut ws, "session", "session.create",
        json!({"workspace_path":work,"title":"Synthetic hot deploy","baseline_tier":"low","policy_id":policy_id,
            "features_override":{"tool_surface_mode":"classic_tools","enable_browser":with_processes,"enable_rationale":false},
            "command":cmd("hot-new-session")})).await;
    let sid = session["session_id"].as_str().unwrap();
    // Separate observer: the generic RPC helper may consume notifications while
    // reading the turn.send reply on the command socket.
    let watch = if with_approval {
        let mut watch = connect(port, &http, cookie, "hot-deploy-permission-watcher").await;
        rpc(
            &mut watch,
            "sub",
            "event.subscribe",
            json!({"session_ids":[sid],"include_global":false,"mode":"baseline"}),
        )
        .await;
        Some(watch)
    } else {
        None
    };
    rpc(
        &mut ws,
        "send",
        "turn.send",
        json!({"session_id":sid,
        "content":[{"type":"text","text":"Test the offered deploy, then read fixture.txt."}],
        "delivery":"queue","skip_prefetch":true,"command":cmd("hot-test-turn")}),
    )
    .await;

    let permission_id = if let Some(mut watch) = watch {
        let id = tokio::time::timeout(Duration::from_secs(50), async {
            loop {
                if let Message::Text(raw) = watch.next().await.unwrap().unwrap() {
                    let msg: Value = serde_json::from_str(&raw).unwrap();
                    if msg["method"] == "event" && msg["params"]["type"] == "permission.requested" {
                        break msg["params"]["data"]["permission_id"].as_str().unwrap().to_owned();
                    }
                }
            }
        })
        .await
        .expect("old brain never asked for write approval");
        drop(watch);
        external_hot(&new, &endpoint).await;
        assert_eq!(keeper_status(&endpoint)["brain_commit"], NEW);
        assert!(!work.join("approval-witness.txt").exists(), "write ran without approval");
        ws = connect(port, &http, cookie, "hot-deploy-approval-new").await;
        let approved = rpc(
            &mut ws,
            "approve",
            "permission.reply",
            json!({"permission_id":id,"decision":"once","command":cmd("permit-one-write")}),
        )
        .await;
        assert_eq!(approved["status"], "applied", "{approved}");
        Some(id)
    } else {
        None
    };

    if with_processes {
        let before = fixture_report(&report, 3, "before_deploy").await;
        assert!(before["daemon_pid_before"].as_u64().is_some(), "{before}");
        let browser_before = chromium_pid(&profile).await;
        assert!(browser_before > 0);
        let port = fs::read_to_string(work.join("hot-dev-port.txt")).unwrap();
        let server = format!("http://127.0.0.1:{}", port.trim());
        assert_eq!(client.get(&server).send().await.unwrap().text().await.unwrap(), "synthetic dev server");
        let node_pid =
            client.get(format!("{server}/pid")).send().await.unwrap().text().await.unwrap().parse::<u64>().unwrap();
        assert!(node_pid > 0);
        fs::write(&before_gate, "").unwrap();

        // This hook is reached only once the new brain has released Claude;
        // meanwhile the daemon continuously emits numbered stdout/stderr.
        let after = fixture_report(&report, 6, "after_browser").await;
        assert_eq!(after["same_tab"], true, "{after}");
        assert_eq!(chromium_pid(&profile).await, browser_before);
        assert_eq!(
            client.get(format!("{server}/pid")).send().await.unwrap().text().await.unwrap().parse::<u64>().unwrap(),
            node_pid
        );
        let count = client
            .post(format!("{server}/freeze"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!(count >= 2, "daemon never emitted traffic before and after GO");
        let gate_tmp = after_gate.with_extension("tmp");
        fs::write(&gate_tmp, count.to_string()).unwrap();
        fs::rename(&gate_tmp, &after_gate).unwrap();
    }

    if with_keeper_wait {
        let waiting = fixture_report(&report, 2, "keeper_wait_tool").await;
        assert!(waiting["keeper_job_id"].as_str().is_some());
        let port = fs::read_to_string(work.join("hot-dev-port.txt")).unwrap();
        let server = format!("http://127.0.0.1:{}", port.trim());
        let pid = async || {
            client.get(format!("{server}/pid")).send().await.unwrap().error_for_status().unwrap().text().await.unwrap()
        };
        let expected_pid = pid().await;
        external_hot(&new, &endpoint).await;
        assert_eq!(keeper_status(&endpoint)["brain_commit"], NEW);
        assert_eq!(pid().await, expected_pid, "the keeper daemon was restarted");
        assert_eq!(
            client
                .post(format!("{server}/finish"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap(),
            "finishing original daemon"
        );
    }

    let mut bash_pid = None;
    let mut shell_child = None;
    if with_keeper_bash {
        let started = fixture_report(&report, 2, "bash_started").await;
        assert!(started["bash_job_id"].is_string());
        let witness = work.join("hot-bash-pid.txt");
        bash_pid = Some(
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let view =
                        rpc(&mut ws, "idle-bash-owner", "session.get", json!({"session_id":sid,"include":"timeline"}))
                            .await;
                    if view["summary"]["state"] == "idle"
                        && view["messages"].to_string().contains("original bash turn done")
                        && (!timer || work.join("timer-started.txt").exists())
                    {
                        if let Ok(pid) = fs::read_to_string(&witness) {
                            if let Ok(pid) = pid.trim().parse::<u32>() {
                                break pid;
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("bash did not start before the original turn ended"),
        );
        if cancel_run_code {
            shell_child = Some(
                tokio::time::timeout(Duration::from_secs(30), async {
                    loop {
                        if let Ok(pid) = fs::read_to_string(work.join("hot-bash-child-pid.txt")) {
                            if let Ok(pid) = pid.parse::<u32>() {
                                break pid;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await
                .expect("shell descendant did not start"),
            );
        }
        external_hot(&new, &endpoint).await;
        assert_eq!(keeper_status(&endpoint)["brain_commit"], NEW);
        if cancel_run_code {
            assert!(process_running(bash_pid.unwrap()));
            assert!(process_running(shell_child.unwrap()));
            ws = connect(port, &http, cookie, "hot-deploy-cancel-new").await;
            rpc(
                &mut ws,
                "cancel-turn",
                "turn.send",
                json!({"session_id":sid,
                "content":[{"type":"text","text":"Cancel the detached run_code job."}],"delivery":"queue",
                "skip_prefetch":true,"command":cmd("cancel-run-code")}),
            )
            .await;
        } else if timer {
            fs::write(work.join("timer-gate.txt"), "released").unwrap();
        } else {
            fs::write(work.join("finish-hot-bash"), "").unwrap();
        }
    }

    if with_child {
        fixture_report(&report, 2, "child_live").await;
        if background {
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let view =
                        rpc(&mut ws, "idle-parent", "session.get", json!({"session_id":sid,"include":"timeline"}))
                            .await;
                    if view["summary"]["state"] == "idle"
                        && view["messages"].to_string().contains("waiting for synthetic background child")
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("owner did not go idle before the background child was transferred");
        }
        let steps = || fs::read_to_string(work.join("busy-steps.log")).unwrap_or_default();
        if busy {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !["start A-0-0", "start B-0-0", "end C-0-1"].iter().all(|step| steps().contains(step)) {
                assert!(Instant::now() < deadline, "the children are not busy: {}", steps());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        external_hot(&new, &endpoint).await;
        assert_eq!(keeper_status(&endpoint)["brain_commit"], NEW);
        if busy {
            assert!(!steps().contains("end A-0-0") && !steps().contains("end B-0-0"), "{}", steps());
            fs::write(work.join("finish-busy-steps"), "").unwrap();
        }
        fs::write(&after_gate, "new brain serving").unwrap();
    }

    let request_count = if with_approval {
        2
    } else if cancel_run_code {
        5
    } else if with_processes {
        7
    } else if with_keeper_wait {
        4
    } else {
        3
    };
    let deadline = Instant::now() + Duration::from_secs(145);
    let (wire, serving) = loop {
        if let Ok(raw) = fs::read(&report) {
            if let Ok(wire) = serde_json::from_slice::<Value>(&raw) {
                assert!(wire["error"].is_null(), "provider script encountered an unexpected request: {wire}");
                if (with_child && wire["child_pair_finished"] == true)
                    || (!with_child && wire["requests"] == request_count)
                {
                    let serving = keeper_status(&endpoint);
                    if serving["brain_commit"] == NEW {
                        break (wire, serving);
                    }
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "expected SDK requests under a single turn not reached: {:?}, keeper={}",
            fs::read_to_string(&report).ok(),
            keeper_status(&endpoint)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(serving["brain_pid"].as_u64().is_some_and(|pid| pid != old_pid));
    assert_eq!(serving["last_brain_commit"], NEW);
    assert_eq!(serving["previous_brain_commit"], OLD);
    for (reported, expected) in
        [(serving["brain_release"].as_str(), &new), (serving["previous_brain_release"].as_str(), &old)]
    {
        assert_eq!(
            fs::canonicalize(reported.expect("status must publish staged release paths")).unwrap(),
            fs::canonicalize(expected).unwrap()
        );
    }
    if with_child {
        assert_eq!(wire["child_read_after_go"], true, "{wire}");
        if thinking {
            assert_eq!(wire["stalled_mid_message"], true, "{wire}");
            assert_eq!(wire["stalled_stream_finished"], true, "{wire}");
        }
        let tools = wire["tools"].as_array().unwrap();
        assert_eq!(tools.iter().filter(|t| **t == "mcp__harness__subagent").count(), children, "{wire}");
    }
    if busy {
        let log = fs::read_to_string(work.join("busy-steps.log")).unwrap();
        let mut steps: Vec<_> = log.lines().collect();
        steps.sort_unstable();
        steps.dedup();
        assert_eq!(steps.len(), log.lines().count(), "a command ran twice: {log}");
        let of = |what: &str| steps.iter().filter_map(|step| step.strip_prefix(what)).collect::<Vec<_>>();
        assert_eq!(of("start "), of("end "), "a command never ended: {log}");
    }
    let expected_tools = if with_child {
        None // arbitrary number of real batch boundaries before the keeper reports switched
    } else if with_approval {
        assert_eq!(wire["one_approved_result"], true, "{wire}");
        assert_eq!(fs::read_to_string(work.join("approval-witness.txt")).unwrap(), "approved after GO");
        Some(json!(["mcp__harness__write", null]))
    } else if cancel_run_code {
        Some(json!(["mcp__harness__run_code", null, "mcp__harness__job", null, null]))
    } else if with_keeper_run_code {
        Some(json!(["mcp__harness__run_code", null, null]))
    } else if with_keeper_bash {
        Some(json!(["mcp__harness__bash", null, null]))
    } else if with_keeper_wait {
        assert_eq!(wire["wait_ended_by_update"], true, "{wire}");
        assert_eq!(wire["one_keeper_wait_result"], true, "{wire}");
        Some(json!(["mcp__harness__run_code", "mcp__harness__job", "mcp__harness__job", null]))
    } else if with_processes {
        for flag in
            ["same_tab", "same_daemon_pid", "complete_daemon_logs", "catalog_has_run_code", "catalog_has_browser"]
        {
            assert_eq!(wire[flag], true, "{wire}");
        }
        Some(json!([
            "mcp__harness__run_code",
            "mcp__harness__browser",
            "mcp__harness__deploy_hot",
            "mcp__harness__read",
            "mcp__harness__browser",
            "mcp__harness__run_code",
            null
        ]))
    } else {
        Some(json!(["mcp__harness__deploy_hot", "mcp__harness__read", null]))
    };
    if let Some(expected) = expected_tools {
        assert_eq!(wire["tools"], expected);
    }
    if !with_keeper_bash {
        assert_eq!(wire["same_prefix"], true, "{wire}");
    }
    for flag in ["catalog_has_deploy", "catalog_has_read"] {
        assert_eq!(wire[flag], true, "{wire}");
    }

    if !with_approval && !with_keeper_wait && !with_child && !with_keeper_bash {
        for flag in ["second_has_queued", "second_has_verdict", "third_has_read_result"] {
            assert_eq!(wire[flag], true, "{wire}");
        }
    }

    // The old socket is gone. Wait for the successor to commit terminal
    // output before killing our isolated keeper; no fixed post-GO sleep.
    drop(ws);
    let mut ws = connect(port, &http, cookie, "hot-deploy-synthetic-new").await;
    // A hot-started brain must publish real provider status, not "checking" forever.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let listed = rpc(&mut ws, "providers", "provider.list", json!({})).await;
        let items = listed["items"].as_array().unwrap();
        if !items.is_empty() && items.iter().all(|p| p["checked_at_ms"].is_number()) {
            break;
        }
        assert!(Instant::now() < deadline, "hot-started brain never checked providers: {listed}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let session = rpc(&mut ws, "settled", "session.get", json!({"session_id":sid,"include":"timeline"})).await;
        if session["summary"]["state"] == "idle" && session["messages"].to_string().contains("hot deploy verified") {
            break;
        }
        assert!(Instant::now() < deadline, "successor did not durably finish the original turn: {session}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if with_refresh {
        let turns = || {
            fs::read_to_string(&bridge_turns)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>()
        };
        let before = turns();
        assert_eq!(before.len(), 1, "adoption must not send a second turn: {before:?}");
        assert_eq!(before[0]["version"], OLD);
        let old_bridge_pid = before[0]["pid"].as_u64().unwrap() as u32;
        assert!(process_running(old_bridge_pid), "the adopted bridge must still be alive");
        // Give the adopted query's bounded quota tail time to drain before sending a new turn.
        tokio::time::sleep(Duration::from_millis(1600)).await;
        rpc(
            &mut ws,
            "after-go",
            "turn.send",
            json!({"session_id":sid,
            "content":[{"type":"text","text":"Ask for the synthetic codeword again"}],
            "delivery":"queue","skip_prefetch":true,"command":cmd("hot-after-go")}),
        )
        .await;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let session =
                rpc(&mut ws, "refreshed", "session.get", json!({"session_id":sid,"include":"timeline"})).await;
            if session["summary"]["state"] == "idle"
                && session["messages"].to_string().contains("resumed codeword: SAPPHIRE")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "fresh bridge did not resume: {session}; report={:?}",
                fs::read_to_string(&report)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let after = turns();
        assert_eq!(after.len(), 2, "{after:?}");
        assert_eq!(after[1]["version"], NEW);
        assert_ne!(after[1]["pid"], before[0]["pid"]);
        assert!(!before[0]["native"].as_str().unwrap().is_empty());
        assert_eq!(after[1]["native"], before[0]["native"], "{after:?}");
        assert_eq!(after[1]["cacheRead"], 64, "{after:?}");
        let wire: Value = serde_json::from_str(&fs::read_to_string(&report).unwrap()).unwrap();
        assert_eq!(wire["resumed_history"], true, "{wire}");
    }
    if let Some(child) = shell_child {
        // Check before killing the keeper, so its own teardown cannot mask a leaked tree.
        assert!(!process_running(bash_pid.unwrap()), "original shell process survived job(cancel)");
        assert!(!process_running(child), "shell descendant survived job(cancel)");
    }
    drop(ws);
    drop(keeper);
    let store = Store::open(StoreConfig::new(data)).unwrap();
    let events = turn_records(&store, sid);
    if with_child {
        let related: Vec<_> = events.iter().filter(|(kind, _, _)| kind == "subagent.started").collect();
        assert_eq!(related.len(), children, "child dispatch admitted twice: {related:?}");
        let records: Vec<_> =
            related.iter().map(|(_, _, started)| check_child(&store, sid, started, background)).collect();
        if thinking {
            // No streamed delta lost or repeated across the cut, and the post-cut tool ran once.
            let texts: Vec<String> = records[0]
                .iter()
                .filter(|(kind, _, _)| kind == "message.finalized")
                .filter_map(|(_, _, payload)| {
                    let hash =
                        serde_json::from_str::<Value>(payload).ok()?["content_ref"]["blake3"].as_str()?.to_owned();
                    String::from_utf8(store.get_blob(&hash).ok()??).ok()
                })
                .collect();
            let joined = texts.join("\n");
            assert_eq!(joined.matches("thinking-part-one thinking-part-two").count(), 1, "{texts:?}");
        }
    }
    if let Some(permission_id) = permission_id {
        let events_of = |name: &str| {
            events
                .iter()
                .enumerate()
                .filter(|(_, (kind, _, _))| kind == name)
                .map(|(idx, (_, _, raw))| (idx, serde_json::from_str::<Value>(raw).unwrap()))
                .collect::<Vec<_>>()
        };
        let asked = events_of("permission.requested");
        let resolved = events_of("permission.resolved");
        let applied: Vec<_> = events_of("file.change").into_iter().filter(|(_, p)| p["phase"] == "applied").collect();
        assert_eq!((asked.len(), resolved.len(), applied.len()), (1, 1, 1), "{events:?}");
        assert_eq!(asked[0].1["permission_id"], permission_id.as_str());
        assert_eq!(resolved[0].1["permission_id"], permission_id.as_str());
        assert_eq!(resolved[0].1["decision"], "once");
        assert!(asked[0].0 < resolved[0].0 && resolved[0].0 < applied[0].0, "{events:?}");
    }
    if let Some(pid) = bash_pid {
        let id = wire["bash_job_id"].as_str().unwrap();
        let result_ref: String =
            store
                .read_with(|db| {
                    let receipt_count: u32 = db.query_row(
                "SELECT COUNT(*) FROM job_notification WHERE id=?1 AND session_id=?2 AND delivered_at IS NOT NULL",
                (format!("notif-job-{id}"), sid), |r| r.get(0))?;
                    assert_eq!(receipt_count, 1);
                    Ok(db.query_row(
                        "SELECT json_extract(result_json,'$.output_refs[0].blake3')
                FROM job WHERE id=?1 AND session_id=?2 AND state=?3",
                        (id, sid, if cancel_run_code { "cancelled" } else { "succeeded" }),
                        |r| r.get(0),
                    )?)
                })
                .unwrap();
        let result: Value = serde_json::from_slice(&store.get_blob(&result_ref).unwrap().unwrap()).unwrap();
        if !cancel_run_code {
            let output = if with_keeper_run_code {
                assert_eq!(result["ok"], true);
                assert_eq!(result["value"]["code"], 0);
                assert!(result["value"]["witness"].as_str().unwrap().contains("after-go fixture"));
                &result["value"]
            } else {
                assert_eq!(result["job_id"], id);
                &result
            };
            assert_eq!(output["stdout"], format!("before:{pid}\nafter:{pid}\n"));
            assert_eq!(output["stderr"], "before-err\nafter-err\n");
        }
        assert_eq!(fs::read_to_string(work.join("hot-bash-pid.txt")).unwrap(), format!("{pid}\n"));
    }
    let started: Vec<_> = events.iter().filter(|(kind, _, _)| kind == "run.started").collect();
    let finished: Vec<_> = events.iter().filter(|(kind, _, _)| kind == "run.finished").collect();
    let expected_runs = if cancel_run_code {
        3
    } else if background || with_keeper_bash || with_refresh {
        2
    } else {
        1
    }; // dispatch turn + exactly one owner notification
    if busy {
        // Notices that arrive together share one turn.
        assert!((2..=1 + children).contains(&started.len()), "{events:?}");
    } else {
        assert_eq!(started.len(), expected_runs, "{events:?}");
    }
    assert_eq!(finished.len(), started.len(), "{events:?}");
    for (begin, end) in started.iter().zip(&finished) {
        assert_eq!(begin.1, end.1);
    }
    assert!(events.iter().any(|(_, _, payload)| payload.contains("hot deploy verified")));
    assert!(!events.iter().any(|(kind, _, _)| kind == "run.failed" || kind == "run.cancelled"));
}
