//! W16b 个人 P1 验收；默认仅本机替身，不访问外网。
//! Personal P1 acceptance; default tests use loopback fakes, never external networks.

use std::{
    collections::{BTreeSet, VecDeque},
    future::Future,
    io::{Read, Write},
    net::Ipv4Addr,
    net::{TcpListener, TcpStream},
    pin::Pin,
    process::{Child, Stdio},
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use futures_core::Stream;
use futures_util::{SinkExt, StreamExt};
use harness_providers::{BoxFuture, ModelStream, RequestProvider};
use harness_server::{
    auth::{load_or_create_key, now_ms, Allowlist},
    runtime_bridge::{ProviderEntry, ProviderRegistry, RuntimeService},
    Server,
};
use harness_store::{Store, StoreConfig};
use harness_types::{
    ids::{CallId, ProviderId},
    tiers::{ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget},
    ModelEvent, PreparedRequest, ProviderError, RequestCapabilities, TokenUsage, WireRequest,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};
use tokio_util::sync::CancellationToken;

type WsConn = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// 录制好的流式响应脚本 / Recorded stream script for the fake RequestProvider.
struct RecordedScript {
    chunks: Vec<ModelEvent>,
    delay_per_chunk: Duration,
}

/// 延迟逐块发射 ModelEvent 的假流 / Fake ModelStream emitting recorded chunks with a small yield.
struct RecordedModelStream {
    queue: VecDeque<ModelEvent>,
    delay: Duration,
    pending_sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl Stream for RecordedModelStream {
    type Item = Result<ModelEvent, ProviderError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(sleep) = self.pending_sleep.as_mut() {
            match sleep.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(()) => self.pending_sleep = None,
            }
        }
        match self.queue.pop_front() {
            Some(ev) => {
                if !self.queue.is_empty() && !self.delay.is_zero() {
                    self.pending_sleep = Some(Box::pin(tokio::time::sleep(self.delay)));
                }
                Poll::Ready(Some(Ok(ev)))
            }
            None => Poll::Ready(None),
        }
    }
}

/// 实现 W07 RequestProvider trait 的离线假供应商 / Offline fake provider implementing W07 RequestProvider.
struct FakeRecordedProvider {
    recorded_requests: Arc<Mutex<Vec<PreparedRequest>>>,
    scripts: Arc<Mutex<VecDeque<RecordedScript>>>,
    prefetch_scripts: Arc<Mutex<VecDeque<RecordedScript>>>,
}

impl FakeRecordedProvider {
    fn new() -> Self {
        Self {
            recorded_requests: Arc::new(Mutex::new(Vec::new())),
            scripts: Arc::new(Mutex::new(VecDeque::new())),
            prefetch_scripts: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn usage_event() -> ModelEvent {
        ModelEvent::Usage {
            usage: TokenUsage {
                input_tokens: 12,
                output_tokens: 6,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: None,
                cache_write_known: false,
                cache_write_5m_tokens: None,
                cache_write_1h_tokens: None,
                cache_write_30m_tokens: None,
                cache_write_12h_tokens: None,
                quota_bucket_id: None,
            },
        }
    }

    fn push_text_script(&self, chunks: &[&str]) {
        let mut events: Vec<ModelEvent> = chunks
            .iter()
            .map(|c| ModelEvent::TextDelta {
                text: (*c).to_owned(),
            })
            .collect();
        events.push(Self::usage_event());
        events.push(ModelEvent::Finished {
            finish_reason: "stop".to_owned(),
            native_finish_reason: Some("end_turn".to_owned()),
        });
        self.scripts
            .lock()
            .expect("scripts")
            .push_back(RecordedScript {
                chunks: events,
                delay_per_chunk: Duration::from_millis(45),
            });
    }

    fn push_events_script(&self, events: Vec<ModelEvent>, delay_per_chunk: Duration) {
        self.scripts
            .lock()
            .expect("scripts")
            .push_back(RecordedScript {
                chunks: events,
                delay_per_chunk,
            });
    }

    fn take_requests(&self) -> Vec<PreparedRequest> {
        std::mem::take(&mut *self.recorded_requests.lock().expect("requests"))
    }
}

impl RequestProvider for FakeRecordedProvider {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities {
            rewind_available: true,
            squash_strategy: harness_types::SquashStrategy::NativeArrayRewind,
            ..RequestCapabilities::default()
        }
    }

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.recorded_requests
            .lock()
            .expect("requests")
            .push(request.clone());
        let mut payload = serde_json::to_value(&request).map_err(|e| ProviderError::Protocol {
            message: e.to_string(),
        })?;
        payload["tools"] = request.tools_schema["tools"].clone();
        Ok(WireRequest {
            request_key: format!("{}:{}", request.run_id.as_str(), request.step_id.as_str()),
            provider_id: request.provider_id,
            model_id: request.model_id,
            wire_hash: "fake-wire-hash".to_owned(),
            payload,
        })
    }

    fn start(
        &self,
        request: WireRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let is_prefetch = request.request_key.starts_with("prefetch:");
        let script = if is_prefetch {
            Some(
                self.prefetch_scripts
                    .lock()
                    .expect("prefetch_scripts")
                    .pop_front()
                    .unwrap_or(RecordedScript {
                        chunks: vec![
                            ModelEvent::TextDelta {
                                text: r#"{"action":"pass"}"#.to_owned(),
                            },
                            ModelEvent::Finished {
                                finish_reason: "stop".to_owned(),
                                native_finish_reason: None,
                            },
                        ],
                        delay_per_chunk: Duration::from_millis(5),
                    }),
            )
        } else {
            self.scripts.lock().expect("scripts").pop_front()
        };
        Box::pin(async move {
            let mut s = script.unwrap_or(RecordedScript {
                chunks: vec![
                    ModelEvent::TextDelta {
                        text: "default-part1 ".to_owned(),
                    },
                    ModelEvent::TextDelta {
                        text: "default-part2".to_owned(),
                    },
                    ModelEvent::Finished {
                        finish_reason: "stop".to_owned(),
                        native_finish_reason: None,
                    },
                ],
                delay_per_chunk: Duration::from_millis(40),
            });
            // 替身只选择实际公布的工具名。/ The fake model selects names from the tools actually received on the wire.
            for event in &mut s.chunks {
                if let ModelEvent::ToolCall { name, .. } = event {
                    let advertised = request.payload["tools"].as_array().expect("request tools");
                    let selected = advertised
                        .iter()
                        .find(|t| t["name"].as_str() == Some(name.as_str()))
                        .unwrap_or_else(|| panic!("fake model attempted unadvertised tool {name}"));
                    *name = selected["name"].as_str().unwrap().to_owned();
                }
            }
            let stream: ModelStream = Box::pin(RecordedModelStream {
                queue: VecDeque::from(s.chunks),
                delay: s.delay_per_chunk,
                pending_sleep: None,
            });
            Ok(stream)
        })
    }
}

struct TestHarness {
    port: u16,
    master_token: String,
    provider: Arc<FakeRecordedProvider>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

impl TestHarness {
    async fn start_at(root: &std::path::Path, web_dist: Option<std::path::PathBuf>) -> Self {
        Self::start_with_bridge(root, web_dist, None).await
    }
    async fn start_with_bridge(
        root: &std::path::Path,
        web_dist: Option<std::path::PathBuf>,
        bridge: Option<Arc<harness_providers::ClaudeBridge>>,
    ) -> Self {
        let auth_dir = root.join("auth");
        let data_dir = root.join("data");
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let host = format!("127.0.0.1:{port}");
        let origin = format!("http://127.0.0.1:{port}");

        let store = Store::open(StoreConfig::new(data_dir)).unwrap();
        let mut server = Server::new(
            store.clone(),
            Allowlist::new(vec![host], vec![origin]).unwrap(),
        )
        .unwrap();

        let provider = Arc::new(FakeRecordedProvider::new());
        let registry = Arc::new(ProviderRegistry::new(server.dispatcher.clone()));
        registry.register(ProviderEntry {
            id: "fake".to_owned(),
            kind: if bridge.is_some() {
                "claude-bridge"
            } else {
                "anthropic"
            }
            .to_owned(),
            base_url: "http://127.0.0.1:0".to_owned(),
            models: vec![
                "model-low".to_owned(),
                "model-a".to_owned(),
                "model-b".to_owned(),
                "model-xhigh".to_owned(),
            ],
            has_key: true,
            provider: if bridge.is_some() {
                None
            } else {
                Some(Arc::clone(&provider) as Arc<dyn RequestProvider>)
            },
        });

        if let Some(bridge) = bridge {
            registry.set_claude_bridge(bridge);
        }
        let bindings = vec![
            TierBindingInfo {
                tier: Tier::Low,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("fake"),
                    model_id: "model-low".to_owned(),
                    default_thinking: ThinkingLevel::Off,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::Med,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("fake"),
                    model_id: "model-a".to_owned(),
                    default_thinking: ThinkingLevel::Medium,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::High,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("fake"),
                    model_id: "model-b".to_owned(),
                    default_thinking: ThinkingLevel::High,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::XHigh,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("fake"),
                    model_id: "model-xhigh".to_owned(),
                    default_thinking: ThinkingLevel::XHigh,
                },
                fallback: None,
            },
        ];

        let runtime = Arc::new(
            RuntimeService::new(store, server.dispatcher.clone(), registry, bindings).unwrap(),
        );
        server = server.with_runtime(runtime);
        if let Some(dist) = web_dist {
            server = server.with_web_dist(dist);
        }

