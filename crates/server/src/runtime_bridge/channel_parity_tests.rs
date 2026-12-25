//! Every channel offers the tools of the Claude Agent SDK: the same names, texts and arguments. The sessions below run a
//! real turn on each channel, and what the model gets there is compared tool by tool. No channel may differ.

use super::agy_tests::{agy_init_line, agy_result_line, install_agy, AgyMock};
use super::test_support::{command, Fixture};
use super::*;
use harness_providers::{ClaudeBridgeConfig, ClaudeChannel};
use harness_types::features::ToolSurfaceMode;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;

mod continuation;
mod deploy;
mod images;
mod ledger;
mod new_window;
mod rule;
mod team;
mod windows;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Channel {
    ClaudeSdk,
    ClaudeInteractive,
    AgyCli,
    AgyGateway,
    Anthropic,
    Responses,
    Chat,
    ChatGpt,
}

use Channel::*;

const OTHERS: &[Channel] = &[ClaudeInteractive, AgyCli, AgyGateway, Anthropic, Responses, Chat, ChatGpt];

/// One set of switches that the sessions of a comparison share.
struct Case {
    name: &'static str,
    features: HarnessFeatures,
    ultra: bool,
}

/// A tool as the model sees it.
#[derive(PartialEq)]
struct Offered {
    description: String,
    arguments: Value,
}

type Tools = BTreeMap<String, Offered>;

fn by_name(tools: &[Value]) -> Tools {
    let offered = |tool: &Value| Offered {
        description: tool["description"].as_str().unwrap_or_default().to_owned(),
        arguments: tool.get("inputSchema").unwrap_or(&tool["parameters"]).clone(),
    };
    let named: Tools = tools.iter().map(|tool| (tool["name"].as_str().unwrap().to_owned(), offered(tool))).collect();
    assert_eq!(named.len(), tools.len(), "a tool is offered twice");
    named
}

/// Where two JSON documents differ, as paths.
fn json_differences(path: &str, baseline: &Value, other: &Value, found: &mut Vec<String>) {
    match (baseline, other) {
        (Value::Object(a), Value::Object(b)) => {
            for (key, value) in a {
                match b.get(key) {
                    Some(there) => json_differences(&format!("{path}/{key}"), value, there, found),
                    None => found.push(format!("{path}/{key} is missing")),
                }
            }
            found.extend(b.keys().filter(|key| !a.contains_key(*key)).map(|key| format!("{path}/{key} is added")));
        }
        _ if baseline != other => found.push(format!("{path} differs")),
        _ => {}
    }
}

fn differences(baseline: &Tools, other: &Tools) -> Vec<String> {
    let mut found = Vec::new();
    for (name, tool) in baseline {
        let Some(there) = other.get(name) else {
            found.push(format!("{name} is missing"));
            continue;
        };
        if tool.description != there.description {
            found.push(format!("{name}: description differs"));
        }
        json_differences(&format!("{name}: "), &tool.arguments, &there.arguments, &mut found);
    }
    found.extend(other.keys().filter(|name| !baseline.contains_key(*name)).map(|name| format!("{name} is added")));
    found
}

fn claude_channel(channel: Channel) -> ClaudeChannel {
    match channel {
        ClaudeInteractive => ClaudeChannel::InteractiveCli,
        _ => ClaudeChannel::Sdk,
    }
}

/// A bridge on this channel that runs the script in a directory.
fn scripted(channel: Channel, dir: &Path) -> Arc<ClaudeBridge> {
    let bridge = ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(dir.join("model.mjs")),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    });
    bridge.set_channel(claude_channel(channel));
    Arc::new(bridge)
}

/// What the gateway of AGY answers to a request of `input_tokens`.
fn gateway_answer(parts: Value, input_tokens: u64) -> Value {
    let content = json!({"role": "model", "parts": parts});
    let usage = json!({"promptTokenCount": input_tokens, "candidatesTokenCount": 3});
    json!({"candidates": [{"content": content, "finishReason": "STOP"}], "usageMetadata": usage})
}

/// The model of the sessions on this channel, with its provider.
fn model_of(channel: Channel) -> &'static str {
    match channel {
        ClaudeSdk | ClaudeInteractive => "claude/claude-opus-5-5",
        AgyCli | AgyGateway => "agy/gemini-4-hydrogen-low",
        Anthropic => "anthropic/claude-opus-5-5",
        Responses => "responses/claude-opus-5-5",
        Chat => "chat/claude-opus-5-5",
        ChatGpt => "subscription/claude-opus-5-5",
    }
}

