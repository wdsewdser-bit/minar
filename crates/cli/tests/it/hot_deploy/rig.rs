//! Two releases, a keeper that runs the old one, a model that plays a script, and one session.

use std::fs;
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use harness_cli::config::{AppConfig, ProviderConfig};
use harness_process::path_for_node;
use serde_json::{json, Value};
use tempfile::TempDir;

use super::records::Records;
use crate::support::{command, connect_ws, free_port, hello, local, pair_web, Chat, ChildGuard};

pub const OLD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
pub const NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const KEY: &str = "sk-ant-minar-synthetic-not-a-secret";
const HARNESS: &str = env!("CARGO_BIN_EXE_harness");
/// Only a hang takes this long. A switch takes seconds, on a busy computer a minute.
const LIMIT: Duration = Duration::from_secs(240);

/// The old and the new release, both from this source tree.
pub struct Releases {
    pub old: PathBuf,
    pub new: PathBuf,
    root: TempDir,
}

/// What a test plays.
pub struct Play<'a> {
    /// The name of a script in provider.mjs.
    pub script: &'a str,
    /// What the session may do without asking.
    pub policy: &'a str,
    pub browser: bool,
    /// More files in the workspace: name and text.
    pub files: &'a [(&'a str, &'a str)],
}

impl Default for Play<'_> {
    fn default() -> Self {
        Self { script: "", policy: "auto_approve", browser: false, files: &[] }
    }
}

pub struct Rig {
    pub chat: Chat,
    /// The workspace of the session.
    pub work: PathBuf,
    pub browser_profile: PathBuf,
    port: u16,
    cookie: String,
    endpoint: String,
    old_server: u64,
    // Dropped in this order: the processes end before their folder is deleted.
    keeper: ChildGuard,
    _provider: ChildGuard,
    releases: Releases,
    _socket: Option<TempDir>,
}

impl Releases {
    pub fn stage() -> Self {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        let sdk = repo.join("bridge/claude/node_modules/@anthropic-ai/claude-agent-sdk");
        assert!(sdk.is_dir(), "run npm ci --include=optional in bridge/claude first");
        // Beside the program, so that the releases are hard links: node_modules alone has 350 MB.
        let root = tempfile::tempdir_in(Path::new(HARNESS).parent().unwrap()).unwrap();
        let [old, new] = [OLD, NEW].map(|commit| {
            let release = root.path().join(commit);
            fs::create_dir_all(release.join("web/dist")).unwrap();
            fs::write(release.join("web/dist/index.html"), "synthetic").unwrap();
            let hot_protocol = harness_server::runtime_bridge::HOT_HANDOFF_VERSION;
            let manifest = json!({"commit": commit, "hot_protocol": hot_protocol});
            fs::write(release.join("deploy-release.json"), manifest.to_string()).unwrap();
            let program = Path::new(HARNESS).file_name().unwrap();
            fs::hard_link(HARNESS, release.join(program)).unwrap();
            for part in ["bridge", "runners/run-code"] {
                link_tree(&repo.join(part), &release.join(part));
            }
            release
        });
        Self { old, new, root }
    }