        let master_token = load_or_create_key(&auth_dir).unwrap();
        server.auth.bootstrap(&master_token, now_ms()).unwrap();

        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = server
                .serve(port, async move {
                    let _ = rx.await;
                })
                .await;
        });

        // 等待本地端口就绪 / Wait for loopback listener readiness.
        for _ in 0..50 {
            if TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        Self {
            port,
            master_token,
            provider,
            shutdown: Some(tx),
        }
    }

    fn http_raw(
        &self,
        method: &str,
        path: &str,
        origin: Option<&str>,
        body: Option<&str>,
    ) -> String {
        let mut stream = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let origin_hdr = origin
            .map(|o| format!("Origin: {o}\r\n"))
            .unwrap_or_default();
        let req = match body {
            Some(b) => format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{origin_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                self.port,
                b.len()
            ),
            None => format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{origin_hdr}Connection: close\r\n\r\n",
                self.port
            ),
        };
        stream.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        resp
    }

    fn pair_web(&self, label: &str) -> String {
        let origin = format!("http://127.0.0.1:{}", self.port);
        let body = json!({
            "code_or_token": self.master_token,
            "label": label,
            "client_kind": "web",
        })
        .to_string();
        let resp = self.http_raw("POST", "/auth/pair/consume", Some(&origin), Some(&body));
        let headers = resp.split("\r\n\r\n").next().unwrap_or("");
        headers
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.eq_ignore_ascii_case("set-cookie") {
                    Some(v.trim().split(';').next()?.to_owned())
                } else {
                    None
                }
            })
            .expect("set-cookie header")
    }

    async fn connect_ws(&self, cookie: &str) -> WsConn {
        let origin = format!("http://127.0.0.1:{}", self.port);
        let url = format!("ws://127.0.0.1:{}/rpc", self.port);
        let mut req = url.into_client_request().unwrap();
        req.headers_mut()
            .insert("host", format!("127.0.0.1:{}", self.port).parse().unwrap());
        req.headers_mut().insert("origin", origin.parse().unwrap());
        req.headers_mut().insert("cookie", cookie.parse().unwrap());
        req.headers_mut()
            .insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
        let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        ws
    }
}

async fn rpc_call(ws: &mut WsConn, id: &str, method: &str, params: Value) -> (Value, Vec<Value>) {
    let frame = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string();
    ws.send(Message::Text(frame.into())).await.unwrap();
    let mut notifications = Vec::new();
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("rpc timeout")
            .expect("ws closed")
            .expect("ws error");
        let Message::Text(text) = msg else {
            continue;
        };
        let v: Value = serde_json::from_str(&text).unwrap();
        if v.get("id").and_then(Value::as_str) == Some(id) {
            return (v, notifications);
        }
        notifications.push(v);
    }
}

fn cmd_envelope(id: &str) -> Value {
    json!({
        "id": id,
        "created_at_ms": now_ms(),
    })
}

async fn init_and_sub(
    harness: &TestHarness,
    token: &str,
    inst: &str,
    workspace: &str,
    preset: &str,
) -> (WsConn, String) {
    let mut ws = harness.connect_ws(token).await;
    let (init_resp, _) = rpc_call(
        &mut ws,
        "init",
        "initialize",
        json!({
            "client": {"name": inst, "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": inst,
        }),
    )
    .await;
    assert!(init_resp["error"].is_null(), "init failed: {init_resp}");

    let (fset, _) = rpc_call(
        &mut ws,
        "fset",
        "features.set",
        json!({
            "scope": "machine",
            "preset": preset,
            "command": cmd_envelope(&format!("cmd-fset-{inst}-{preset}")),
        }),
    )
    .await;
    assert!(fset["error"].is_null(), "features.set failed: {fset}");

    let (sc, _) = rpc_call(
        &mut ws,
        "sc",
        "session.create",
        json!({
            "workspace_id": workspace,
            "title": format!("Session {inst}"),
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_envelope(&format!("cmd-sc-{inst}")),
        }),
    )
    .await;
    assert!(sc["error"].is_null(), "session.create failed: {sc}");
    let sid = sc["result"]["session_id"].as_str().unwrap().to_owned();

    let (sub, _) = rpc_call(
        &mut ws,
        "sub",
        "event.subscribe",
        json!({"session_ids": [sid], "include_global": false, "mode": "baseline"}),
    )
    .await;
    assert!(sub["error"].is_null(), "subscribe failed: {sub}");
    (ws, sid)
}

async fn collect_until_finalized(
    ws: &mut WsConn,
    auto_reply_once: bool,
) -> (Vec<Value>, Vec<Value>) {
    let mut events = Vec::new();
    let mut live = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut perm_idx = 0usize;
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timeout waiting for message.finalized; collected {} events",
            events.len()
        );
        let msg = tokio::time::timeout(Duration::from_secs(4), ws.next())
            .await
            .expect("ws event timeout")
            .expect("ws closed")
            .expect("ws error");
        let Message::Text(t) = msg else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        match v["method"].as_str() {
            Some("stream.snapshot") => live.push(v),
            Some("event") => {
                let ev_type = v["params"]["type"].as_str().unwrap_or("");
                if auto_reply_once && ev_type == "permission.requested" {
                    let pid = v["params"]["data"]["permission_id"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    perm_idx += 1;
                    let req = json!({
                        "jsonrpc": "2.0",
                        "id": format!("perm-auto-{perm_idx}"),
                        "method": "permission.reply",
                        "params": {
                            "permission_id": pid,
                            "decision": "once",
                            "command": cmd_envelope(&format!("cmd-perm-{pid}-{perm_idx}")),
                        }
                    });
                    ws.send(Message::Text(req.to_string().into()))
                        .await
                        .unwrap();
                }
                // 用户/工具消息不是回合终态，失败正文也须等待收尾屏障 / User/tool messages are not terminal; failed text also waits for finalization.
                let done = ev_type == "run.finished";
                events.push(v);
                if done {
                    break;
                }
            }
            _ => {}
        }
    }
    (events, live)
}