/// The service with one provider for each channel. No request leaves the machine, and no bridge process starts.
struct Channels {
    f: Fixture,
    agy: Arc<AgyMock>,
    gateway: tokio::task::JoinHandle<()>,
    /// The requests that the gateway of AGY got.
    gateway_got: Arc<Mutex<Vec<String>>>,
    /// What it answers next. Without an entry it says "ok".
    gateway_says: Arc<Mutex<VecDeque<Value>>>,
}

impl Channels {
    async fn new() -> Self {
        let f = Fixture::new();
        let registry = &f.service.registry;
        let agy = Arc::new(AgyMock::new());
        install_agy(registry, agy.clone());
        for (id, kind) in [
            ("claude", "claude-bridge"),
            ("anthropic", "anthropic"),
            ("responses", "responses"),
            ("chat", "chat_completions"),
            ("subscription", "chatgpt"),
        ] {
            registry.register(ProviderEntry {
                id: id.into(),
                kind: kind.into(),
                base_url: String::new(),
                models: vec!["claude-opus-5-5".into()],
                has_key: true,
                provider: (id != "claude").then(|| f.model.clone() as Arc<dyn RequestProvider>),
            });
        }
        let gateway_got = Arc::new(Mutex::new(Vec::new()));
        let gateway_says = Arc::new(Mutex::new(VecDeque::new()));
        let (got, says) = (gateway_got.clone(), gateway_says.clone());
        let replies = axum::Router::new().fallback(move |request: String| {
            got.lock().unwrap().push(request);
            let answer = says.lock().unwrap().pop_front().unwrap_or_else(|| gateway_answer(json!([{"text": "ok"}]), 0));
            let answer = format!("data: {answer}\n\n");
            async move { ([("content-type", "text/event-stream")], answer) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        registry.set_agy_gateway_url(format!("http://{}", listener.local_addr().unwrap()));
        let gateway = tokio::spawn(async move { axum::serve(listener, replies).await.unwrap() });
        registry.bridge_mcp().set_hot_deployer(|_, _| Box::pin(async { Err("not in this test".into()) }));
        Self { f, agy, gateway, gateway_got, gateway_says }
    }

    fn use_claude(&self, channel: Channel) {
        let bridge = ClaudeBridge::new(ClaudeBridgeConfig {
            node_bin: Some("no-such-node".into()),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        });
        bridge.set_channel(claude_channel(channel));
        self.f.service.registry.set_claude_bridge(Arc::new(bridge));
    }

    /// Claude on this channel with a bridge that runs `script`, in a directory of its own.
    fn use_script(&self, channel: Channel, dir: &Path, script: &str) -> Arc<ClaudeBridge> {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("model.mjs"), script).unwrap();
        let bridge = scripted(channel, dir);
        self.f.service.registry.set_claude_bridge(bridge.clone());
        bridge
    }

    /// A new session that lets its window change inside a turn, or only between two.
    async fn open_with(&self, channel: Channel, name: &str, in_turn: bool) -> String {
        let sid = self.open(channel, name, false).await;
        let switch = json!({"scope": "session", "id": sid, "patch": {"enable_in_turn_handoff": in_turn}});
        self.f.service.features_set(&self.f.admin, command(&format!("{sid}-switch"), switch)).await.unwrap();
        sid
    }

    /// A new session on this channel. It takes the switches of the machine.
    async fn open(&self, channel: Channel, name: &str, ultra: bool) -> String {
        let f = &self.f;
        let id = format!("{name}-{channel:?}");
        let session = json!({"workspace_id": "isolated", "explicit_model": model_of(channel), "ultra": ultra});
        let created = f.service.session_create(&f.admin, command(&id, session)).unwrap();
        let sid = created["session_id"].as_str().unwrap().to_owned();
        if channel == AgyGateway {
            let gateway = json!({"scope": "session", "id": sid, "patch": {"agy_gateway": true}});
            f.service.features_set(&f.admin, command(&format!("{id}-gateway"), gateway)).await.unwrap();
        }
        sid
    }

    /// All that the model got in its last request on this channel. The scripts of Claude write their turns down in `dir`.
    fn last_got(&self, channel: Channel, dir: &Path) -> String {
        match channel {
            ClaudeSdk | ClaudeInteractive => {
                std::fs::read_to_string(dir.join("turns.jsonl")).unwrap().lines().last().unwrap().to_owned()
            }
            AgyCli => self.agy.stdin.lock().unwrap().last().unwrap().clone(),
            AgyGateway => self.gateway_got.lock().unwrap().last().unwrap().clone(),
            _ => serde_json::to_string(self.f.model.requests.lock().unwrap().last().unwrap()).unwrap(),
        }
    }

    /// The list of tools that the model gets in the next turn of a session.
    async fn turn(&self, channel: Channel, sid: &str) -> Vec<Value> {
        let f = &self.f;
        let registry = &f.service.registry;
        match channel {
            ClaudeSdk | ClaudeInteractive => self.use_claude(channel),
            AgyCli => self.agy.push(vec![agy_init_line(sid), agy_result_line(sid, "ok")], Duration::ZERO),
            _ => {}
        }
        registry.cache_keepalive.parents.lock().unwrap().remove(sid);
        let runs = f.events(sid, "run.finished").len();
        let turn = json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "hello"}]});
        f.service.turn_send(&f.admin, command(&format!("{sid}-{runs}"), turn)).await.unwrap();
        if channel == AgyCli {
            f.runs_finish(sid, runs + 1).await;
            return registry.bridge_mcp().last_catalog(sid);
        }
        let sent = || registry.cache_keepalive.parents.lock().unwrap().get(sid).cloned();
        let snapshot = f.until("the request of the turn", sent).await;
        match snapshot.catalog {
            Some(catalog) => catalog.tools.to_vec(),
            None => snapshot.tools_schema["tools"].as_array().unwrap().clone(),
        }
    }

    /// What the model of a new session gets in its first turn on this channel.
    async fn offered(&self, channel: Channel, case: &Case) -> Tools {
        let sid = self.open(channel, case.name, case.ultra).await;
        by_name(&self.turn(channel, &sid).await)
    }
}

