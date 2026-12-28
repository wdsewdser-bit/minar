//! Fixtures for the tests of subagents; the tests are in subagent_tests/, one file per topic.

use super::test_support::{command, until, Fixture};
use super::*;
use harness_providers::{ClaudeBridge, ClaudeBridgeConfig};
use harness_types::{TokenUsage, WireRequest};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

mod anti_slump;
mod api_windows;
mod background;
mod claude_bridge;
mod claude_catalog;
mod claude_windows;
mod lifecycle;
mod main_window;
mod messages;
mod resume;
mod routing;
mod ultra;
mod ultra_api;
mod waiting_daemons;

enum ScriptAction {
    Events(Vec<ModelEvent>),
    Error(ProviderError),
    Wait(Arc<tokio::sync::Notify>, Vec<ModelEvent>),
    Hang { cancelled: Arc<AtomicBool>, started: Option<Arc<AtomicBool>> },
}

#[derive(Default)]
struct RecordingSubagentProvider {
    requests: Mutex<Vec<PreparedRequest>>,
    probe_starts: Mutex<Vec<String>>,
    low_scripts: Mutex<VecDeque<ScriptAction>>,
    med_scripts: Mutex<VecDeque<ScriptAction>>,
    high_scripts: Mutex<VecDeque<ScriptAction>>,
    last_main_prefix: Mutex<Option<(String, Vec<String>, Value)>>,
    main_cache_reads: Mutex<Vec<(String, String, u64)>>,
}

impl RecordingSubagentProvider {
    fn push_low(&self, events: Vec<ModelEvent>) {
        self.low_scripts.lock().unwrap().push_back(ScriptAction::Events(events));
    }
    fn push_med(&self, events: Vec<ModelEvent>) {
        self.med_scripts.lock().unwrap().push_back(ScriptAction::Events(events));
    }
    fn push_med_error(&self, err: ProviderError) {
        self.med_scripts.lock().unwrap().push_back(ScriptAction::Error(err));
    }
    fn push_med_hang(&self, cancelled_flag: Arc<AtomicBool>) {
        self.med_scripts.lock().unwrap().push_back(ScriptAction::Hang { cancelled: cancelled_flag, started: None });
    }
    fn push_high(&self, events: Vec<ModelEvent>) {
        self.high_scripts.lock().unwrap().push_back(ScriptAction::Events(events));
    }
    fn take_requests(&self) -> Vec<PreparedRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl RequestProvider for RecordingSubagentProvider {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities::native_api(200_000)
    }

    fn prepare(&self, request: PreparedRequest) -> std::result::Result<WireRequest, ProviderError> {
        let is_subagent = request.run_id.as_str().contains("subagent");
        let cache_read = if !is_subagent {
            let mut prev = self.last_main_prefix.lock().unwrap();
            let cur = (request.model_id.clone(), request.system_layers.clone(), request.tools_schema.clone());
            let hit = prev.as_ref().is_some_and(|p| *p == cur);
            if prev.is_none() || !hit {
                *prev = Some(cur);
            }
            let cr = if hit { 1200 } else { 0 };
            self.main_cache_reads.lock().unwrap().push((
                request.run_id.as_str().to_owned(),
                request.model_id.clone(),
                cr,
            ));
            cr
        } else {
            0
        };
        self.requests.lock().unwrap().push(request.clone());
        Ok(WireRequest {
            request_key: format!("{}:{}:{}", tier_to_str(request.tier), request.run_id.as_str(), cache_read),
            provider_id: request.provider_id,
            model_id: request.model_id,
            wire_hash: cache_read.to_string(),
            payload: json!({"tier": request.tier, "cache_read": cache_read, "fixture_sid":request.session_id}),
            without_pictures: None,
        })
    }