// 临时目录活到运行时结束之后，避免 Windows SQLite/Node 句柄阻止删除。/ Keep temp state beyond runtime shutdown so SQLite/Node handles cannot block deletion.
fn offline_test<F, Fut>(test: F)
where
    F: FnOnce(std::path::PathBuf) -> Fut,
    Fut: Future<Output = ()>,
{
    let dir = tempfile::Builder::new()
        .prefix("harness-w16b-")
        .tempdir()
        .unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(test(dir.path().to_path_buf()))
    }));
    drop(runtime);
    dir.close()
        .expect("remove offline test directory after runtime shutdown");
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn initialize_client(ws: &mut WsConn, name: &str) {
    let (r, _) = rpc_call(ws, "init", "initialize", json!({"client":{"name":name,"version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},"client_instance_id":name})).await;
    assert!(r["error"].is_null(), "{r}");
}

#[test]
fn four_tiers_default_and_session_override_isolation() {
    offline_test(|root| async move {
        let h = TestHarness::start_at(&root, None).await;
        let cookie = h.pair_web("tiers");
        let (mut ws, sid) =
            init_and_sub(&h, &cookie, "tiers-a", "tiers-a", "vanilla_classic").await;
        let (mut other, other_sid) =
            init_and_sub(&h, &cookie, "tiers-b", "tiers-b", "vanilla_classic").await;
        for (i, (tier, model, thinking)) in [
            ("low", "model-low", "off"),
            ("med", "model-a", "medium"),
            ("high", "model-b", "high"),
            ("xhigh", "model-xhigh", "xhigh"),
        ]
        .iter()
        .enumerate()
        {
            for phase in 0..3 {
                if phase != 2 {
                    let (current, _) = rpc_call(
                        &mut ws,
                        "revision",
                        "session.get",
                        json!({"session_id":sid,"include":"summary"}),
                    )
                    .await;
                    let (r, _) = rpc_call(&mut ws, "bind", "session.update", json!({"session_id":sid,"expected_seq":current["result"]["view_revision"],"patch":{"baseline_tier":tier,"explicit_model":if phase==1 {json!("model-xhigh")}else{Value::Null},"thinking":if phase==1 {json!("low")}else{Value::Null}},"command":cmd_envelope(&format!("bind-{i}-{phase}"))})).await;
                    assert!(r["error"].is_null(), "{r}");
                }
                let (socket, session) = if phase == 2 {
                    (&mut other, &other_sid)
                } else {
                    (&mut ws, &sid)
                };
                h.provider.take_requests();
                h.provider.push_text_script(&["ok"]);
                let (r, _) = rpc_call(socket,"send","turn.send",json!({"session_id":session,"content":[{"type":"text","text":"short"}],"tier_override":if phase==2 {json!(tier)}else{Value::Null},"skip_prefetch":true,"command":cmd_envelope(&format!("tier-{i}-{phase}"))})).await;
                assert!(r["error"].is_null(), "{r}");
                collect_until_finalized(socket, false).await;
                let reqs = h.provider.take_requests();
                assert_eq!(reqs.len(), 1);
                assert_eq!(
                    reqs[0].model_id,
                    if phase == 1 { "model-xhigh" } else { model }
                );
                assert_eq!(
                    serde_json::to_value(reqs[0].thinking).unwrap(),
                    if phase == 1 { "low" } else { thinking }
                );
            }
        }
    });
}

/// 每个工具步骤都进入真实 Actor/ToolGateway；替身只代替模型。/ Every step runs the real actor/gateway; only the model is fake.
async fn behavior_turn(
    h: &TestHarness,
    ws: &mut WsConn,
    sid: &str,
    label: &str,
    calls: Vec<ModelEvent>,
    reply: &str,
) -> (Vec<Value>, Vec<PreparedRequest>) {
    h.provider.take_requests();
    if !calls.is_empty() {
        let mut calls = calls;
        calls.push(ModelEvent::Finished {
            finish_reason: "tool_calls".into(),
            native_finish_reason: None,
        });
        h.provider
            .push_events_script(calls, Duration::from_millis(5));
    }
    h.provider.push_text_script(&[reply]);
    let (r,mut notes)=rpc_call(ws,"send","turn.send",json!({"session_id":sid,"content":[{"type":"text","text":label}],"command":cmd_envelope(&format!("{sid}-{label}"))})).await;
    assert!(r["error"].is_null(), "{r}");
    let (events, _) = collect_until_finalized(ws, true).await;
    notes.extend(events);
    (notes, h.provider.take_requests())
}
fn call(id: &str, name: &str, input: Value) -> ModelEvent {
    ModelEvent::ToolCall {
        call_id: CallId::new(id),
        name: name.into(),
        input,
    }
}
fn tool_outputs(request: &PreparedRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .filter_map(|b| {
            if let harness_types::events::Block::ToolResult { content, .. } = b {
                Some(content.clone())
            } else {
                None
            }
        })
        .collect()
}
async fn patch_features(ws: &mut WsConn, sid: &str, id: &str, patch: Value) {
    let (r,_)=rpc_call(ws,"patch","features.set",json!({"scope":"session","id":sid,"preset":"vanilla_classic","patch":patch,"command":cmd_envelope(&format!("{sid}-{id}"))})).await;
    assert!(r["error"].is_null(), "{r}");
}
#[test]
fn every_feature_individually_on_off_and_tool_surfaces() {
    offline_test(|root| async move {
        use harness_types::features::HarnessFeatures;
        let h = TestHarness::start_at(&root, None).await;
        let fields = serde_json::to_value(HarnessFeatures::vanilla_classic()).unwrap();
        assert_eq!(
            fields.as_object().unwrap().len(),
            22,
            "new feature requires a behavioral test"
        );
        for key in fields.as_object().unwrap().keys() {
            if key == "enable_browser" { continue; } // Session-creation-only; covered by browser policy/surface tests.
            if key == "enable_thinking_tail_strip" {
                continue;
            } // 由下方实际 Claude 控制器替身链路覆盖。/ Covered by the real Claude controller/mock bridge test below.
            let mut image_preview_off_schema = None;
            for enabled in [false, true] {
                let label = format!("{key}-{enabled}");
                let work = root.join(&label);
                std::fs::create_dir(&work).unwrap();
                std::fs::write(work.join("slice.txt"), "PREFETCH_SOURCE_SENTINEL\n").unwrap();
                let token = h.pair_web(&label);
                let (mut ws, sid) = init_and_sub(
                    &h,
                    &token,
                    &label,
                    work.to_str().unwrap(),
                    "vanilla_classic",
                )
                .await;
                let mut patch = json!({});
                if key == "tool_surface_mode" {
                    patch[key] = json!(if enabled {
                        "compact_2"
                    } else {
                        "classic_tools"
                    });
                } else if key == "anti_slump_mode" {
                    patch["enable_anti_slump"] = json!(true);
                    patch[key] = json!(if enabled { "subagent" } else { "borrow" });
                } else if key == "image_ttl_turns" {
                    patch[key] = json!(if enabled { 6 } else { 1 });
                } else if key == "handoff_soft_remind_percent" {
                    patch[key] = if enabled { json!(70) } else { Value::Null };
                } else if key == "handoff_force_percent" {
                    patch[key] = if enabled { json!(85) } else { Value::Null };
                } else {
                    patch[key] = json!(enabled);
                }
                if matches!(
                    key.as_str(),
                    "enable_rationale" | "enable_silent_preflight" | "enable_rewind_squash"
                ) {
                    patch["tool_surface_mode"] = json!("compact_2");
                }
                patch_features(&mut ws, &sid, "feature-patch", patch).await;
                match key.as_str() {
                    "enable_chat_image_preview" => {
                        let (r, _) = rpc_call(
                            &mut ws,
                            "image-preview-settings",
                            "features.get",
                            json!({"scope":"session","id":sid}),
                        )
                        .await;
                        assert!(r["error"].is_null(), "{r}");
                        assert_eq!(r["result"]["features"][key], enabled, "{r}");
                        let (_, requests) =
                            behavior_turn(&h, &mut ws, &sid, "schema", vec![], "ok").await;
                        let schema = &requests.last().unwrap().tools_schema;
                        if enabled {
                            assert_eq!(
                                schema,
                                image_preview_off_schema.as_ref().unwrap(),
                                "the frontend-only image preview setting must not change the tool surface"
                            );
                        } else {
                            assert!(!schema["tools"].as_array().unwrap().is_empty());
                            image_preview_off_schema = Some(schema.clone());
                        }
                    }
                    "tool_surface_mode" | "enable_skeletal_handoff" => {
                        let (_, requests) =
                            behavior_turn(&h, &mut ws, &sid, "schema", vec![], "ok").await;
                        let req = requests.last().unwrap();
                        if key == "tool_surface_mode" {
                            let names: BTreeSet<_> = req.tools_schema["tools"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|t| t["name"].as_str().unwrap())
                                .collect();
                            let expected: BTreeSet<_> = if enabled {
                                vec!["effort", "job", "report", "report_blocker", "report_safety_block", "run_code", "subagent"]
                            } else {
                                vec!["bash", "browser", "edit", "effort", "glob", "grep", "job", "read", "report", "report_blocker", "report_safety_block", "subagent", "write"]
                            }
                            .into_iter()
                            .collect();
                            assert_eq!(names, expected);
                            assert_eq!(names.contains("run_code"), enabled);
                            assert_eq!(names.contains("read"), !enabled);
                        } else {
                            assert_eq!(
                                req.system_layers
                                    .join("\n")
                                    .contains("[L3.1 核心账本与 Pin 永驻]"),
                                enabled
                            );
                        }
                    }
                    "enable_prefetch" => {
                        h.provider.prefetch_scripts.lock().unwrap().push_back(RecordedScript{chunks:vec![ModelEvent::TextDelta{text:r#"{"action":"prefetch","slices":[{"path":"slice.txt","start_line":1,"end_line":1,"reason":"test source"}]}"#.into()},ModelEvent::Finished{finish_reason:"stop".into(),native_finish_reason:None}],delay_per_chunk:Duration::from_millis(1)});
                        let (events, requests) =
                            behavior_turn(&h, &mut ws, &sid, "read slice.txt:1", vec![], "ok").await;
                        let prefetch = events
                            .iter()
                            .find(|e| e["params"]["type"] == "prefetch.completed")
                            .unwrap();
                        assert_eq!(
                            prefetch["params"]["data"]["action"],
                            if enabled { "prefetch" } else { "skipped" }
                        );
                        assert_eq!(
                            requests
                                .iter()
                                .filter(|r| r.run_id.as_str() == "prefetch")
                                .count(),
                            0usize,
                            "explicit path:line requests are located locally without a prefetch model call"
                        );
                        let main=requests.last().unwrap();
                        assert!(!main.system_layers.join("\n").contains("PREFETCH_SOURCE_SENTINEL"), "prefetch may not rewrite the system prefix");
                        assert_eq!(main.messages.iter().rev().take(2).any(|m|m.blocks.iter().any(|b|match b { harness_types::Block::PrefetchedContext{slices} => slices.iter().any(|s|s.verbatim_lines.contains("PREFETCH_SOURCE_SENTINEL")), harness_types::Block::HarnessNote{source,text} => source=="harness_runtime" && text.contains("PREFETCH_SOURCE_SENTINEL"), _ => false })), enabled);
                        h.provider.prefetch_scripts.lock().unwrap().clear();
                    }
                    "enable_inline_notes" => {
                        let(events,_)=behavior_turn(&h,&mut ws,&sid,"notes",vec![],"answer <note kind=\"decision\" task_key=\"r1\" status=\"active\" evidence_seq=\"1\">NOTE_SENTINEL</note>").await;
                        assert_eq!(
                            events
                                .iter()
                                .filter(|e| e["params"]["type"] == "note.recorded")
                                .count(),
                            usize::from(enabled)
                        );
                        let final_msg = events
                            .iter()
                            .rev()
                            .find(|e| {
                                e["params"]["type"] == "message.finalized"
                                    && e["params"]["data"]["role"] == "assistant"
                            })
                            .unwrap();
                        assert_eq!(
                            final_msg["params"]["data"]["text"]
                                .as_str()
                                .unwrap()
                                .contains("<note"),
                            !enabled
                        );
                    }
                    "enable_rationale" => {
                        let (events, requests) = behavior_turn(
                            &h,
                            &mut ws,
                            &sid,
                            "rationale",
                            vec![call("rationale", "run_code", json!({"code":"return 42;"}))],
                            "ok",
                        )
                        .await;
                        let failed = events.iter().any(|e| {
                            e["params"]["type"] == "tool.state"
                                && e["params"]["data"]["error"]
                                    .as_str()
                                    .is_some_and(|s| s.contains("MISSING_RATIONALE"))
                        });
                        assert!(!failed, "missing rationale must not block either toggle state");
                        let outputs = tool_outputs(requests.last().unwrap()).join("\n");
                        assert!(!outputs.contains("MISSING_RATIONALE"));
                        assert!(outputs.contains("42"));
                    }
                    "enable_silent_preflight" => {
                        let(events,requests)=behavior_turn(&h,&mut ws,&sid,"preflight",vec![call("preflight","run_code",json!({"code":"return await h.write('broken.json', '{', {force:true});"}))],"ok").await;
                        assert_eq!(
                            events
                                .iter()
                                .any(|e| e["params"]["type"] == "preflight.checked"),
                            enabled
                        );
                        let output = tool_outputs(requests.last().unwrap()).pop().unwrap();
                        let notice = |prefix: &str| output.lines().find_map(|l| l.strip_prefix(prefix));
                        if enabled {
                            let note = |prefix: &str| -> Value {
                                let text = notice(prefix)
                                    .unwrap_or_else(|| panic!("missing {prefix}: {output}"));
                                serde_json::from_str(text).unwrap()
                            };
                            assert_eq!(note("[run_code] preflight: ")["status"], "failed");
                            let diagnostics = note("[run_code] diagnostics: ");
                            assert_eq!(diagnostics[0]["path"], "broken.json", "{output}");
                            assert!(
                                diagnostics[0]["message"]
                                    .as_str()
                                    .is_some_and(|m| m.contains("invalid JSON")),
                                "{output}"
                            );
                        } else {
                            assert!(notice("[run_code] preflight: ").is_none(), "{output}");
                            assert!(notice("[run_code] diagnostics: ").is_none(), "{output}");
                            assert!(!output.contains("invalid JSON"), "{output}");
                        }
                        assert_eq!(
                            std::fs::read_to_string(work.join("broken.json")).unwrap(),
                            "{"
                        );
                    }
                    "enable_bash_compress" => {
                        let(_,requests)=behavior_turn(&h,&mut ws,&sid,"compress",vec![call("bash","bash",json!({"cmd":"node -e \"for(let i=0;i<20;i++)console.log('LINE-'+i+'x'.repeat(80))\""}))],"ok").await;
                        let result: Value = serde_json::from_str(
                            tool_outputs(requests.last().unwrap()).last().unwrap(),
                        )
                        .unwrap();
                        assert_eq!(result["compressed"], enabled, "{result}");
                        assert_eq!(result["exit_code"], 0);
                        let output = result["output"].as_str().unwrap();
                        assert_eq!(
                            output.contains("LINE-0"),
                            !enabled,
                            "folding must remove the verbose prefix"
                        );
                        assert!(
                            output.contains("LINE-19"),
                            "the final output line must survive folding"
                        );
                    }
                    "anti_slump_mode" => {
                        let (current, _) = rpc_call(&mut ws, "get", "session.get", json!({"session_id":sid,"include":"summary"})).await;
                        let (r, _) = rpc_call(&mut ws, "low", "session.update", json!({"session_id":sid,"expected_seq":current["result"]["view_revision"],"patch":{"baseline_tier":"low"},"command":cmd_envelope(&format!("{sid}-low-mode"))})).await;
                        assert!(r["error"].is_null(), "{r}");
                        h.provider.take_requests();
                        for n in 0..2 {
                            h.provider.push_events_script(vec![call(&format!("mode-fail-{n}"), "bash", json!({"cmd":"node -e \"process.exit(7)\""})), ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None }], Duration::from_millis(1));
                        }
                        if enabled {
                            h.provider.push_text_script(&["subagent advice: check exit code"]);
                        }
                        h.provider.push_text_script(&["main-after-slump"]);
                        let (r, _) = rpc_call(&mut ws, "send", "turn.send", json!({"session_id":sid,"content":[{"type":"text","text":"trigger slump mode"}],"command":cmd_envelope(&format!("{sid}-mode-fail"))})).await;
                        assert!(r["error"].is_null(), "{r}");
                        collect_until_finalized(&mut ws, true).await;
                        let reqs = h.provider.take_requests();
                        if enabled {
                            assert!(reqs.iter().any(|req| req.tier == Tier::Med && req.model_id == "model-a" && req.run_id.as_str().contains("subagent")), "subagent must use med tier");
                            let main_last = reqs.iter().filter(|req| !req.run_id.as_str().contains("subagent")).last().unwrap();
                            assert_eq!(main_last.model_id, "model-low");
                            let tool_out = tool_outputs(main_last).join("\n");
                            assert!(!tool_out.contains("ANTI-SLUMP SUBAGENT"));
                            assert!(!tool_out.contains("subagent advice: check exit code"));
                            let tail = main_last.messages.last().expect("tail message");
                            assert!(matches!(tail.blocks.last(), Some(harness_types::Block::HarnessNote { source, text }) if source == "harness_runtime" && text.contains("subagent advice: check exit code")));
                        } else {
                            assert!(reqs.iter().all(|req| req.model_id == "model-low"));
                            assert!(tool_outputs(reqs.last().unwrap()).join("\n").contains("ANTI-SLUMP"));
                        }
                        let (_, next) = behavior_turn(&h, &mut ws, &sid, "mode-next", vec![], "done").await;
                        assert_eq!(next.last().unwrap().model_id, if enabled { "model-low" } else { "model-a" });
                    }
                    "enable_anti_slump" => {
                        patch_features(&mut ws, &sid, "anti-borrow", json!({"enable_anti_slump":enabled,"anti_slump_mode":"borrow"})).await;
                        let (current, _) = rpc_call(
                            &mut ws,
                            "get",
                            "session.get",
                            json!({"session_id":sid,"include":"summary"}),
                        )
                        .await;
                        let(r,_)=rpc_call(&mut ws,"low","session.update",json!({"session_id":sid,"expected_seq":current["result"]["view_revision"],"patch":{"baseline_tier":"low"},"command":cmd_envelope(&format!("{sid}-low"))})).await;
                        assert!(r["error"].is_null(), "{r}");
                        h.provider.take_requests();
                        for n in 0..2 {
                            h.provider.push_events_script(
                                vec![
                                    call(
                                        &format!("fail-{n}"),
                                        "bash",
                                        json!({"cmd":"node -e \"process.exit(7)\""}),
                                    ),
                                    ModelEvent::Finished {
                                        finish_reason: "tool_calls".into(),
                                        native_finish_reason: None,
                                    },
                                ],
                                Duration::from_millis(1),
                            );
                        }
                        h.provider.push_text_script(&["recovered"]);
                        let(r,_)=rpc_call(&mut ws,"send","turn.send",json!({"session_id":sid,"content":[{"type":"text","text":"trigger two failures"}],"command":cmd_envelope(&format!("{sid}-failures"))})).await;
                        assert!(r["error"].is_null(), "{r}");
                        collect_until_finalized(&mut ws, true).await;
                        let requests = h.provider.take_requests();
                        assert_eq!(
                            requests.last().unwrap().model_id,
                            "model-low"
                        );
                        assert_eq!(
                            tool_outputs(requests.last().unwrap())
                                .join("\n")
                                .contains("ANTI-SLUMP"),
                            enabled
                        );
                        let (_, next)=behavior_turn(&h,&mut ws,&sid,"borrow-next",vec![],"reviewed").await;
                        assert_eq!(next.last().unwrap().model_id,if enabled { "model-a" } else { "model-low" });
                    }
                    "enable_rewind_squash" => {
                        behavior_turn(&h,&mut ws,&sid,"seed",vec![call("seed","run_code",json!({"code":"return await h.write('squash.txt','v1',{force:true});"}))],"seeded").await;
                        let (before, _) = rpc_call(
                            &mut ws,
                            "tower",
                            "session.get",
                            json!({"session_id":sid,"include":"tower"}),
                        )
                        .await;
                        let cp = before["result"]["active_checkpoint_id"].clone();
                        behavior_turn(&h,&mut ws,&sid,"change",vec![call("change","run_code",json!({"code":"return await h.write('squash.txt','v2',{force:true});"}))],"changed").await;
                        let (before, _) = rpc_call(
                            &mut ws,
                            "tower",
                            "session.get",
                            json!({"session_id":sid,"include":"tower"}),
                        )
                        .await;
                        let(r,_)=rpc_call(&mut ws,"compact","session.compact",json!({"session_id":sid,"expected_seq":before["result"]["view_revision"],"mode":"rewind_squash","target_checkpoint_id":cp,"command":cmd_envelope(&format!("{sid}-compact"))})).await;
                        assert!(r["error"].is_null(), "{r}");
                        assert_eq!(
                            r["result"]["squash_outcome"]["outcome"],
                            if enabled {
                                "executed"
                            } else {
                                "skipped_disabled"
                            },
                            "{r}"
                        );
                        let (_, requests) =
                            behavior_turn(&h, &mut ws, &sid, "probe", vec![], "ok").await;
                        assert_eq!(
                            serde_json::to_string(&requests.last().unwrap().messages)
                                .unwrap()
                                .contains("system_squash"),
                            enabled
                        );
                    }
                    "agy_resident"
                    | "enable_turn_quota"
                    | "enable_subagents"
                    | "enable_claude_in_turn_handoff"
                    | "enable_tier2_preflight" => {
                        // Behavior lives behind a provider/preflight/runtime component and is covered
                        // by dedicated crate tests. Here, verify that both values survive the session
                        // settings round-trip.
                        let (r, _) = rpc_call(
                            &mut ws,
                            "backend-feature-settings",
                            "features.get",
                            json!({"scope":"session","id":sid}),
                        )
                        .await;
                        assert!(r["error"].is_null(), "{r}");
                        assert_eq!(r["result"]["features"][key], enabled, "{r}");
                    }
                    "image_ttl_turns" => {
                        let (r, _) = rpc_call(
                            &mut ws,
                            "image-ttl-settings",
                            "features.get",
                            json!({"scope":"session","id":sid}),
                        )
                        .await;
                        assert!(r["error"].is_null(), "{r}");
                        assert_eq!(r["result"]["features"][key], if enabled { 6 } else { 1 }, "{r}");
                    }
                    "handoff_soft_remind_percent" | "handoff_force_percent" => {
                        if !enabled {
                            // First set a non-null override, then reset via explicit null.
                            let preset_val = if key == "handoff_soft_remind_percent" { 70 } else { 85 };
                            patch_features(&mut ws, &sid, "threshold-seed", json!({ key: preset_val })).await;
                            patch_features(&mut ws, &sid, "threshold-reset", json!({ key: Value::Null })).await;
                        }
                        let (r, _) = rpc_call(
                            &mut ws,
                            "handoff-threshold-settings",
                            "features.get",
                            json!({"scope":"session","id":sid}),
                        )
                        .await;
                        assert!(r["error"].is_null(), "{r}");
                        let expected = if !enabled {
                            Value::Null
                        } else if key == "handoff_soft_remind_percent" {
                            json!(70)
                        } else {
                            json!(85)
                        };
                        assert_eq!(r["result"]["features"][key], expected, "{r}");
                    }
                    "soft_gate" => {
                        let large_content: String =
                            (1..=210).map(|i| format!("line {i} payload\n")).collect();
                        std::fs::write(work.join("large.txt"), large_content).unwrap();
                        let (_, requests) = behavior_turn(
                            &h,
                            &mut ws,
                            &sid,
                            "soft-gate",
                            vec![call("sg-read", "read", json!({"path": "large.txt"}))],
                            "ok",
                        )
                        .await;
                        let outputs = tool_outputs(requests.last().unwrap()).join("\n");
                        assert_eq!(outputs.contains("_harness_hint"), enabled);
                    }
                    _ => panic!("missing behavioral coverage: {key}"),
                }
            }
        }
    });
}

#[test]
fn anti_slump_tracks_compact_gateway_failures_on_and_off() {
    offline_test(|root| async move {
        let h = TestHarness::start_at(&root, None).await;
        for enabled in [false, true] {
            let work = root.join(format!("compact-slump-{enabled}"));
            std::fs::create_dir(&work).unwrap();
            let token = h.pair_web(&format!("compact-slump-{enabled}"));
            let (mut ws, sid) = init_and_sub(
                &h,
                &token,
                &format!("compact-slump-{enabled}"),
                work.to_str().unwrap(),
                "vanilla_classic",
            )
            .await;
            patch_features(
                &mut ws,
                &sid,
                "compact-slump",
                json!({"tool_surface_mode":"compact_2","enable_anti_slump":enabled,"anti_slump_mode":"borrow"}),
            )
            .await;
            let (current, _) = rpc_call(
                &mut ws,
                "get",
                "session.get",
                json!({"session_id":sid,"include":"summary"}),
            )
            .await;
            let(r,_)=rpc_call(&mut ws,"low","session.update",json!({"session_id":sid,"expected_seq":current["result"]["view_revision"],"patch":{"baseline_tier":"low"},"command":cmd_envelope(&format!("{sid}-low"))})).await;
            assert!(r["error"].is_null(), "{r}");
            h.provider.take_requests();
            for n in 0..2 {
                h.provider.push_events_script(
                    vec![
                        call(
                            &format!("compact-fail-{n}"),
                            "run_code",
                            json!({"code":"return await h.bash('node -e \"process.exit(7)\"');"}),
                        ),
                        ModelEvent::Finished {
                            finish_reason: "tool_calls".into(),
                            native_finish_reason: None,
                        },
                    ],
                    Duration::from_millis(1),
                );
            }
            h.provider.push_text_script(&["recovered"]);
            let(r,_)=rpc_call(&mut ws,"send","turn.send",json!({"session_id":sid,"content":[{"type":"text","text":"two compact failures"}],"command":cmd_envelope(&format!("{sid}-failures"))})).await;
            assert!(r["error"].is_null(), "{r}");
            collect_until_finalized(&mut ws, true).await;
            let requests = h.provider.take_requests();
            assert_eq!(
                requests.last().unwrap().model_id,
                "model-low"
            );
            assert_eq!(
                tool_outputs(requests.last().unwrap())
                    .join("\n")
                    .contains("ANTI-SLUMP"),
                enabled
            );
            let (_, next)=behavior_turn(&h,&mut ws,&sid,"borrow-next",vec![],"reviewed").await;
            assert_eq!(next.last().unwrap().model_id,if enabled { "model-a" } else { "model-low" });
        }
    });
}

#[test]
fn anti_slump_two_failures_in_one_run_code_escalate() {
    offline_test(|root| async move {
        let h = TestHarness::start_at(&root, None).await;
        for enabled in [false, true] {
            let work = root.join(format!("compact-slump-{enabled}"));
            std::fs::create_dir(&work).unwrap();
            let token = h.pair_web(&format!("compact-slump-{enabled}"));
            let (mut ws, sid) = init_and_sub(
                &h,
                &token,
                &format!("compact-slump-{enabled}"),
                work.to_str().unwrap(),
                "vanilla_classic",
            )
            .await;
            patch_features(
                &mut ws,
                &sid,
                "compact-slump",
                json!({"tool_surface_mode":"compact_2","enable_anti_slump":enabled,"anti_slump_mode":"borrow"}),
            )
            .await;
            let (current, _) = rpc_call(
                &mut ws,
                "get",
                "session.get",
                json!({"session_id":sid,"include":"summary"}),
            )
            .await;
            let(r,_)=rpc_call(&mut ws,"low","session.update",json!({"session_id":sid,"expected_seq":current["result"]["view_revision"],"patch":{"baseline_tier":"low"},"command":cmd_envelope(&format!("{sid}-low"))})).await;
            assert!(r["error"].is_null(), "{r}");
            h.provider.take_requests();
            h.provider.push_events_script(
                vec![
                    call(
                        "compact-double-fail",
                        "run_code",
                        json!({"code":"await h.bash('node -e \"process.exit(7)\"'); return await h.bash('node -e \"process.exit(7)\"');"}),
                    ),
                    ModelEvent::Finished {
                        finish_reason: "tool_calls".into(),
                        native_finish_reason: None,
                    },
                ],
                Duration::from_millis(1),
            );
            h.provider.push_text_script(&["recovered"]);
            let(r,_)=rpc_call(&mut ws,"send","turn.send",json!({"session_id":sid,"content":[{"type":"text","text":"two compact failures"}],"command":cmd_envelope(&format!("{sid}-failures"))})).await;
            assert!(r["error"].is_null(), "{r}");
            collect_until_finalized(&mut ws, true).await;
            let requests = h.provider.take_requests();
            assert_eq!(
                requests.last().unwrap().model_id,
                "model-low"
            );
            assert_eq!(
                tool_outputs(requests.last().unwrap())
                    .join("\n")
                    .contains("ANTI-SLUMP"),
                enabled
            );
            let (_, next)=behavior_turn(&h,&mut ws,&sid,"borrow-next",vec![],"reviewed").await;
            assert_eq!(next.last().unwrap().model_id,if enabled { "model-a" } else { "model-low" });
        }
    });
}

#[test]
fn anti_slump_success_then_failure_in_next_run_code_resets_streak() {
    offline_test(|root| async move {
        let h = TestHarness::start_at(&root, None).await;
        for enabled in [false, true] {
            let work = root.join(format!("compact-slump-{enabled}"));
            std::fs::create_dir(&work).unwrap();
            let token = h.pair_web(&format!("compact-slump-{enabled}"));
            let (mut ws, sid) = init_and_sub(
                &h,
                &token,
                &format!("compact-slump-{enabled}"),
                work.to_str().unwrap(),
                "vanilla_classic",
            )
            .await;
            patch_features(
                &mut ws,
                &sid,
                "compact-slump",
                json!({"tool_surface_mode":"compact_2","enable_anti_slump":enabled,"anti_slump_mode":"borrow"}),
            )
            .await;
            let (current, _) = rpc_call(
                &mut ws,
                "get",
                "session.get",
                json!({"session_id":sid,"include":"summary"}),
            )
            .await;
            let(r,_)=rpc_call(&mut ws,"low","session.update",json!({"session_id":sid,"expected_seq":current["result"]["view_revision"],"patch":{"baseline_tier":"low"},"command":cmd_envelope(&format!("{sid}-low"))})).await;
            assert!(r["error"].is_null(), "{r}");
            h.provider.take_requests();
            for n in 0..2 {
                h.provider.push_events_script(
                    vec![
                        call(
                            &format!("compact-fail-{n}"),
                            "run_code",
                            json!({"code": if n == 0 { "return await h.bash('node -e \"process.exit(7)\"');" } else { "await h.bash('node -e \"process.exit(0)\"'); return await h.bash('node -e \"process.exit(7)\"');" }}),
                        ),
                        ModelEvent::Finished {
                            finish_reason: "tool_calls".into(),
                            native_finish_reason: None,
                        },
                    ],
                    Duration::from_millis(1),
                );
            }
            h.provider.push_text_script(&["recovered"]);
            let(r,_)=rpc_call(&mut ws,"send","turn.send",json!({"session_id":sid,"content":[{"type":"text","text":"two compact failures"}],"command":cmd_envelope(&format!("{sid}-failures"))})).await;
            assert!(r["error"].is_null(), "{r}");
            collect_until_finalized(&mut ws, true).await;
            let requests = h.provider.take_requests();
            assert_eq!(
                requests.last().unwrap().model_id,
                "model-low"
            );
            assert_eq!(
                tool_outputs(requests.last().unwrap())
                    .join("\n")
                    .contains("ANTI-SLUMP"),
                false
            );
        }
    });
}

#[test]
fn thinking_tail_strip_honors_session_feature_through_real_controller() {
    offline_test(|root| async move {
        use harness_providers::{ClaudeBridge, ClaudeBridgeConfig};
        let script = root.join("offline-claude.mjs");
        // 替身只实现 Node 协议与临时转写处理，绝不登录或访问网络。/ The mock implements Node IPC and temp-transcript handling only, with no login/network.
        std::fs::write(&script,r#"
import readline from 'node:readline';
import fs from 'node:fs';
const emit=v=>console.log(JSON.stringify(v));
readline.createInterface({input:process.stdin}).on('line',line=>{
 const r=JSON.parse(line), ack=()=>emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
 if(r.op==='initialize') emit({type:'response',id:r.id,ok:true,result:{state:'Idle',preferred_transport:'sdk',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},rewind_available:true,preferred_transport:'sdk',can_tail_strip_thinking:true,warnings:[]}}});
 else if(r.op==='send_turn') {ack();emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'cs-regression',uuid:'anchor',message:{content:[{type:'text',text:'done'}]}}});emit({type:'event',event:'turn_completed',data:{session_id:'cs-regression',safe_rewind_anchor:'anchor',is_error:false}});emit({type:'event',event:'state_changed',data:{to:'Idle'}});}
 else if(r.op==='strip_tail'){const p=r.params.transcript_path;fs.writeFileSync(p,fs.readFileSync(p,'utf8').replace('fake-thinking','stripped'));emit({type:'event',event:'tail_stripped',data:{changed:true,strippedBlocks:1,droppedEntries:0}});ack();}
 else {ack();if(r.op==='shutdown')process.exit(0);}
});
"#).unwrap();
        let config_root = root.join("claude-config");
        std::fs::create_dir(&config_root).unwrap();
        let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
            bridge_script: Some(script),
            claude_config_dir: Some(config_root.clone()),
            ..ClaudeBridgeConfig::default()
        }));
        assert!(bridge.startup_self_check().await.can_tail_strip_thinking);
        let h = TestHarness::start_with_bridge(&root, None, Some(bridge.clone())).await;
        for enabled in [false, true] {
            let work = root.join(format!("tail-{enabled}"));
            std::fs::create_dir(&work).unwrap();
            let paths: Vec<_> = [work.clone(), std::fs::canonicalize(&work).unwrap()]
                .iter()
                .map(|w| {
                    harness_providers::claude_bridge::resolve_claude_transcript_path(
                        "cs-regression",
                        w,
                        Some(&config_root),
                    )
                    .unwrap()
                })
                .collect();
            for p in &paths {
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, "fake-thinking").unwrap();
            }
            let token = h.pair_web(&format!("tail-{enabled}"));
            let (mut ws, sid) = init_and_sub(
                &h,
                &token,
                &format!("tail-{enabled}"),
                work.to_str().unwrap(),
                "vanilla_classic",
            )
            .await;
            patch_features(
                &mut ws,
                &sid,
                "tail",
                json!({"enable_thinking_tail_strip":enabled}),
            )
            .await;
            let (r,_)=rpc_call(&mut ws,"send","turn.send",json!({"session_id":sid,"content":[{"type":"text","text":"offline tail test"}],"command":cmd_envelope(&format!("{sid}-tail-turn"))})).await;
            assert!(r["error"].is_null(), "{r}");
            let (events, _) = collect_until_finalized(&mut ws, false).await;
            let stripped = paths
                .iter()
                .any(|p| std::fs::read_to_string(p).unwrap() == "stripped");
            assert_eq!(
                stripped, enabled,
                "session tail feature was ignored: {events:?}"
            );
        }
        bridge.shutdown(Duration::from_secs(3)).await;
    });
}

