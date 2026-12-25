//! Every channel offers the tools of the Claude Agent SDK: the same names, texts and arguments. The sessions below run a
//! real turn on each channel, and what the model gets there is compared tool by tool. A difference that stays needs an entry
//! with its reason in `ALLOWED`; an entry that nothing needs any more fails the test too.

use super::agy_tests::{agy_init_line, agy_result_line, install_agy, AgyMock};
use super::test_support::{command, Fixture};
use super::*;
use harness_providers::{ClaudeBridgeConfig, ClaudeChannel};
use harness_types::features::ToolSurfaceMode;
use std::collections::BTreeMap;
use std::path::Path;

mod ledger;
mod new_window;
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
/// The channels where this service sends the requests of the model itself.
const API: &[Channel] = &[AgyGateway, Anthropic, Responses, Chat, ChatGpt];

/// One set of switches that the sessions of a comparison share.
struct Case {
    name: &'static str,
    features: HarnessFeatures,
    ultra: bool,
}

impl Case {
    fn any(&self) -> bool {
        true
    }

    fn classic(&self) -> bool {
        self.features.tool_surface_mode == ToolSurfaceMode::ClassicTools
    }

    fn compact(&self) -> bool {
        !self.classic()
    }

    fn switches_inside_a_turn(&self) -> bool {
        self.features.changes_window_in_turn()
    }

    fn switches_only_between_turns(&self) -> bool {
        self.features.enable_skeletal_handoff && !self.features.enable_claude_in_turn_handoff
    }

    fn has_children(&self) -> bool {
        self.features.enable_subagents
    }

    fn is_ultra(&self) -> bool {
        self.ultra
    }
}

struct Allowed {
    channels: &'static [Channel],
    when: fn(&Case) -> bool,
    differences: &'static [&'static str],
    reason: &'static str,
}

const ALLOWED: &[Allowed] = &[
    Allowed {
        channels: OTHERS,
        when: Case::switches_inside_a_turn,
        differences: &["ledger_append: /properties/continue_after_turn is missing"],
        reason: "only the Claude SDK starts another turn by itself after a turn with a high context",
    },
    Allowed {
        channels: &[AgyCli, AgyGateway, Anthropic, Responses, Chat, ChatGpt],
        when: Case::switches_only_between_turns,
        differences: &["context: /properties/action/enum differs", "context: description differs"],
        reason: "only the Claude SDK has a switch that keeps a turn in its window",
    },
    Allowed {
        channels: &[ClaudeInteractive],
        when: Case::switches_inside_a_turn,
        differences: &["context: /properties/action/enum differs", "context: description differs"],
        reason: "the command line of Claude cannot change its window inside a turn",
    },
    Allowed {
        channels: API,
        when: Case::classic,
        differences: &["deploy_hot is missing", "run_code is missing"],
        reason: "the classic tools are listed twice, and only the list for the bridges has these",
    },
    Allowed {
        channels: API,
        when: Case::compact,
        differences: &["deploy_hot: description differs"],
        reason: "the tool is defined twice",
    },
    Allowed {
        channels: API,
        when: Case::any,
        differences: &["effort: /properties/duration/default is missing", "effort: description differs"],
        reason: "the bridges rewrite the definition",
    },
    Allowed {
        channels: &[ClaudeInteractive, AgyCli],
        when: Case::any,
        differences: &["deploy_hot is missing"],
        reason: "it was added for the Claude SDK only",
    },
    Allowed {
        channels: &[ClaudeInteractive, AgyCli],
        when: Case::has_children,
        differences: &["subagent: /properties/done_when is missing", "subagent: /properties/max_rollovers is missing"],
        reason: "they were added for the Claude SDK and the API only",
    },
    Allowed {
        channels: &[ClaudeInteractive, AgyCli, AgyGateway],
        when: Case::is_ultra,
        differences: &[
            "subagent: /properties/kind is missing",
            "subagent: /properties/team_card is missing",
            "team is missing",
        ],
        reason: "a session on these channels cannot lead a team",
    },
];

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