    /// Starts the keeper with the old release, and opens a session.
    pub async fn start(self, play: Play<'_>) -> Rig {
        let root = self.root.path();
        let [auth, home, work] = ["auth", "home", "workspace"].map(|name| root.join(name));
        for dir in [&auth, &home, &work] {
            fs::create_dir(dir).unwrap();
        }
        fs::write(work.join("fixture.txt"), "after-go fixture").unwrap();
        for (name, text) in play.files {
            fs::write(work.join(name), text).unwrap();
        }
        let (provider, origin) = start_provider(play.script, root, &self.new);
        // The bridge removes every address and key of Anthropic from the environment. The settings of a project are the
        // way that stays open.
        fs::create_dir(work.join(".claude")).unwrap();
        let settings = json!({"env": {"ANTHROPIC_BASE_URL": origin, "ANTHROPIC_API_KEY": KEY}});
        fs::write(work.join(".claude/settings.json"), settings.to_string()).unwrap();
        fs::write(auth.join("config.json"), config().to_string()).unwrap();

        let port = free_port();
        let browser_profile = root.join("browser-profile");
        let (endpoint, socket) = endpoint(root);
        let mut keeper = keeper_command(&home);
        keeper.args(["keeper", "run", &endpoint, "--brain"]).arg(&self.old).arg("--");
        keeper.arg("--data-dir").arg(root.join("data")).arg("--auth-dir").arg(&auth);
        keeper.arg("--config").arg(auth.join("config.json")).args(["--port", &port.to_string(), "--no-open"]);
        keeper.env("HARNESS_BROWSER_PROFILE", &browser_profile);
        let log = fs::File::create(root.join("keeper.log")).unwrap();
        keeper.stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log);
        let mut keeper = ChildGuard(keeper.spawn().unwrap());
        let old_server = first_server(&endpoint, port, &mut keeper.0, root).await;

        let key = fs::read_to_string(auth.join("auth.key")).unwrap();
        let cookie = pair_web(local(port), key.trim(), "hot switch");
        let mut ws = connect_ws(local(port), &cookie).await;
        hello(&mut ws, "hot-switch").await;
        let session = json!({
            "workspace_path": work,
            "title": "Hot switch",
            "baseline_tier": "low",
            "policy_id": play.policy,
            "features_override": {
                "tool_surface_mode": "classic_tools",
                "enable_browser": play.browser,
                "enable_rationale": false,
            },
            "command": command(),
        });
        let chat = Chat::create_with(ws, session).await;
        Rig {
            chat,
            work,
            browser_profile,
            port,
            cookie,
            endpoint,
            old_server,
            releases: self,
            keeper,
            _provider: provider,
            _socket: socket,
        }
    }
}

impl Rig {
    pub async fn send(&mut self, prompt: &str) {
        self.chat.send_with(prompt, json!({"delivery": "queue", "skip_prefetch": true})).await;
    }