#[test]
fn revert_and_squash_reconnect_consistency() {
    offline_test(|root| async move {
        let harness = TestHarness::start_at(&root, None).await;
        async fn turn(h: &TestHarness, ws: &mut WsConn, sid: &str, n: usize, write: Option<&str>) {
            if let Some(value) = write {
                h.provider.push_events_script(vec![ModelEvent::ToolCall {
                call_id:CallId::new(format!("w17-{n}")),name:"run_code".into(),
                input:json!({"code":format!("return await h.write('state.txt', '{}\\n', {{force:true}});",value),"rationale":"Write the requested snapshot for the rewind contract test"}),
            },ModelEvent::Finished{finish_reason:"tool_calls".into(),native_finish_reason:None}],Duration::from_millis(5));
            }
            h.provider.push_text_script(&[&format!("done-{n}")]);
            let (resp,_) = rpc_call(ws,"send","turn.send",json!({"session_id":sid,"content":[{"type":"text","text":format!("turn-{n}")}],"skip_prefetch":true,"command":cmd_envelope(&format!("{sid}-w17-turn-{n}"))})).await;
            assert!(resp["error"].is_null(), "{resp}");
            collect_until_finalized(ws, true).await;
        }
        async fn tower(ws: &mut WsConn, sid: &str) -> Value {
            let (resp, _) = rpc_call(
                ws,
                "tower",
                "session.get",
                json!({"session_id":sid,"include":"tower"}),
            )
            .await;
            assert!(resp["error"].is_null(), "{resp}");
            resp["result"].clone()
        }

        // 每种模式均从 v1/turn-1 独立分叉到 v2/turn-2，防止前一模式掩盖后一模式。/ Independently fork both file and context tracks for every mode.
        for mode in ["context_only", "files_only", "both"] {
            let dir = root.join(mode);
            std::fs::create_dir(&dir).unwrap();
            let token = harness.pair_web(mode);
            let (mut ws, sid) =
                init_and_sub(&harness, &token, mode, dir.to_str().unwrap(), "ultra_saver").await;
            turn(&harness, &mut ws, &sid, 1, Some("v1")).await;
            let target = tower(&mut ws, &sid).await;
            let cp = target["active_checkpoint_id"].clone();
            turn(&harness, &mut ws, &sid, 2, Some("v2")).await;
            let requests = harness.provider.take_requests();
            let before_prefix = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
            assert!(before_prefix.contains("turn-1") && before_prefix.contains("turn-2"));
            assert_eq!(
                std::fs::read_to_string(dir.join("state.txt")).unwrap(),
                "v2\n"
            );
            let before = tower(&mut ws, &sid).await;
            assert_ne!(
                before["active_checkpoint_id"], cp,
                "both tracks must be ahead of the target"
            );
            let params = json!({"session_id":sid,"expected_seq":before["view_revision"],"target_checkpoint_id":cp,"mode":mode,"command":cmd_envelope(&format!("revert-{mode}"))});
            let (result, _) = rpc_call(&mut ws, "revert", "session.revert", params.clone()).await;
            assert!(result["error"].is_null(), "{result}");
            let (retry, _) = rpc_call(&mut ws, "retry", "session.revert", params).await;
            assert_eq!(result["result"], retry["result"]);
            assert_eq!(
                std::fs::read_to_string(dir.join("state.txt")).unwrap(),
                if mode == "context_only" {
                    "v2\n"
                } else {
                    "v1\n"
                }
            );
            let online = tower(&mut ws, &sid).await;
            let mut reconnected = harness.connect_ws(&token).await;
            initialize_client(&mut reconnected, "revert-reconnect").await;
            assert_eq!(online, tower(&mut reconnected, &sid).await);
            turn(&harness, &mut ws, &sid, 3, None).await;
            let requests = harness.provider.take_requests();
            let prefix = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
            assert!(
                prefix.contains("turn-1") && prefix.contains("turn-3"),
                "{mode}: {prefix}"
            );
            assert_eq!(
                prefix.contains("turn-2"),
                mode == "files_only",
                "{mode}: {prefix}"
            );
            assert_eq!(
                prefix.contains("done-2"),
                mode == "files_only",
                "{mode}: {prefix}"
            );
            turn(&harness, &mut ws, &sid, 4, Some("v4")).await;
            let before = tower(&mut ws, &sid).await;
            let (bad,_)=rpc_call(&mut ws,"bad","session.revert",json!({"session_id":sid,"expected_seq":before["view_revision"],"target_checkpoint_id":"missing","mode":"both","command":cmd_envelope(&format!("missing-{mode}"))})).await;
            assert_eq!(bad["error"]["code"], -32004);
            let (stale,_)=rpc_call(&mut ws,"stale","session.compact",json!({"session_id":sid,"expected_seq":"0","mode":"rewind_squash","target_checkpoint_id":cp,"command":cmd_envelope(&format!("stale-{mode}"))})).await;
            assert_eq!(stale["error"]["code"], -32005);
            let (compact,_)=rpc_call(&mut ws,"compact","session.compact",json!({"session_id":sid,"expected_seq":before["view_revision"],"mode":"rewind_squash","target_checkpoint_id":cp,"command":cmd_envelope(&format!("compact-{mode}"))})).await;
            assert!(compact["error"].is_null(), "{compact}");
            assert_eq!(compact["result"]["squash_outcome"]["outcome"], "executed");
            assert_eq!(
                std::fs::read_to_string(dir.join("state.txt")).unwrap(),
                "v4\n"
            );
            turn(&harness, &mut ws, &sid, 5, None).await;
            let requests = harness.provider.take_requests();
            let prefix = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
            assert!(
                prefix.contains("system_squash")
                    && prefix.contains("state.txt")
                    && prefix.contains("v4"),
                "{prefix}"
            );
            assert!(prefix.contains("Write the requested snapshot for the rewind contract test"));
            let online = tower(&mut ws, &sid).await;
            drop(reconnected);
            let mut reconnected = harness.connect_ws(&token).await;
            initialize_client(&mut reconnected, "squash-reconnect").await;
            assert_eq!(online, tower(&mut reconnected, &sid).await);
        }
    });
}