    fn start(
        &self,
        wire: WireRequest,
        cancel: CancellationToken,
    ) -> harness_providers::BoxFuture<std::result::Result<harness_providers::ModelStream, ProviderError>> {
        // Only the probe of a cache limits the answer. The name of the limit depends on the channel.
        let limited = ["max_tokens", "max_output_tokens"].iter().any(|limit| wire.payload.get(limit).is_some());
        if let (true, Some(sid)) = (limited, wire.payload["fixture_sid"].as_str()) {
            self.probe_starts.lock().unwrap().push(sid.to_owned());
        }
        let tier = wire.request_key.split(':').next().unwrap_or("low");
        let cache_read: u64 = wire.wire_hash.parse().unwrap_or(0);
        let action = match tier {
            "med" => self.med_scripts.lock().unwrap().pop_front(),
            "high" => self.high_scripts.lock().unwrap().pop_front(),
            _ => self.low_scripts.lock().unwrap().pop_front(),
        }
        .unwrap_or_else(|| ScriptAction::Events(vec![ModelEvent::TextDelta { text: "default-ok".into() }]));

        Box::pin(async move {
            let action = match action {
                ScriptAction::Wait(release, events) => tokio::select! {
                    _ = release.notified() => ScriptAction::Events(events),
                    _ = cancel.cancelled() => ScriptAction::Events(Vec::new()),
                },
                other => other,
            };
            match action {
                ScriptAction::Wait(..) => unreachable!(),
                ScriptAction::Error(err) => Err(err),
                ScriptAction::Hang { cancelled: flag, started } => {
                    struct CancelFlagGuard(CancellationToken, Arc<AtomicBool>);
                    impl Drop for CancelFlagGuard {
                        fn drop(&mut self) {
                            if self.0.is_cancelled() {
                                self.1.store(true, Ordering::SeqCst);
                            }
                        }
                    }
                    let guard = CancelFlagGuard(cancel.clone(), flag.clone());
                    if let Some(started) = started {
                        started.store(true, Ordering::SeqCst);
                    }
                    let s = futures_util::stream::unfold(Some((cancel, flag, guard)), |state| async move {
                        let (c, f, _g) = state?;
                        c.cancelled().await;
                        f.store(true, Ordering::SeqCst);
                        None::<(
                            std::result::Result<ModelEvent, ProviderError>,
                            Option<(CancellationToken, Arc<AtomicBool>, CancelFlagGuard)>,
                        )>
                    });
                    Ok(Box::pin(s) as harness_providers::ModelStream)
                }
                ScriptAction::Events(mut events) => {
                    events.push(ModelEvent::Usage {
                        usage: TokenUsage {
                            input_tokens: 1500,
                            output_tokens: 40,
                            cache_read_tokens: cache_read,
                            cache_write_tokens: if cache_read == 0 { 1200 } else { 0 },
                            reasoning_tokens: None,
                            cache_write_known: true,
                            cache_write_5m_tokens: None,
                            cache_write_1h_tokens: None,
                            cache_write_30m_tokens: None,
                            cache_write_12h_tokens: None,
                            quota_bucket_id: None,
                        },
                    });
                    events.push(ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None });
                    let s = futures_util::stream::iter(events.into_iter().map(Ok));
                    Ok(Box::pin(s) as harness_providers::ModelStream)
                }
            }
        })
    }
}

async fn setup_tiered_fixture(policy_id: &str) -> (Fixture, Arc<RecordingSubagentProvider>, String) {
    setup_tiered_fixture_on(Fixture::new(), policy_id).await
}