    /// Asks again and again until there is an answer.
    pub async fn until<T>(&mut self, what: &str, mut look: impl AsyncFnMut(&mut Self) -> Option<T>) -> T {
        let started = Instant::now();
        loop {
            let report = self.report();
            assert!(report["error"].is_null(), "waiting for {what}, the model saw something wrong: {report}");
            if let Some(answer) = look(self).await {
                return answer;
            }
            assert!(started.elapsed() < LIMIT, "no {what}: {report}\n{}\n{}", self.status(), log_end(self.root()));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Waits until the script has come to this place, and returns its report.
    pub async fn script_at(&mut self, place: &str) -> Value {
        self.until(place, async |rig| Some(rig.report()).filter(|report| report["place"] == place)).await
    }

    /// Lets the script go on from there.
    pub fn go_on(&self, place: &str, text: &str) {
        let gate = self.root().join(format!("gate-{place}"));
        fs::write(gate.with_extension("new"), text).unwrap();
        fs::rename(gate.with_extension("new"), gate).unwrap();
    }

    /// Replaces the release as the command line does it, and connects to the new server.
    pub async fn switch(&mut self) {
        let mut deploy = harness_process::command(HARNESS);
        deploy.args(["deploy", "--hot"]).arg(&self.releases.new).args(["--keeper-ipc", &self.endpoint]);
        let deploy = deploy.output().unwrap();
        assert!(deploy.status.success(), "{}", String::from_utf8_lossy(&deploy.stderr));
        let queued: Value = serde_json::from_slice(&deploy.stdout).unwrap();
        assert_eq!(queued["status"], "queued", "{queued}");
        let id = queued["deploy_id"].to_string();
        self.until("switch", async |rig| {
            let status = keeper_status(&rig.endpoint, &[&id]);
            match status["status"]["status"].as_str() {
                Some("switched") => Some(()),
                Some("queued") => None,
                _ => panic!("the switch failed: {status}\n{}", log_end(rig.root())),
            }
        })
        .await;
        assert_eq!(self.status()["brain_commit"], NEW);
        self.connect().await;
    }

    /// Waits until the session has nothing to do and its timeline has this text.
    pub async fn idle_after(&mut self, text: &str) {
        self.until(&format!("idle session with {text:?}"), async |rig| {
            let view = rig.chat.view("timeline").await;
            let idle = view["summary"]["state"] == "idle" && view["messages"].to_string().contains(text);
            idle.then_some(())
        })
        .await;
    }

    /// Waits for the end of the script and of its last turn, both in the new server.
    pub async fn finished(&mut self) {
        let status = self
            .until("end of the script in the new server", async |rig| {
                let status = rig.status();
                (rig.report()["finished"] == true && status["brain_commit"] == NEW).then_some(status)
            })
            .await;
        assert!(status["brain_pid"].as_u64().is_some_and(|pid| pid != self.old_server), "{status}");
        assert_eq!((&status["last_brain_commit"], &status["previous_brain_commit"]), (&json!(NEW), &json!(OLD)));
        for (field, release) in [("brain_release", &self.releases.new), ("previous_brain_release", &self.releases.old)]
        {
            let reported = status[field].as_str().unwrap_or_else(|| panic!("no {field}: {status}"));
            assert_eq!(fs::canonicalize(reported).unwrap(), fs::canonicalize(release).unwrap());
        }
        self.connect().await;
        self.until("check of the providers by the new server", async |rig| {
            let list = rig.chat.call("provider.list", json!({})).await;
            let providers = list["items"].as_array().unwrap();
            let checked = !providers.is_empty() && providers.iter().all(|one| one["checked_at_ms"].is_number());
            checked.then_some(())
        })
        .await;
        self.idle_after("hot deploy verified").await;
    }

    /// Stops the keeper with its server, and reads what they left.
    pub fn end(self) -> Records {
        let report = self.report();
        assert!(report["error"].is_null(), "{report}");
        let Self { chat, releases, keeper, .. } = self;
        let Chat { ws, session_id, .. } = chat;
        drop(ws);
        drop(keeper);
        Records::read(releases.root, session_id)
    }

    /// The number of a program from a file that it wrote, once it is there.
    pub fn pid_in(&self, file: &str) -> Option<u32> {
        fs::read_to_string(self.work.join(file)).ok()?.trim().parse().ok()
    }

    fn root(&self) -> &Path {
        self.releases.root.path()
    }

    async fn connect(&mut self) {
        let mut ws = connect_ws(local(self.port), &self.cookie).await;
        hello(&mut ws, "hot-switch").await;
        self.chat = Chat::follow(ws, &self.chat.session_id, None).await;
    }

    /// What provider.mjs says.
    fn report(&self) -> Value {
        let report = fs::read(self.root().join("report.json")).ok();
        report.and_then(|report| serde_json::from_slice(&report).ok()).unwrap_or(Value::Null)
    }

    fn status(&self) -> Value {
        keeper_status(&self.endpoint, &[])
    }
}

/// Copies a directory as hard links.
fn link_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let (from, to) = entry.map(|entry| (entry.path(), to.join(entry.file_name()))).unwrap();
        // Not the type of the entry: in a git worktree node_modules may be a link to the one of another checkout.
        if from.is_dir() {
            link_tree(&from, &to);
        } else if fs::hard_link(&from, &to).is_err() {
            fs::copy(from, to).unwrap();
        }
    }
}

/// Starts provider.mjs, and returns its address.
fn start_provider(script: &str, root: &Path, new: &Path) -> (ChildGuard, String) {
    let mut node = harness_process::command(harness_process::node_bin());
    node.arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/hot_deploy/provider.mjs")).arg(script);
    node.args([path_for_node(root).as_os_str(), path_for_node(new).as_os_str()]);
    let mut provider = ChildGuard(node.stdout(Stdio::piped()).spawn().unwrap());
    let mut origin = String::new();
    BufReader::new(provider.0.stdout.take().unwrap()).read_line(&mut origin).unwrap();
    assert!(origin.starts_with("http://127.0.0.1:"), "no address of the provider: {origin}");
    (provider, origin.trim().to_owned())
}