// 记录每一帧，包括 RPC 响应之前的事件；绝不静默丢通知。/ Record every frame, including events preceding RPC responses.
async fn frame(ws: &mut WsConn) -> Value {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(180), ws.next())
            .await
            .expect("frame timeout")
            .expect("closed")
            .expect("websocket");
        if let Message::Text(t) = msg {
            return serde_json::from_str(&t).unwrap();
        }
    }
}
fn durable(notes: &[Value]) -> Vec<Value> {
    notes
        .iter()
        .filter(|f| f["method"] == "event")
        .map(|f| f["params"].clone())
        .collect()
}
fn gseq(e: &Value) -> u64 {
    e["gseq"].as_str().unwrap().parse().unwrap()
}
async fn subscribe(ws: &mut WsConn, sid: &str, cursor: Option<Value>) -> (Value, Vec<Value>) {
    let mut p = json!({"session_ids":[sid],"include_global":false,"mode":if cursor.is_some(){"resume"}else{"baseline"}});
    if let Some(c) = cursor {
        p["cursor"] = c;
    }
    let (r, mut notes) = rpc_call(ws, "sub", "event.subscribe", p).await;
    assert!(r["error"].is_null(), "{r}");
    while !notes.iter().any(|n| n["method"] == "subscription.synced") {
        notes.push(frame(ws).await);
    }
    let synced = notes
        .iter()
        .find(|n| n["method"] == "subscription.synced")
        .unwrap()["params"]
        .clone();
    (
        json!({"subscription_key":synced["subscription_key"],"log_epoch":synced["log_epoch"],"gseq":synced["gseq"]}),
        durable(&notes),
    )
}
async fn finish(ws: &mut WsConn, events: &mut Vec<Value>) {
    while !events.iter().any(|e| e["type"] == "run.finished") {
        let f = frame(ws).await;
        events.extend(durable(&[f]));
    }
}