async fn setup_tiered_fixture_on(f: Fixture, policy_id: &str) -> (Fixture, Arc<RecordingSubagentProvider>, String) {
    let provider = Arc::new(RecordingSubagentProvider::default());
    f.service.registry.register(ProviderEntry {
        id: "tiered".into(),
        kind: "anthropic".into(),
        base_url: String::new(),
        models: vec!["model-low".into(), "model-med".into(), "model-high".into()],
        has_key: true,
        provider: Some(provider.clone()),
    });
    for (tier_s, model, thinking) in [
        ("low", "model-low", ThinkingLevel::Off),
        ("med", "model-med", ThinkingLevel::Medium),
        ("high", "model-high", ThinkingLevel::High),
        ("xhigh", "model-high", ThinkingLevel::XHigh),
    ] {
        f.service
            .tier_set(
                &f.admin,
                command(
                    &format!("tier-set-{tier_s}"),
                    json!({
                        "scope": "machine",
                        "tier": tier_s,
                        "primary": {
                            "provider_id": "tiered",
                            "model_id": model,
                            "default_thinking": thinking,
                        }
                    }),
                ),
            )
            .await
            .unwrap();
    }
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "create-tiered",
                json!({
                    "workspace_id": "isolated",
                    "baseline_tier": "low",
                    "policy_id": policy_id,
                    "features_override": {
                        "enable_anti_slump": true,
                        "anti_slump_mode": "subagent",
                        "enable_rationale": false,
                        "enable_prefetch": false,
                        "tool_surface_mode": "classic_tools"
                    }
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    (f, provider, sid)
}

fn tool_call_events(id: &str, name: &str, input: Value) -> Vec<ModelEvent> {
    vec![
        ModelEvent::ToolCall { call_id: CallId::new(id), name: name.into(), input },
        ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None },
    ]
}

fn override_child_window(f: &Fixture, model: &str) {
    f.service.registry.config_model_overrides.lock().unwrap().entry("tiered".into()).or_default().insert(
        model.into(),
        harness_providers::ModelCapabilityOverride { context_window: Some(4_000), ..Default::default() },
    );
    assert_eq!(f.service.registry.capabilities().model_context_window_override("tiered", model), Some(4_000));
}

fn initialize_rollover_file(f: &Fixture) {
    std::fs::write(f._dir.path().join("data/workspaces/isolated/rollover.txt"), "RECENT_TOOL_EVIDENCE").unwrap();
}

/// The start of a scripted Claude bridge: the answers to `initialize` and to every other request, a tool call through
/// the MCP endpoint, and the end of a turn. The script behind it defines `turn(p, env)`, which runs for every
/// `send_turn` with its parameters and the environment of the MCP server; `resumed` is the session that `initialize`
/// asked for.
const CLAUDE_BRIDGE_PRELUDE: &str = r#"
import readline from 'node:readline';
const emit = (x) => console.log(JSON.stringify(x));
const event = (event, data) => emit({ type: 'event', event, data });
let resumed = null;
const headers = (env) => ({ 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN });
// post gives the HTTP response of a tool call, call its body.
const post = (env, tool, args, call_id, extra = {}) => fetch(env.HARNESS_MCP_ENDPOINT, {
  method: 'POST',
  headers: { ...headers(env), ...extra },
  body: JSON.stringify({ call_id, tool, arguments: args }),
});
const call = async (...request) => (await post(...request)).json();
const reply = (session_id, uuid, content, end = {}) => {
  if (typeof content === 'string') content = [{ type: 'text', text: content }];
  event('stream_message', { type: 'assistant', session_id, uuid, message: { content } });
  event('turn_completed', { session_id, is_error: false, ...end });
  event('state_changed', { to: 'Idle' });
};
readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    resumed = p.session_id ?? null;
    emit({ type: 'response', id: r.id, ok: true, result: { state: 'Idle', selfcheck: { sdk: { available: true, resume_session_at_supported: true }, cli: { available: false }, preferred_transport: 'sdk', warnings: [] } } });
    return;
  }
  emit({ type: 'response', id: r.id, ok: true, result: { accepted: true } });
  if (r.op === 'send_turn') await turn(p, Object.values(p.mcp_servers)[0].env);
});
"#;

