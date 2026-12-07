//! Real keeper + two brain processes + locked SDK, but a loopback scripted provider.
use futures_util::{SinkExt, StreamExt};
use harness_cli::config::{AppConfig, ProviderConfig};
use harness_store::{Store, StoreConfig};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{BufRead, BufReader},
    net::TcpListener,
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
        if entry.file_type().unwrap().is_dir() {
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
        json!({"commit":label,"hot_protocol":harness_server::runtime_bridge::HOT_HANDOFF_VERSION})
            .to_string(),
    )
    .unwrap();
    let exe = release.join(if cfg!(windows) {
        "harness.exe"
    } else {
        "harness"
    });
    if fs::hard_link(HARNESS, &exe).is_err() {
        fs::copy(HARNESS, &exe).unwrap();
    }
    for part in ["claude", "mcp"] {
        copy_tree(
            &repo.join("bridge").join(part),
            &release.join("bridge").join(part),
        );
    }
    copy_tree(
        &repo.join("runners/run-code"),
        &release.join("runners/run-code"),
    );
    release
}

async fn rpc(ws: &mut Ws, id: &str, method: &str, params: Value) -> Value {
    ws.send(Message::Text(
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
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
    let output = Command::new(HARNESS)
        .args(["keeper", "status", endpoint])
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
}

async fn connect(port: u16, http: &str, cookie: &str, instance: &str) -> Ws {
    let mut request = format!("ws://127.0.0.1:{port}/rpc")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Origin", http.parse().unwrap());
    request
        .headers_mut()
        .insert("Cookie", cookie.parse().unwrap());
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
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
            let mut stmt = conn.prepare(
                "SELECT type,run_id,payload_json FROM event WHERE stream_id=?1 ORDER BY seq",
            )?;
            let rows = stmt
                .query_map([sid], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .unwrap()
}

async fn fixture_report(report: &Path, expected_requests: u64, gate: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(50), async {
        loop {
            if let Ok(raw) = fs::read(report) {
                if let Ok(wire) = serde_json::from_slice::<Value>(&raw) {
                    assert!(wire["error"].is_null(), "fixture provider error: {wire}");
                    if wire["requests"] == expected_requests && wire["gate"] == gate {
                        return wire;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "missing {gate} fixture gate: {:?}",
            fs::read_to_string(report)
        )
    })
}

async fn chromium_pid(profile: &Path) -> u64 {
    let active = fs::read_to_string(profile.join("DevToolsActivePort")).unwrap();
    let mut lines = active.lines();
    let port = lines.next().unwrap().parse::<u16>().unwrap();
    let path = lines.next().unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}{path}"))
        .await
        .unwrap();
    ws.send(Message::Text(
        json!({"id": 1, "method": "SystemInfo.getProcessInfo"})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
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
    run_hot_deploy(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Node 24, bridge npm ci, and a local IPC endpoint; no real upstream calls"]
async fn hot_deploy_retains_a_busy_claude_run_across_two_brain_processes() {
    run_hot_deploy(false).await;
}

async fn run_hot_deploy(with_processes: bool) {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let bridge = repo.join("bridge/claude");
    assert!(
        bridge
            .join("node_modules/@anthropic-ai/claude-agent-sdk")
            .is_dir(),
        "Run npm ci --include=optional in bridge/claude"
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let old = stage(root, &repo, OLD);
    let new = stage(root, &repo, NEW);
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

    if with_processes {
        fs::write(
            work.join("synthetic-hot-dev-server.cjs"),
            include_str!("fixtures/hot-dev-server.cjs"),
        )
        .unwrap();
    }
    let mut upstream_cmd = Command::new("node");
    upstream_cmd
        .arg(
            harness_process::path_for_node(&bridge.join("hot-deploy-e2e-upstream.mjs")).as_os_str(),
        )
        .arg(harness_process::path_for_node(&report).as_os_str())
        .arg(harness_process::path_for_node(&new).as_os_str());
    if with_processes {
        for gate in [&before_gate, &after_gate] {
            upstream_cmd.arg(harness_process::path_for_node(gate).as_os_str());
        }
    }
    let mut upstream = ChildGuard(upstream_cmd.stdout(Stdio::piped()).spawn().unwrap());
    let mut origin = String::new();
    BufReader::new(upstream.0.stdout.take().unwrap())
        .read_line(&mut origin)
        .unwrap();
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
    }];
    for tier in [
        &mut config.tiers.low,
        &mut config.tiers.med,
        &mut config.tiers.high,
        &mut config.tiers.xhigh,
    ] {
        tier.primary.provider_id = "claude-bridge".into();
        tier.primary.model_id = "claude-haiku-5-5".into();
    }
    let mut config = serde_json::to_value(config).unwrap();
    config["schema_version"] = json!(AppConfig::CURRENT_SCHEMA_VERSION);
    let cfg = auth.join("config.json");
    fs::write(&cfg, config.to_string()).unwrap();

    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let http = format!("http://127.0.0.1:{port}");
    #[cfg(windows)]
    let endpoint = format!(
        r"\\.\pipe\minar-hot-e2e-{}",
        root.file_name().unwrap().to_string_lossy()
    );
    #[cfg(unix)]
    let endpoint = root.join("keeper.sock").to_string_lossy().into_owned();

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
            .env(
                "USERPROFILE",
                harness_process::path_for_node(&home).as_os_str(),
            )
            .env(
                "CLAUDE_CONFIG_DIR",
                harness_process::path_for_node(&home.join("claude")).as_os_str(),
            )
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
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let start = Instant::now() + Duration::from_secs(40);
    let old_pid = loop {
        if client
            .get(format!("{http}/healthz"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            let state = keeper_status(&endpoint);
            if state["brain_commit"] == OLD {
                if let Some(pid) = state["brain_pid"].as_u64() {
                    break pid;
                }
            }
        }
        assert!(
            keeper.0.try_wait().unwrap().is_none(),
            "keeper exited before opening the isolated test listener"
        );
        assert!(Instant::now() < start, "old brain did not come up");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let key = fs::read_to_string(auth.join("auth.key")).unwrap();
    let resp = client
        .post(format!("{http}/auth/pair/consume"))
        .header("origin", &http)
        .header("content-type", "application/json")
        .body(
            json!({"code_or_token":key.trim(),"label":"synthetic hot deploy","client_kind":"web"})
                .to_string(),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let cookie = resp.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let mut ws = connect(port, &http, cookie, "hot-deploy-synthetic-old").await;
    let policy_id = if with_processes {
        "auto_approve"
    } else {
        "default"
    };
    let session = rpc(&mut ws, "session", "session.create",
        json!({"workspace_path":work,"title":"Synthetic hot deploy","baseline_tier":"low","policy_id":policy_id,
            "features_override":{"tool_surface_mode":"classic_tools","enable_browser":with_processes,"enable_rationale":false},
            "command":cmd("hot-new-session")})).await;
    let sid = session["session_id"].as_str().unwrap();
    rpc(
        &mut ws,
        "send",
        "turn.send",
        json!({"session_id":sid,
        "content":[{"type":"text","text":"Test the offered deploy, then read fixture.txt."}],
        "delivery":"queue","skip_prefetch":true,"command":cmd("hot-test-turn")}),
    )
    .await;

    if with_processes {
        let before = fixture_report(&report, 3, "before_deploy").await;
        assert!(before["daemon_pid_before"].as_u64().is_some(), "{before}");
        let browser_before = chromium_pid(&profile).await;
        assert!(browser_before > 0);
        let port = fs::read_to_string(work.join("hot-dev-port.txt")).unwrap();
        let server = format!("http://127.0.0.1:{}", port.trim());
        assert_eq!(
            client
                .get(&server)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "synthetic dev server"
        );
        let node_pid = client
            .get(format!("{server}/pid"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!(node_pid > 0);
        fs::write(&before_gate, "").unwrap();

        // This hook is reached only once the new brain has released Claude;
        // meanwhile the daemon continuously emits numbered stdout/stderr.
        let after = fixture_report(&report, 6, "after_browser").await;
        assert_eq!(after["same_tab"], true, "{after}");
        assert_eq!(chromium_pid(&profile).await, browser_before);
        assert_eq!(
            client
                .get(format!("{server}/pid"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
                .parse::<u64>()
                .unwrap(),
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
        assert!(
            count >= 2,
            "daemon never emitted traffic before and after GO"
        );
        let gate_tmp = after_gate.with_extension("tmp");
        fs::write(&gate_tmp, count.to_string()).unwrap();
        fs::rename(&gate_tmp, &after_gate).unwrap();
    }

    let request_count = if with_processes { 7 } else { 3 };
    let deadline = Instant::now() + Duration::from_secs(145);
    let (wire, serving) = loop {
        if let Ok(raw) = fs::read(&report) {
            if let Ok(wire) = serde_json::from_slice::<Value>(&raw) {
                assert!(
                    wire["error"].is_null(),
                    "provider script encountered an unexpected request: {wire}"
                );
                if wire["requests"] == request_count {
                    let serving = keeper_status(&endpoint);
                    if serving["brain_commit"] == NEW {
                        break (wire, serving);
                    }
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "three SDK requests under a single turn not reached: {:?}, keeper={}",
            fs::read_to_string(&report).ok(),
            keeper_status(&endpoint)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert!(serving["brain_pid"]
        .as_u64()
        .is_some_and(|pid| pid != old_pid));
    assert_eq!(serving["last_brain_commit"], NEW);
    assert_eq!(serving["previous_brain_commit"], OLD);
    for (reported, expected) in [(serving["brain_release"].as_str(), &new),
                                 (serving["previous_brain_release"].as_str(), &old)] {
        assert_eq!(
            fs::canonicalize(reported.expect("status must publish staged release paths")).unwrap(),
            fs::canonicalize(expected).unwrap()
        );
    }
    let expected_tools = if with_processes {
        for flag in [
            "same_tab",
            "same_daemon_pid",
            "complete_daemon_logs",
            "catalog_has_run_code",
            "catalog_has_browser",
        ] {
            assert_eq!(wire[flag], true, "{wire}");
        }
        json!([
            "mcp__harness__run_code",
            "mcp__harness__browser",
            "mcp__harness__deploy_hot",
            "mcp__harness__read",
            "mcp__harness__browser",
            "mcp__harness__run_code",
            null
        ])
    } else {
        json!(["mcp__harness__deploy_hot", "mcp__harness__read", null])
    };
    assert_eq!(wire["tools"], expected_tools);
    for flag in [
        "second_has_queued",
        "second_has_verdict",
        "third_has_read_result",
        "same_prefix",
        "catalog_has_deploy",
        "catalog_has_read",
    ] {
        assert_eq!(wire[flag], true, "{wire}");
    }

    // The old socket is gone. Wait for the successor to commit terminal
    // output before killing our isolated keeper; no fixed post-GO sleep.
    drop(ws);
    let mut ws = connect(port, &http, cookie, "hot-deploy-synthetic-new").await;
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let session = rpc(
            &mut ws,
            "settled",
            "session.get",
            json!({"session_id":sid,"include":"timeline"}),
        )
        .await;
        if session["summary"]["state"] == "idle"
            && session["messages"]
                .to_string()
                .contains("hot deploy verified")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "successor did not durably finish the original turn: {session}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(ws);
    drop(keeper);
    let store = Store::open(StoreConfig::new(data)).unwrap();
    let events = turn_records(&store, sid);
    let started: Vec<_> = events
        .iter()
        .filter(|(kind, _, _)| kind == "run.started")
        .collect();
    let finished: Vec<_> = events
        .iter()
        .filter(|(kind, _, _)| kind == "run.finished")
        .collect();
    assert_eq!(started.len(), 1, "{events:?}");
    assert_eq!(finished.len(), 1, "{events:?}");
    assert_eq!(started[0].1, finished[0].1);
    assert!(events
        .iter()
        .any(|(_, _, payload)| payload.contains("hot deploy verified")));
    assert!(!events
        .iter()
        .any(|(kind, _, _)| kind == "run.failed" || kind == "run.cancelled"));
}