/// 发送方在 run.started 后断线，对照端保持在线；重放同一命令必须不再执行。/ Disconnect the sender at run.started; command replay must not execute again.
async fn reconnect_turn(
    mut sender: WsConn,
    observer: &mut WsConn,
    sid: &str,
    cursor: Value,
    reconnect: impl Future<Output = WsConn>,
    label: &str,
) -> Vec<Value> {
    let command = cmd_envelope(&format!("reconnect-{label}"));
    let params = json!({"session_id":sid,"content":[{"type":"text","text":"Read marker.txt using the read tool (or h.read via run_code) exactly once and reply only its contents. Do not run commands or write files."}],"skip_prefetch":true,"command":command});
    let (accepted, notes) = rpc_call(&mut sender, "turn", "turn.send", params.clone()).await;
    assert!(accepted["error"].is_null(), "{accepted}");
    let mut sent = durable(&notes);
    while !sent.iter().any(|e| e["type"] == "run.started") {
        sent.extend(durable(&[frame(&mut sender).await]));
    }
    assert!(
        !sent.iter().any(|e| e["type"] == "run.finished"),
        "must disconnect during the turn"
    );
    // 不发正常 close，直接丢弃传输，模拟断网。/ Drop transport without close to simulate an abrupt network loss.
    drop(sender);
    let mut sender = reconnect.await;
    let (running_retry, retry_notes) =
        rpc_call(&mut sender, "retry-running", "turn.send", params.clone()).await;
    assert_eq!(
        running_retry["result"], accepted["result"],
        "retry after reconnect must retain the active run"
    );
    assert!(durable(&retry_notes).is_empty());
    let mut online = Vec::new();
    finish(observer, &mut online).await;
    let baseline_gseq = gseq(&cursor);
    let mut resume = cursor;
    if let Some(last) = sent.last() {
        resume["gseq"] = last["gseq"].clone();
    }
    let (_, replayed) = subscribe(&mut sender, sid, Some(resume)).await;
    assert!(!replayed.is_empty(), "offline events must be replayed");
    let replay_count = replayed.len();
    sent.extend(replayed);
    assert_eq!(sent, online, "both durable streams must match exactly");
    let ids: Vec<_> = sent.iter().map(gseq).collect();
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "duplicate or reordered gseq: {ids:?}"
    );
    assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), ids.len());
    assert_eq!(
        sent.iter().filter(|e| e["type"] == "run.started").count(),
        1
    );
    assert_eq!(
        sent.iter().filter(|e| e["type"] == "run.finished").count(),
        1
    );
    assert!(!sent.iter().any(|e| e["type"] == "run.failed"), "{sent:?}");
    let (retry, retry_notes) = rpc_call(&mut sender, "retry", "turn.send", params).await;
    assert_eq!(
        retry["result"], accepted["result"],
        "same command must return original acceptance"
    );
    assert!(
        durable(&retry_notes).is_empty(),
        "replay emitted durable events"
    );
    // 同一连接查询充当顺序屏障；事件计数和最终状态必须不变。/ Query on the same socket is an ordering barrier; replay cannot change state.
    let (history, notes) = rpc_call(
        &mut sender,
        "history",
        "session.events",
        json!({"session_id":sid,"after_seq":"0","limit":500}),
    )
    .await;
    assert!(history["error"].is_null(), "{history}");
    assert!(durable(&notes).is_empty());
    let records = history["result"]["events"].as_array().unwrap();
    // 订阅会展开 blob 正文和关联字段；每个持久字段必须相等，双方仍比较完整帧。/ Subscriptions enrich blobs and links; every persisted field must match, and subscriber frames match fully.
    fn assert_persisted(observed: &Value, stored: &Value) {
        if let Some(fields) = stored.as_object() {
            for (key, value) in fields {
                assert_persisted(&observed[key], value);
            }
        } else {
            assert_eq!(observed, stored, "persisted event field changed");
        }
    }
    let persisted: Vec<_> = records.iter().filter(|e| gseq(e) > baseline_gseq).collect();
    assert_eq!(
        sent.len(),
        persisted.len(),
        "neither client may lose a persisted event"
    );
    for (observed, stored) in sent.iter().zip(persisted) {
        assert_persisted(observed, stored);
    }
    assert_eq!(
        records
            .iter()
            .filter(|e| e["type"] == "run.started")
            .count(),
        1,
        "persistent run count"
    );
    println!(
        "[W16b {label}] sender={} observer={} persisted={} gseq={}..={} resumed_events={} replay_command=unchanged",
        sent.len(),
        online.len(),
        records.iter().filter(|e|gseq(e)>baseline_gseq).count(),
        ids.first().unwrap(),
        ids.last().unwrap(),
        replay_count
    );
    sent
}