/// The service with one provider for each channel. No request leaves the machine, and no bridge process starts.
struct Channels {
    f: Fixture,
    agy: Arc<AgyMock>,
    gateway: tokio::task::JoinHandle<()>,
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
        let answer =
            json!({"candidates": [{"content": {"role": "model", "parts": [{"text": "ok"}]}, "finishReason": "STOP"}]});
        let replies = axum::Router::new().fallback(move || {
            let answer = format!("data: {answer}\n\n");
            async move { ([("content-type", "text/event-stream")], answer) }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        registry.set_agy_gateway_url(format!("http://{}", listener.local_addr().unwrap()));
        let gateway = tokio::spawn(async move { axum::serve(listener, replies).await.unwrap() });
        registry.bridge_mcp().set_hot_deployer(|_, _| Box::pin(async { Err("not in this test".into()) }));
        Self { f, agy, gateway }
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
        let file = dir.join("model.mjs");
        std::fs::write(&file, script).unwrap();
        let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
            bridge_script: Some(file),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        }));
        bridge.set_channel(claude_channel(channel));
        self.f.service.registry.set_claude_bridge(bridge.clone());
        bridge
    }

    /// A new session that lets its window change inside a turn, or only between two.
    async fn open_with(&self, channel: Channel, name: &str, in_turn: bool) -> String {
        let sid = self.open(channel, name, false).await;
        let switch = json!({"scope": "session", "id": sid, "patch": {"enable_claude_in_turn_handoff": in_turn}});
        self.f.service.features_set(&self.f.admin, command(&format!("{sid}-switch"), switch)).await.unwrap();
        sid
    }

    /// A new session on this channel. It takes the switches of the machine.
    async fn open(&self, channel: Channel, name: &str, ultra: bool) -> String {
        let f = &self.f;
        let model = match channel {
            ClaudeSdk | ClaudeInteractive => "claude/claude-opus-5-5",
            AgyCli | AgyGateway => "agy/gemini-4-hydrogen-low",
            Anthropic => "anthropic/claude-opus-5-5",
            Responses => "responses/claude-opus-5-5",
            Chat => "chat/claude-opus-5-5",
            ChatGpt => "subscription/claude-opus-5-5",
        };
        let id = format!("{name}-{channel:?}");
        let session = json!({"workspace_id": "isolated", "explicit_model": model, "ultra": ultra});
        let created = f.service.session_create(&f.admin, command(&id, session)).unwrap();
        let sid = created["session_id"].as_str().unwrap().to_owned();
        if channel == AgyGateway {
            let gateway = json!({"scope": "session", "id": sid, "patch": {"agy_gateway": true}});
            f.service.features_set(&f.admin, command(&format!("{id}-gateway"), gateway)).await.unwrap();
        }
        sid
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
    let switches: [(&'static str, fn(&mut HarnessFeatures)); 11] = [
        ("defaults", |_| ()),
        ("browser", |f| f.enable_browser = !f.enable_browser),
        ("verify", |f| f.targeted_verify = true),
        ("proof", |f| f.proof_carrying_patch = true),
        ("traces", |f| f.trace_bundling = true),
        ("receipts", |f| f.receipt_facts = true),
        ("edit by string", |f| f.edit_by_string = true),
        ("no subagents", |f| f.enable_subagents = false),
        ("no handoff", |f| f.enable_skeletal_handoff = false),
        ("no handoff in a turn", |f| f.enable_claude_in_turn_handoff = false),
        ("mistake notes", |f| f.enable_mistake_notes = true),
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
        let machine = json!({"scope": "machine", "patch": switches});
        let f = &channels.f;
        f.service.features_set(&f.admin, command(&format!("{}-machine", case.name), machine)).await.unwrap();
        let baseline = channels.offered(ClaudeSdk, &case).await;
        for channel in OTHERS.iter().copied() {
            let found = differences(&baseline, &channels.offered(channel, &case).await);
            let allowed: Vec<(&str, &str)> = ALLOWED
                .iter()
                .filter(|allowed| allowed.channels.contains(&channel) && (allowed.when)(&case))
                .flat_map(|allowed| allowed.differences.iter().map(|difference| (*difference, allowed.reason)))
                .collect();
            for difference in found.iter().filter(|found| !allowed.iter().any(|(allowed, _)| allowed == found)) {
                wrong.entry(format!("{channel:?}: {difference}")).or_default().push(case.name);
            }
            for (gone, reason) in allowed.iter().filter(|(allowed, _)| !found.iter().any(|found| found == allowed)) {
                wrong.entry(format!("{channel:?}: no longer \"{gone}\" ({reason})")).or_default().push(case.name);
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