fn cases(mode: ToolSurfaceMode) -> Vec<Case> {
    let plain = HarnessFeatures { tool_surface_mode: mode, ..HarnessFeatures::default() };
    let switches: [(&'static str, fn(&mut HarnessFeatures)); 12] = [
        ("defaults", |_| ()),
        ("browser", |f| f.enable_browser = !f.enable_browser),
        ("verify", |f| f.targeted_verify = true),
        ("proof", |f| f.proof_carrying_patch = true),
        ("traces", |f| f.trace_bundling = true),
        ("receipts", |f| f.receipt_facts = true),
        ("edit by string", |f| f.edit_by_string = true),
        ("no subagents", |f| f.enable_subagents = false),
        ("no handoff", |f| f.enable_skeletal_handoff = false),
        ("no handoff in a turn", |f| f.enable_in_turn_handoff = false),
        ("mistake notes", |f| f.enable_mistake_notes = true),
        ("numbered notes", |f| f.numbered_experience = true),
    ];
    let mut cases = Vec::from(switches.map(|(name, switch)| {
        let mut features = plain.clone();
        switch(&mut features);
        Case { name, features, ultra: false }
    }));
    cases.push(Case { name: "ultra", features: plain, ultra: true });
    cases
}

async fn compare(mode: ToolSurfaceMode) {
    let channels = Channels::new().await;
    let mut wrong: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for case in cases(mode) {
        // New sessions take the switches of the machine.
        let mut switches = json!(case.features);
        switches["enable_mistake_notes"] = json!(case.features.enable_mistake_notes);
        switches["numbered_experience"] = json!(case.features.numbered_experience);
        let machine = json!({"scope": "machine", "patch": switches});
        let f = &channels.f;
        f.service.features_set(&f.admin, command(&format!("{}-machine", case.name), machine)).await.unwrap();
        let baseline = channels.offered(ClaudeSdk, &case).await;
        for channel in OTHERS.iter().copied() {
            for difference in differences(&baseline, &channels.offered(channel, &case).await) {
                wrong.entry(format!("{channel:?}: {difference}")).or_default().push(case.name);
            }
        }
    }
    channels.gateway.abort();
    let lines: Vec<_> = wrong.iter().map(|(line, cases)| format!("{line} [{}]", cases.join(", "))).collect();
    assert!(lines.is_empty(), "{} wrong lines:\n{}", lines.len(), lines.join("\n"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_channel_offers_the_compact_tools_of_the_claude_sdk() {
    compare(ToolSurfaceMode::Compact2).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_channel_offers_the_classic_tools_of_the_claude_sdk() {
    compare(ToolSurfaceMode::ClassicTools).await;
}