#[test]
fn desktop_phone_simultaneous_subscriptions_and_exactly_once_replay() {
    offline_test(|root| async move {
        let h = TestHarness::start_at(&root, None).await;
        let workspace = root.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.as_path().join("marker.txt"), "offline-marker").unwrap();
        let cookie = h.pair_web("desktop-phone");
        let (mut desktop, sid) = init_and_sub(
            &h,
            &cookie,
            "dual",
            workspace.as_path().to_str().unwrap(),
            "vanilla_classic",
        )
        .await;
        // init_and_sub 尚未排空同步屏障；此处排空后再开始回合。/ Drain the initial synchronization barrier before sending.
        while frame(&mut desktop).await["method"] != "subscription.synced" {}
        let mut phone = h.connect_ws(&cookie).await;
        initialize_client(&mut phone, "phone").await;
        let (cursor, _) = subscribe(&mut phone, &sid, None).await;
        h.provider.push_events_script(
            vec![
                ModelEvent::ToolCall {
                    call_id: CallId::new("read-once"),
                    name: "read".into(),
                    input: json!({"path":"marker.txt"}),
                },
                ModelEvent::Finished {
                    finish_reason: "tool_calls".into(),
                    native_finish_reason: None,
                },
            ],
            Duration::from_millis(75),
        );
        h.provider.push_text_script(&["offline-marker"]);
        let reconnect = async {
            let mut ws = h.connect_ws(&cookie).await;
            initialize_client(&mut ws, "phone-resumed").await;
            ws
        };
        let events = reconnect_turn(phone, &mut desktop, &sid, cursor, reconnect, "offline").await;
        assert_eq!(
            h.provider.take_requests().len(),
            2,
            "one tool request plus final response, no duplicated turn"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e["type"] == "tool.state" && e["data"]["state"] == "completed")
                .count(),
            1
        );
    });
}