/// A session on a Claude bridge that runs `turn` after [`CLAUDE_BRIDGE_PRELUDE`]: tier low is claude-low and tier med
/// is claude-med, so a script tells the parent from the child by `p.model`.
async fn scripted_claude_bridge(f: &Fixture, turn: &str) -> (Arc<ClaudeBridge>, String) {
    std::fs::write(f._dir.path().join("claude-bridge.mjs"), format!("{CLAUDE_BRIDGE_PRELUDE}{turn}")).unwrap();
    let bridge = connect_claude_bridge(&f.service, f).await;
    for (tier, model, thinking) in
        [("low", "claude-low", ThinkingLevel::Off), ("med", "claude-med", ThinkingLevel::Medium)]
    {
        let primary = json!({"provider_id": "cb", "model_id": model, "default_thinking": thinking});
        let binding = json!({"scope": "machine", "tier": tier, "primary": primary});
        f.service.tier_set(&f.admin, command(&format!("cb-tier-{tier}"), binding)).await.unwrap();
    }
    let settings = json!({
        "workspace_id": "isolated",
        "baseline_tier": "low",
        "policy_id": "auto_approve",
        "features_override": {"enable_rationale": false, "enable_prefetch": false}
    });
    let created = f.service.session_create(&f.admin, command("cb-create", settings)).unwrap();
    (bridge, created["session_id"].as_str().unwrap().to_owned())
}

/// Starts the script of [`scripted_claude_bridge`] and registers it in `service` as the provider cb.
async fn connect_claude_bridge(service: &RuntimeService, f: &Fixture) -> Arc<ClaudeBridge> {
    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(f._dir.path().join("claude-bridge.mjs")),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    service.registry.set_claude_bridge(bridge.clone());
    service.registry.register(ProviderEntry {
        id: "cb".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://cb".into(),
        models: vec!["claude-low".into(), "claude-med".into()],
        has_key: true,
        provider: None,
    });
    bridge
}

async fn send(f: &Fixture, sid: &str, id: &str) {
    f.service
        .turn_send(
            &f.admin,
            command(
                id,
                json!({
                    "session_id": sid, "skip_prefetch": true,
                    "content": [{"type":"text", "text":"Work independently"}]
                }),
            ),
        )
        .await
        .unwrap();
}

fn has_tool_result(request: &PreparedRequest, id: &str, expected: &str, is_error: bool) -> bool {
    request.messages.iter().flat_map(|m| &m.blocks).any(|block| {
        matches!(block, Block::ToolResult { call_id, content, is_error: error, .. }
            if call_id.as_str() == id && content.contains(expected) && *error == is_error)
    })
}

/// The card that brings the parent a child's result. Results that are ready together share one card: it is
/// narrowed to the matching one.
fn notice(f: &Fixture, parent: &str, status: &str) -> Option<Value> {
    f.events(parent, "input.enqueued").into_iter().find_map(|mut card| {
        let jobs = card["notification"]["jobs"].as_array().cloned().unwrap_or_default();
        if let Some(job) = jobs.into_iter().find(|job| job["status"] == status) {
            card["notification"] = job;
        }
        (card["notification"]["status"] == status).then_some(card)
    })
}

/// Start the fence while the children still wait at their gates, then let them run into it.
async fn parked_manifest(old: &Arc<RuntimeService>, deploy: u64, gates: &[Arc<tokio::sync::Notify>]) -> Vec<u8> {
    let fence = {
        let old = old.clone();
        tokio::spawn(async move { old.hot_fence_manifest(deploy, &crate::HotWriteGate::default()).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    gates.iter().for_each(|gate| gate.notify_one());
    tokio::time::timeout(Duration::from_secs(30), fence).await.unwrap().unwrap().unwrap()
}

/// Waits until an input of a running child waits behind its step.
async fn input_is_queued(f: &Fixture, child: &str) {
    let actor = f.service.registry.bridge_mcp().session_actor(child).unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        while actor.snapshot().await.unwrap().pending_turns == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("an input waits behind the running step");
}
