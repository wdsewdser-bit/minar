//! P1a 端到端集成验收测试（W11，不联网）/ P1a end-to-end acceptance tests (W11, offline).
//!
//! 覆盖：
//! - 假 RequestProvider（录制流）在本机起完整服务
//! - WS 客户端走完：配对 -> initialize -> session.create -> event.subscribe -> turn.send -> 流式 live.block 与 message.finalized -> 断线 -> resume 零丢失零重复
//! - 极限省额模式（ultra_saver 全开）与原生经典模式（vanilla_classic 全关）双模式全链路
//! - tier.set 改绑档位后，下一回合确实走新档位/模型
//! - 静态 web/dist 托管与缺失降级

use std::{
    collections::{BTreeSet, VecDeque},
    future::Future,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    pin::Pin,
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
    ids::ProviderId,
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
}

impl FakeRecordedProvider {
    fn new() -> Self {
        Self {
            recorded_requests: Arc::new(Mutex::new(Vec::new())),
            scripts: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn push_text_script(&self, chunks: &[&str]) {
        let mut events: Vec<ModelEvent> = chunks
            .iter()
            .map(|c| ModelEvent::TextDelta {
                text: (*c).to_owned(),
            })
            .collect();
        events.push(ModelEvent::Usage {
            usage: TokenUsage {
                input_tokens: 12,
                output_tokens: 6,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                reasoning_tokens: None,
                cache_write_known: false,
                cache_write_5m_tokens: None,
                cache_write_1h_tokens: None,
                quota_bucket_id: None,
            },
        });
        events.push(ModelEvent::Finished {
            finish_reason: "stop".to_owned(),
            native_finish_reason: Some("end_turn".to_owned()),
        });
        self.scripts.lock().expect("scripts").push_back(RecordedScript {
            chunks: events,
            delay_per_chunk: Duration::from_millis(45),
        });
    }

    fn take_requests(&self) -> Vec<PreparedRequest> {
        std::mem::take(&mut *self.recorded_requests.lock().expect("requests"))
    }
}

impl RequestProvider for FakeRecordedProvider {
    fn capabilities(&self) -> RequestCapabilities {
        RequestCapabilities::default()
    }

    fn prepare(&self, request: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.recorded_requests
            .lock()
            .expect("requests")
            .push(request.clone());
        let payload = serde_json::to_value(&request).map_err(|e| ProviderError::Protocol {
            message: e.to_string(),
        })?;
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
        _request: WireRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let script = self.scripts.lock().expect("scripts").pop_front();
        Box::pin(async move {
            let s = script.unwrap_or(RecordedScript {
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
    _dir: tempfile::TempDir,
}

impl Drop for TestHarness {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

impl TestHarness {
    async fn start(web_dist: Option<std::path::PathBuf>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let auth_dir = dir.path().join("auth");
        let data_dir = dir.path().join("data");
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let host = format!("127.0.0.1:{port}");
        let origin = format!("http://127.0.0.1:{port}");

        let store = Store::open(StoreConfig::new(data_dir)).unwrap();
        let mut server = Server::new(store.clone(), Allowlist::new(vec![host], vec![origin]).unwrap()).unwrap();

        let provider = Arc::new(FakeRecordedProvider::new());
        let registry = Arc::new(ProviderRegistry::new(server.dispatcher.clone()));
        registry.register(ProviderEntry {
            id: "fake".to_owned(),
            kind: "anthropic".to_owned(),
            base_url: "http://127.0.0.1:0".to_owned(),
            models: vec!["model-a".to_owned(), "model-b".to_owned()],
            has_key: true,
            provider: Some(Arc::clone(&provider) as Arc<dyn RequestProvider>),
        });

        let bindings = vec![
            TierBindingInfo {
                tier: Tier::Low,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("fake"),
                    model_id: "model-a".to_owned(),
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
                    model_id: "model-b".to_owned(),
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
            _dir: dir,
        }
    }

    fn http_raw(&self, method: &str, path: &str, origin: Option<&str>, body: Option<&str>) -> String {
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

async fn run_full_chain_for_preset(
    harness: &TestHarness,
    token: &str,
    preset: &str,
    expected_prefetch_action: &str,
) {
    let mut ws = harness.connect_ws(token).await;

    // 1. initialize，核对 capabilities.methods
    let (init_resp, _) = rpc_call(
        &mut ws,
        "init-1",
        "initialize",
        json!({
            "client": {"name": "p1a-test", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-1"
        }),
    )
    .await;
    assert!(init_resp["error"].is_null(), "init failed: {init_resp}");
    let methods = init_resp["result"]["capabilities"]["methods"]
        .as_array()
        .expect("methods array");
    for required in [
        "session.create",
        "session.list",
        "turn.send",
        "turn.interrupt",
        "permission.reply",
        "tier.set",
        "features.set",
        "event.subscribe",
    ] {
        assert!(
            methods.iter().any(|m| m.as_str() == Some(required)),
            "missing capability {required}"
        );
    }
    let log_epoch = init_resp["result"]["log_epoch"]
        .as_str()
        .expect("log_epoch")
        .to_owned();

    // 2. 切换特性预设（极限省额模式 vs 原生经典模式）
    let (fset_resp, _) = rpc_call(
        &mut ws,
        "fset-1",
        "features.set",
        json!({
            "scope": "machine",
            "preset": preset,
            "command": cmd_envelope(&format!("cmd-fset-{preset}")),
        }),
    )
    .await;
    assert!(fset_resp["error"].is_null(), "features.set failed: {fset_resp}");

    let (fget_resp, _) = rpc_call(
        &mut ws,
        "fget-1",
        "features.get",
        json!({"scope": "machine"}),
    )
    .await;
    assert_eq!(fget_resp["result"]["active_preset"], json!(preset));

    // 3. session.create + session.list
    let (create_resp, _) = rpc_call(
        &mut ws,
        "sc-1",
        "session.create",
        json!({
            "workspace_id": format!("ws-{preset}"),
            "title": format!("Session {preset}"),
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_envelope(&format!("cmd-sc-{preset}")),
        }),
    )
    .await;
    assert!(create_resp["error"].is_null(), "session.create failed: {create_resp}");
    let session_id = create_resp["result"]["session_id"]
        .as_str()
        .expect("session_id")
        .to_owned();

    let (list_resp, _) = rpc_call(&mut ws, "sl-1", "session.list", json!({})).await;
    assert!(list_resp["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["session_id"] == session_id));

    // 4. event.subscribe (baseline)
    let (sub_resp, _) = rpc_call(
        &mut ws,
        "sub-1",
        "event.subscribe",
        json!({
            "session_ids": [session_id],
            "include_global": false,
            "mode": "baseline",
        }),
    )
    .await;
    assert!(sub_resp["error"].is_null(), "subscribe failed: {sub_resp}");
    let sub_key = sub_resp["result"]["subscription_key"]
        .as_str()
        .expect("subscription_key")
        .to_owned();

    // 5. turn.send，接收流式 live.block 与 message.finalized
    harness
        .provider
        .push_text_script(&["hello ", "streaming ", "world!"]);
    let (turn_resp, mut pre_notifs) = rpc_call(
        &mut ws,
        "turn-1",
        "turn.send",
        json!({
            "session_id": session_id,
            "content": [{"type": "text", "text": "Say hello"}],
            "delivery": "queue",
            "command": cmd_envelope(&format!("cmd-turn1-{preset}")),
        }),
    )
    .await;
    assert!(turn_resp["error"].is_null(), "turn.send failed: {turn_resp}");

    let mut live_texts = Vec::new();
    let mut finalized_text = None;
    let mut prefetch_action = None;
    let mut last_gseq: u64 = 0;

    let collect_until = tokio::time::Instant::now() + Duration::from_secs(6);
    let mut buffered = std::mem::take(&mut pre_notifs);
    while tokio::time::Instant::now() < collect_until {
        let item = if !buffered.is_empty() {
            buffered.remove(0)
        } else {
            let msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
                .await
                .expect("stream timeout")
                .expect("ws closed")
                .expect("ws err");
            let Message::Text(t) = msg else { continue };
            serde_json::from_str(&t).unwrap()
        };
        match item["method"].as_str() {
            Some("stream.snapshot") => {
                if let Some(txt) = item["params"]["text"].as_str() {
                    live_texts.push(txt.to_owned());
                }
            }
            Some("event") => {
                if let Some(g) = item["params"]["gseq"].as_str().and_then(|s| s.parse::<u64>().ok())
                {
                    last_gseq = last_gseq.max(g);
                }
                match item["params"]["type"].as_str() {
                    Some("prefetch.completed") => {
                        prefetch_action = item["params"]["data"]["action"]
                            .as_str()
                            .map(str::to_owned);
                    }
                    Some("message.finalized") => {
                        finalized_text = item["params"]["data"]["text"]
                            .as_str()
                            .map(str::to_owned);
                        break;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    assert!(
        !live_texts.is_empty(),
        "[{preset}] expected streaming live.block notifications, got none"
    );
    assert_eq!(
        finalized_text.as_deref(),
        Some("hello streaming world!"),
        "[{preset}] expected finalized assistant text"
    );
    assert_eq!(
        prefetch_action.as_deref(),
        Some(expected_prefetch_action),
        "[{preset}] unexpected prefetch action"
    );
    assert!(last_gseq > 0, "[{preset}] expected non-zero gseq");

    // 6. 断线 -> 离线期间产生新回合 -> resume 补发零丢失零重复
    drop(ws);

    harness
        .provider
        .push_text_script(&["missed ", "while ", "offline"]);
    let mut ws2 = harness.connect_ws(token).await;
    let _ = rpc_call(
        &mut ws2,
        "init-2",
        "initialize",
        json!({
            "client": {"name": "p1a-test-2", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-2"
        }),
    )
    .await;
    let (sub2, _) = rpc_call(
        &mut ws2,
        "sub-2",
        "event.subscribe",
        json!({
            "session_ids": [session_id],
            "include_global": false,
            "mode": "baseline",
        }),
    )
    .await;
    assert!(sub2["error"].is_null());
    let (turn2, _) = rpc_call(
        &mut ws2,
        "turn-2",
        "turn.send",
        json!({
            "session_id": session_id,
            "content": [{"type": "text", "text": "Turn while offline"}],
            "delivery": "queue",
            "command": cmd_envelope(&format!("cmd-turn2-{preset}")),
        }),
    )
    .await;
    assert!(turn2["error"].is_null());
    // 等 ws2 确认第二回合已落库完成 / Wait for turn 2 to finalize on ws2.
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws2.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Message::Text(t) = msg else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["method"] == "event" && v["params"]["type"] == "message.finalized" {
            break;
        }
    }
    drop(ws2);

    // 原客户端用 last_gseq 做 resume，验证零丢失零重复
    let mut ws_resumed = harness.connect_ws(token).await;
    let _ = rpc_call(
        &mut ws_resumed,
        "init-r",
        "initialize",
        json!({
            "client": {"name": "p1a-test", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-1"
        }),
    )
    .await;
    let (res_resp, _) = rpc_call(
        &mut ws_resumed,
        "sub-r",
        "event.subscribe",
        json!({
            "session_ids": [session_id],
            "include_global": false,
            "mode": "resume",
            "cursor": {
                "subscription_key": sub_key,
                "log_epoch": log_epoch,
                "gseq": last_gseq.to_string(),
            }
        }),
    )
    .await;
    assert!(res_resp["error"].is_null(), "resume failed: {res_resp}");

    let mut resumed_gseqs = Vec::new();
    let mut resumed_finalized = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let Ok(Some(Ok(Message::Text(t)))) =
            tokio::time::timeout(Duration::from_millis(250), ws_resumed.next()).await
        else {
            if resumed_finalized.is_some() {
                break;
            }
            continue;
        };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["method"] == "event" {
            let g: u64 = v["params"]["gseq"].as_str().unwrap().parse().unwrap();
            assert!(
                g > last_gseq,
                "[{preset}] duplicate event gseq={g} <= cursor={last_gseq}"
            );
            resumed_gseqs.push(g);
            if v["params"]["type"] == "message.finalized" {
                resumed_finalized = v["params"]["data"]["text"].as_str().map(str::to_owned);
            }
        }
    }
    let unique: BTreeSet<u64> = resumed_gseqs.iter().copied().collect();
    assert_eq!(unique.len(), resumed_gseqs.len(), "[{preset}] duplicate gseqs in resume");
    assert_eq!(
        resumed_finalized.as_deref(),
        Some("missed while offline"),
        "[{preset}] resume missed finalized turn 2"
    );

    // 7. 未接线方法仍返回 CAPABILITY_UNSUPPORTED (-32007)
    let (unwired, _) = rpc_call(&mut ws_resumed, "unwired-1", "history.search", json!({"query": "x"})).await;
    assert_eq!(unwired["error"]["code"], -32007);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1a_end_to_end_dual_presets_resume_and_tier_rebind() {
    // 1) 未提供 web/dist 时服务不崩溃，根路径返回占位页
    let harness = TestHarness::start(None).await;
    let health = harness.http_raw("GET", "/healthz", None, None);
    assert!(health.starts_with("HTTP/1.1 200"));
    let root = harness.http_raw("GET", "/", None, None);
    assert!(root.starts_with("HTTP/1.1 200"));
    assert!(root.contains("Harness RPC v1"));

    let token = harness.pair_web("p1a-device");

    // 2) 极限省额模式（ultra_saver 全开）全链路
    run_full_chain_for_preset(&harness, &token, "ultra_saver", "pass").await;

    // 3) 原生经典模式（vanilla_classic 全关）全链路
    run_full_chain_for_preset(&harness, &token, "vanilla_classic", "disabled").await;

    // 4) tier.set 改绑 med 档位到 model-b，验证下一回合确实走新模型
    let mut ws = harness.connect_ws(&token).await;
    let _ = rpc_call(
        &mut ws,
        "init-t",
        "initialize",
        json!({
            "client": {"name": "p1a-tier", "version": "1.0"},
            "protocol": {"major": 1, "min_minor": 0, "max_minor": 0},
            "client_instance_id": "inst-tier"
        }),
    )
    .await;

    let (sc, _) = rpc_call(
        &mut ws,
        "sc-t",
        "session.create",
        json!({
            "workspace_id": "ws-tier",
            "title": "Tier Rebind Test",
            "baseline_tier": "med",
            "policy_id": "default",
            "command": cmd_envelope("cmd-sc-tier"),
        }),
    )
    .await;
    let sid = sc["result"]["session_id"].as_str().unwrap().to_owned();
    let _ = rpc_call(
        &mut ws,
        "sub-t",
        "event.subscribe",
        json!({"session_ids": [sid], "include_global": false, "mode": "baseline"}),
    )
    .await;

    // 第一回合应走初始绑定的 model-a
    let _ = harness.provider.take_requests();
    harness.provider.push_text_script(&["turn-a"]);
    let _ = rpc_call(
        &mut ws,
        "t-a",
        "turn.send",
        json!({
            "session_id": sid,
            "content": [{"type": "text", "text": "before rebind"}],
            "delivery": "queue",
            "command": cmd_envelope("cmd-t-a"),
        }),
    )
    .await;
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Message::Text(t) = msg else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["method"] == "event" && v["params"]["type"] == "message.finalized" {
            break;
        }
    }
    let reqs_before = harness.provider.take_requests();
    assert_eq!(reqs_before.last().unwrap().model_id, "model-a");

    // 调用 tier.set 将 med 档位改绑到 model-b + high thinking
    let (tset, _) = rpc_call(
        &mut ws,
        "tier-set-1",
        "tier.set",
        json!({
            "scope": "machine",
            "tier": "med",
            "primary": {
                "provider_id": "fake",
                "model_id": "model-b",
                "default_thinking": "high"
            },
            "command": cmd_envelope("cmd-tier-set"),
        }),
    )
    .await;
    assert!(tset["error"].is_null(), "tier.set failed: {tset}");

    // 下一回合必须走新档位/模型 model-b
    harness.provider.push_text_script(&["turn-b"]);
    let _ = rpc_call(
        &mut ws,
        "t-b",
        "turn.send",
        json!({
            "session_id": sid,
            "content": [{"type": "text", "text": "after rebind"}],
            "delivery": "queue",
            "command": cmd_envelope("cmd-t-b"),
        }),
    )
    .await;
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Message::Text(t) = msg else { continue };
        let v: Value = serde_json::from_str(&t).unwrap();
        if v["method"] == "event" && v["params"]["type"] == "message.finalized" {
            break;
        }
    }
    let reqs_after = harness.provider.take_requests();
    let last_req = reqs_after.last().expect("second turn request");
    assert_eq!(last_req.model_id, "model-b");
    assert_eq!(last_req.thinking, ThinkingLevel::High);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn static_web_dist_serves_index_and_assets_when_present() {
    let dist = tempfile::tempdir().unwrap();
    std::fs::write(dist.path().join("index.html"), "<html><body>Custom Web UI</body></html>").unwrap();
    std::fs::create_dir_all(dist.path().join("assets")).unwrap();
    std::fs::write(dist.path().join("assets/app.js"), "console.log('ok');").unwrap();

    let harness = TestHarness::start(Some(dist.path().to_path_buf())).await;
    let root = harness.http_raw("GET", "/", None, None);
    assert!(root.starts_with("HTTP/1.1 200"));
    assert!(root.contains("Custom Web UI"));

    let asset = harness.http_raw("GET", "/assets/app.js", None, None);
    assert!(asset.starts_with("HTTP/1.1 200"));
    assert!(asset.contains("console.log('ok')"));
}