/// All tiers use the bridge of Claude Code.
fn config() -> Value {
    let mut config = AppConfig {
        providers: vec![ProviderConfig {
            id: "claude-bridge".into(),
            kind: "claude-bridge".into(),
            base_url: "cli://claude-bridge".into(),
            models: vec!["claude-haiku-5-5".into()],
            ..Default::default()
        }],
        ..Default::default()
    };
    for tier in [&mut config.tiers.low, &mut config.tiers.med, &mut config.tiers.high, &mut config.tiers.xhigh] {
        tier.primary.provider_id = "claude-bridge".into();
        tier.primary.model_id = "claude-haiku-5-5".into();
        tier.fallback = None;
    }
    let mut config = serde_json::to_value(config).unwrap();
    config["schema_version"] = json!(AppConfig::CURRENT_SCHEMA_VERSION);
    config
}

/// The address of the keeper, and the directory of its socket: the path of a socket must be short.
fn endpoint(root: &Path) -> (String, Option<TempDir>) {
    if cfg!(windows) {
        return (format!(r"\\.\pipe\minar-hot-{}", root.file_name().unwrap().to_string_lossy()), None);
    }
    let dir = tempfile::tempdir().unwrap();
    (dir.path().join("keeper.sock").to_string_lossy().into_owned(), Some(dir))
}

/// The program with an empty home directory, without the login and the settings of whoever runs the test.
fn keeper_command(home: &Path) -> Command {
    let mut keeper = harness_process::command(HARNESS);
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        if ["ANTHROPIC_", "CLAUDE_CODE_"].iter().any(|prefix| upper.starts_with(prefix)) || upper.ends_with("_PROXY") {
            keeper.env_remove(name);
        }
    }
    keeper.env_remove("HARNESS_RUN_CODE_RUNNER").env("HARNESS_LIVE_SMOKE", "0").env("NO_PROXY", "127.0.0.1");
    keeper.env("HOME", path_for_node(home).as_os_str()).env("USERPROFILE", path_for_node(home).as_os_str());
    keeper.env("CLAUDE_CONFIG_DIR", path_for_node(&home.join("claude")).as_os_str());
    // Not the real AGY of this computer.
    keeper.env("HARNESS_AGY_BIN", home.join("no-agy"));
    for quiet in ["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "DISABLE_TELEMETRY", "DISABLE_ERROR_REPORTING"] {
        keeper.env(quiet, "1");
    }
    // The scripts call the tools at once, without a search for them.
    keeper.env("ENABLE_TOOL_SEARCH", "false");
    keeper
}

/// Waits until the server of the old release listens, and returns its process.
async fn first_server(endpoint: &str, port: u16, keeper: &mut Child, root: &Path) -> u64 {
    let started = Instant::now();
    loop {
        if TcpStream::connect(local(port)).is_ok() {
            let status = keeper_status(endpoint, &[]);
            if let Some(pid) = status["brain_pid"].as_u64().filter(|_| status["brain_commit"] == OLD) {
                return pid;
            }
        }
        assert!(keeper.try_wait().unwrap().is_none(), "the keeper ended:\n{}", log_end(root));
        assert!(started.elapsed() < LIMIT, "the old server did not start:\n{}", log_end(root));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What the keeper says of itself, or of one deployment.
fn keeper_status(endpoint: &str, deployment: &[&str]) -> Value {
    let status = harness_process::command(HARNESS).args(["keeper", "status", endpoint]).args(deployment).output();
    serde_json::from_slice(&status.unwrap().stdout).unwrap_or(Value::Null)
}

/// The last lines of the keeper and its servers.
fn log_end(root: &Path) -> String {
    let log = String::from_utf8_lossy(&fs::read(root.join("keeper.log")).unwrap()).into_owned();
    let lines: Vec<_> = log.lines().collect();
    lines[lines.len().saturating_sub(40)..].join("\n")
}