/// 仅终止本测试启动的进程树，不碰用户现有 Node/AGY。/ Kill only this test's process tree, never existing user processes.
struct ServeGuard(Child, Option<String>);
impl Drop for ServeGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let status = harness_process::command("taskkill")
                .args(["/PID", &self.0.id().to_string(), "/T", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            assert!(
                status.is_ok_and(|s| s.success()),
                "could not clean serve process tree"
            );
        }
        #[cfg(not(windows))]
        {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
        // 强杀不会运行桥接析构，只删除本测试会话的 agent。/ Forced termination skips bridge destructors; remove only this test session agent.
        if let (Some(sid), Some(dir)) = (
            self.1.as_deref(),
            harness_providers::agy_bridge::default_agents_dir(),
        ) {
            harness_providers::agy_bridge::remove_session_agent(&dir, sid)
                .expect("remove test AGY agent");
        }
    }
}
async fn external_ws(
    ip: Ipv4Addr,
    port: u16,
    cookie: Option<&str>,
    bearer: Option<&str>,
) -> WsConn {
    let mut req = format!("ws://{ip}:{port}/rpc")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    if let Some(c) = cookie {
        req.headers_mut()
            .insert("origin", format!("http://{ip}:{port}").parse().unwrap());
        req.headers_mut().insert("cookie", c.parse().unwrap());
    }
    if let Some(b) = bearer {
        req.headers_mut()
            .insert("authorization", format!("Bearer {b}").parse().unwrap());
    }
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    initialize_client(&mut ws, "personal-live").await;
    ws
}
/// CLI 1.5.9 未公布独立 agent 根目录；任何已有 Harness agent 都让 live 测试拒绝启动。/ CLI 1.5.9 exposes no agent-root override; refuse live tests if any Harness agent exists.
fn refuse_existing_agy_agents(dir: &std::path::Path) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_name().to_string_lossy().starts_with("harness-")
            && entry.file_type().map_err(|e| e.to_string())?.is_dir()
        {
            return Err(format!(
                "live acceptance requires no existing Harness AGY agents: {}",
                entry.path().display()
            ));
        }
    }
    Ok(())
}
#[test]
fn live_preflight_preserves_foreign_agy_agents_and_refuses_startup() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("harness-user-session")).unwrap();
    let file = dir.path().join("harness-user-session/agent.md");
    std::fs::write(&file, "user agent").unwrap();
    assert!(refuse_existing_agy_agents(dir.path()).is_err());
    assert_eq!(std::fs::read_to_string(file).unwrap(), "user agent");
    std::fs::remove_dir_all(dir.path().join("harness-user-session")).unwrap();
    assert!(refuse_existing_agy_agents(dir.path()).is_ok());
}

async fn live_backend(kind: &str, model: &str) {
    if let Some(dir) = harness_providers::agy_bridge::default_agents_dir() {
        refuse_existing_agy_agents(&dir)
            .expect("stop existing Harness sessions before live acceptance");
    }
    assert_eq!(
        std::env::var("HARNESS_W16B_LIVE").as_deref(),
        Ok("1"),
        "set HARNESS_W16B_LIVE=1 to spend live quota"
    );
    use harness_cli::config::{AppConfig, ProviderConfig};
    let root = tempfile::Builder::new()
        .prefix("harness-w16b-")
        .tempdir()
        .unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let marker = format!("W16b-{}-{}", std::process::id(), now_ms());
    std::fs::write(workspace.join("marker.txt"), &marker).unwrap();
    let mut cfg = AppConfig::default();
    cfg.providers = vec![ProviderConfig {
        id: "live".into(),
        kind: kind.into(),
        base_url: if kind == "responses" {
            std::env::var("HARNESS_W16B_API_URL").expect("HARNESS_W16B_API_URL")
        } else {
            format!("cli://{kind}")
        },
        api_key_env: if kind == "responses" {
            "HARNESS_W16B_API_KEY".into()
        } else {
            String::new()
        },
        models: vec![model.into()], ..Default::default()
    }];
    for t in [
        &mut cfg.tiers.low,
        &mut cfg.tiers.med,
        &mut cfg.tiers.high,
        &mut cfg.tiers.xhigh,
    ] {
        t.primary.provider_id = "live".into();
        t.primary.model_id = model.into();
        t.primary.default_thinking = ThinkingLevel::Off;
        t.fallback = None;
    }
    let config = root.path().join("config.json");
    std::fs::write(&config, serde_json::to_vec(&cfg).unwrap()).unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let ip = harness_server::lan::primary_lan_address().expect("private LAN IPv4 required");
    let auth = root.path().join("auth");
    let mut guard = ServeGuard(
        harness_process::command(env!("CARGO_BIN_EXE_harness"))
            .args([
                "serve",
                "--no-open",
                "--port",
                &port.to_string(),
                "--lan-address",
                &ip.to_string(),
            ])
            .arg("--config")
            .arg(&config)
            .arg("--auth-dir")
            .arg(&auth)
            .arg("--data-dir")
            .arg(root.path().join("data"))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
        None,
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    while TcpStream::connect((ip, port)).is_err() {
        assert!(guard.0.try_wait().unwrap().is_none(), "serve exited");
        assert!(tokio::time::Instant::now() < deadline, "serve not ready");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let master = std::fs::read_to_string(auth.join("auth.key")).unwrap();
    let mut desktop = external_ws(Ipv4Addr::LOCALHOST, port, None, Some(master.trim())).await;
    let (pair,_)=rpc_call(&mut desktop,"pair","device.pair.create",json!({"scopes":["read","send","approve"],"ttl_seconds":120,"label":"w16b-phone","command":cmd_envelope("pair")})).await;
    assert!(pair["error"].is_null(), "{pair}");
    let code = pair["result"]["code"].as_str().unwrap();
    let body = json!({"code_or_token":code,"label":"w16b-phone","client_kind":"web"}).to_string();
    let mut stream = TcpStream::connect((ip, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(stream,"POST /auth/pair/consume HTTP/1.1\r\nHost: {ip}:{port}\r\nOrigin: http://{ip}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let cookie = response
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("set-cookie")
                .then(|| v.trim().split(';').next().unwrap().to_owned())
        })
        .unwrap();
    let mut phone = external_ws(ip, port, Some(&cookie), None).await;
    let (f, _) = rpc_call(
        &mut desktop,
        "features",
        "features.set",
        json!({"scope":"machine","preset":"vanilla_classic","command":cmd_envelope("preset")}),
    )
    .await;
    assert!(f["error"].is_null(), "{f}");
    let (c,_)=rpc_call(&mut desktop,"create","session.create",json!({"workspace_id":workspace.to_str().unwrap(),"title":"W16b live","baseline_tier":"med","policy_id":"default","command":cmd_envelope("create")})).await;
    assert!(c["error"].is_null(), "{c}");
    let sid = c["result"]["session_id"].as_str().unwrap();
    if kind == "agy" {
        guard.1 = Some(sid.to_owned());
    }
    let (desktop_cursor, _) = subscribe(&mut desktop, sid, None).await;
    let (phone_cursor, _) = subscribe(&mut phone, sid, None).await;
    let events = if kind == "responses" {
        let reconnect = external_ws(Ipv4Addr::LOCALHOST, port, None, Some(master.trim()));
        let events = reconnect_turn(
            desktop,
            &mut phone,
            sid,
            desktop_cursor,
            reconnect,
            "responses-desktop",
        )
        .await;
        drop(phone);
        events
    } else {
        let reconnect = external_ws(ip, port, Some(&cookie), None);
        let events = reconnect_turn(
            phone,
            &mut desktop,
            sid,
            phone_cursor,
            reconnect,
            &format!("{kind}-phone"),
        )
        .await;
        drop(desktop);
        events
    };
    let serialized = serde_json::to_string(&events).unwrap();
    assert!(
        serialized.contains(&marker),
        "tool must read the random marker: {serialized}"
    );
    let tools: Vec<_> = events
        .iter()
        .filter(|e| e["type"].as_str().is_some_and(|s| s.starts_with("tool.")))
        .collect();
    assert_eq!(
        tools
            .iter()
            .filter(|e| e["data"]["state"] == "completed")
            .count(),
        1,
        "exactly one real tool completion required"
    );
    assert!(
        tools.iter().all(|e| e["data"]["error"].is_null()),
        "tool must succeed"
    );
    println!(
        "[W16b live] backend={kind} model={model} marker={marker} tools={}",
        serde_json::to_string(&tools).unwrap()
    );
    let messages: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "message.finalized")
        .collect();
    let answers: Vec<_> = messages
        .iter()
        .filter(|e| e["data"]["role"] == "assistant")
        .map(|e| e["data"]["text"].as_str().unwrap_or("").trim())
        .collect();
    assert_eq!(
        answers.last().copied(),
        Some(marker.as_str()),
        "assistant must return the tool result"
    );
    println!(
        "[W16b evidence] backend={kind} model={model} answer={marker} tools={}",
        tools
            .iter()
            .map(|e| format!(
                "{}:{}:{}",
                e["data"]["call_id"].as_str().unwrap_or("?"),
                e["data"]["name"].as_str().unwrap_or("?"),
                e["data"]["state"].as_str().unwrap_or("?")
            ))
            .collect::<Vec<_>>()
            .join(",")
    );
    println!(
        "[W16b live] results={}",
        serde_json::to_string(&messages).unwrap()
    );
    drop(guard);
    root.close().expect("remove live temporary directory");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "真实 API/局域网验收，需要显式环境变量 / live API and LAN, explicit opt-in required"]
async fn live_api_and_lan_reconnect() {
    let model = std::env::var("HARNESS_W16B_API_MODEL").unwrap_or_else(|_| "gpt-5.6-luna".into());
    live_backend("responses", &model).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "真实 Claude 登录与额度 / live Claude login and quota"]
async fn live_claude_haiku_and_lan_reconnect() {
    live_backend("claude-bridge", "haiku").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "真实 AGY Hydrogen 额度，绝不使用 Argon / live Hydrogen only, never Argon"]
async fn live_agy_hydrogen_and_lan_reconnect() {
    live_backend("agy", "gemini-4-hydrogen-high").await;
}
