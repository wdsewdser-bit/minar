//! Real CLI + real temporary serve + local HTTP/SSE provider. Never touches port 8787.
use futures_util::{SinkExt, StreamExt};
use harness_cli::config::AppConfig;
use harness_server::auth::{now_ms, Auth};
use harness_store::{Store, StoreConfig};
use harness_types::DeviceScope;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
struct Provider {
    port: u16,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    disconnect_continue: std::sync::mpsc::Sender<()>,
}
impl Provider {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (disconnect_continue, disconnect_gate) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => serve_provider(stream, &disconnect_gate),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => panic!("{e}"),
                }
            }
        });
        Self {
            port,
            stop,
            worker: Some(worker),
            disconnect_continue,
        }
    }
}
impl Drop for Provider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.worker.take().unwrap().join();
    }
}
fn serve_provider(mut stream: TcpStream, disconnect_gate: &std::sync::mpsc::Receiver<()>) {
    // Windows hands the listener's non-blocking mode to the connection.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut buf = [0; 8192];
    let split = loop {
        let Ok(n) = stream.read(&mut buf) else { return };
        if n == 0 {
            return;
        }
        bytes.extend_from_slice(&buf[..n]);
        if let Some(i) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let headers = String::from_utf8_lossy(&bytes[..split]);
    let length = headers
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|s| s.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    let get = headers.starts_with("GET");
    while bytes.len() < split + length {
        let Ok(n) = stream.read(&mut buf) else { return };
        if n == 0 {
            return;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    if get {
        let body = r#"{"data":[{"id":"cli-mock"}]}"#;
        let _=write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n{}",body.len(),body);
        return;
    }
    let request: Value = serde_json::from_slice(&bytes[split..split + length]).unwrap();
    let messages = request["messages"].as_array().unwrap();
    let prompt = messages
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .map(|m| m["content"].to_string())
        .unwrap_or_default();
    if prompt.contains("FAIL_TEST") {
        let _ = write!(
            stream,
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }
    let has_tool = messages
        .iter()
        .rev()
        .take_while(|m| m["role"] != "user")
        .any(|m| m["role"] == "tool");
    let mut deltas = vec![];
    if prompt.contains("APPROVE_TEST") && !has_tool {
        let tool = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == "write")
            .expect("balanced preset must advertise write");
        let args=json!({"path":"approved.txt","content":"approved by CLI\n","rationale":"Create the requested test fixture file in the isolated workspace"}).to_string();
        deltas.push(json!({"tool_calls":[{"index":0,"id":"cli-call","type":"function","function":{"name":tool["function"]["name"],"arguments":args}}]}));
    } else {
        deltas.push(json!({"reasoning_content":"private deliberation not printed verbatim"}));
        if prompt.contains("LONG_TEST") {
            deltas.push(json!({"content":"L".repeat(45000)}));
        } else if prompt.contains("SLOW_TEST") {
            deltas.push(json!({"content":"slow prefix "}));
            deltas.push(json!({"content":"slow suffix"}));
        } else {
            deltas.push(json!({"content":"hello "}));
            deltas.push(json!({"content":"from mock"}));
        }
    }
    let finish = if prompt.contains("APPROVE_TEST") && !has_tool {
        "tool_calls"
    } else {
        "stop"
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    );
    for (i, delta) in deltas.into_iter().enumerate() {
        let _ = write!(
            stream,
            "data: {}\n\n",
            json!({"id":"cli","object":"chat.completion.chunk","model":"cli-mock","choices":[{"index":0,"delta":delta,"finish_reason":null}]})
        );
        let _ = stream.flush();
        if i == 0 && prompt.contains("DISCONNECT_TEST") {
            disconnect_gate.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        thread::sleep(Duration::from_millis(if prompt.contains("CTRL_C") {
            6000
        } else if prompt.contains("SLOW_TEST") {
            1500
        } else {
            100
        }));
    }
    if prompt.contains("DISCONNECT_TEST") || prompt.contains("JSON_NO_STREAM") {
        let _ = write!(stream, "data: {}\n\n", json!({
            "id":"cli","object":"chat.completion.chunk","model":"cli-mock","choices":[],
            "usage":{"prompt_tokens":37,"completion_tokens":11,"total_tokens":48}
        }));
    }
    let _ = write!(
        stream,
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"id":"cli","object":"chat.completion.chunk","model":"cli-mock","choices":[{"index":0,"delta":{},"finish_reason":finish}]})
    );
}
struct Fixture {
    server: Process,
    _provider: Provider,
    store: Store,
    url: String,
    token: PathBuf,
    counter: usize,
    dir: tempfile::TempDir,
}
impl Fixture {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let provider = Provider::start();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert_ne!(port, 8787);
        let mut cfg = serde_json::to_value(AppConfig::default()).unwrap();
        cfg["schema_version"] = json!(20);
        cfg["providers"] = json!([{"id":"cli-fixture","kind":"chat_completions","base_url":format!("http://127.0.0.1:{}/v1",provider.port),"api_key_env":"HARNESS_CLI_FIXTURE_KEY","models":["cli-mock"]}]);
        for tier in ["low", "med", "high", "xhigh"] {
            cfg["tiers"][tier] = json!({"primary":{"provider_id":"cli-fixture","model_id":"cli-mock","default_thinking":"off"},"fallback":null});
        }
        cfg["decision_api"]["api_key_env"] = json!("HARNESS_CLI_NO_DECISION_KEY");
        cfg["decision_api"]["endpoint"] =
            json!(format!("http://127.0.0.1:{}/unused", provider.port));
        cfg["decision_api"]["prefetch_mode"] = json!("local");
        std::fs::write(dir.path().join("config.json"), cfg.to_string()).unwrap();
        // Complete migrations before serve starts; avoid competing first-open migrations.
        let store = Store::open(StoreConfig::new(dir.path().join("data"))).unwrap();
        let log = std::fs::File::create(dir.path().join("serve.log")).unwrap();
        let server = Process(
            harness_process::command(env!("CARGO_BIN_EXE_harness"))
                .args([
                    "serve",
                    "--no-open",
                    "--port",
                    &port.to_string(),
                    "--config",
                ])
                .arg(dir.path().join("config.json"))
                .arg("--auth-dir")
                .arg(dir.path().join("auth"))
                .arg("--data-dir")
                .arg(dir.path().join("data"))
                .env("HARNESS_CLI_FIXTURE_KEY", "fixture-only")
                .env_remove("HARNESS_CLI_NO_DECISION_KEY")
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        let mut fixture = Self {
            token: dir.path().join("cli-token"),
            url: format!("http://127.0.0.1:{port}"),
            store,
            dir,
            server,
            _provider: provider,
            counter: 0,
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                Instant::now() < deadline && fixture.server.0.try_wait().unwrap().is_none(),
                "serve startup: {}",
                std::fs::read_to_string(fixture.dir.path().join("serve.log")).unwrap()
            );
            thread::sleep(Duration::from_millis(30));
        }
        fixture
    }
    fn code(&self) -> String {
        let auth = Auth::new(self.store.clone());
        auth.create_pair_short(
            &auth.local_admin().unwrap(),
            vec![
                DeviceScope::Read,
                DeviceScope::Send,
                DeviceScope::Exec,
                DeviceScope::Manage,
                DeviceScope::Approve,
            ],
            300,
            now_ms(),
        )
        .unwrap()
        .0
    }
    fn cli(&mut self, args: &[&str], stdin: &str) -> (i32, String, String) {
        self.counter += 1;
        let out = self.dir.path().join(format!("out-{}", self.counter));
        let err = self.dir.path().join(format!("err-{}", self.counter));
        let mut child = Process(
            harness_process::command(env!("CARGO_BIN_EXE_harness"))
                .args(args)
                .arg("--url")
                .arg(&self.url)
                .env("HARNESS_CLI_TOKEN_FILE", &self.token)
                .current_dir(self.dir.path())
                .stdin(Stdio::piped())
                .stdout(std::fs::File::create(&out).unwrap())
                .stderr(std::fs::File::create(&err).unwrap())
                .spawn()
                .unwrap(),
        );
        child
            .0
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(45);
        let status = loop {
            if let Some(s) = child.0.try_wait().unwrap() {
                break s;
            }
            assert!(
                Instant::now() < deadline,
                "CLI timeout: {}\nserve: {}\nevents: {:?}",
                std::fs::read_to_string(&err).unwrap(),
                std::fs::read_to_string(self.dir.path().join("serve.log")).unwrap(),
                self.store
                    .read_with(|c| {
                        let mut q = c.prepare(
                            "SELECT type,payload_json FROM event ORDER BY gseq DESC LIMIT 8",
                        )?;
                        let rows = q
                            .query_map([], |r| {
                                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                            })?
                            .collect::<std::result::Result<Vec<_>, _>>()?;
                        Ok(rows)
                    })
                    .unwrap()
            );
            thread::sleep(Duration::from_millis(20));
        };
        (
            status.code().unwrap_or(-1),
            std::fs::read_to_string(out).unwrap(),
            std::fs::read_to_string(err).unwrap(),
        )
    }
    fn devices(&self) -> u64 {
        self.store
            .read_with(|c| {
                Ok(
                    c.query_row("SELECT count(*) FROM device WHERE label='CLI'", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap()
    }
    async fn setup(&self) {
        // Test administration uses the temporary daemon's own master key, never the production one.
        let key = std::fs::read_to_string(self.dir.path().join("auth/auth.key")).unwrap();
        let mut rpc = TestRpc::connect(&self.url, &key).await;
        rpc.call(
            "features.set",
            json!({"scope":"machine","preset":"balanced"}),
        )
        .await;
    }
    async fn session(&self, workspace: &Path) -> String {
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&self.token).unwrap()).unwrap();
        let mut rpc = TestRpc::connect(&self.url, saved["token"].as_str().unwrap()).await;
        rpc.call("session.create",json!({"workspace_path":workspace,"title":"approval fixture","features_override":{"tool_surface_mode":"classic_tools","enable_rationale":false,"enable_prefetch":false}})).await["session_id"].as_str().unwrap().into()
    }
}
struct TestRpc {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    id: u64,
    notifications: std::collections::VecDeque<Value>,
}
impl TestRpc {
    async fn connect(url: &str, key: &str) -> Self {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = format!("{}/rpc", url.replacen("http", "ws", 1))
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {key}").parse().unwrap());
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
        let (ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let mut rpc = Self {
            ws,
            id: 0,
            notifications: Default::default(),
        };
        rpc.call("initialize",json!({"client":{"name":"fixture","version":"1"},"protocol":{"major":1,"min_minor":0,"max_minor":0},"features":[],"client_instance_id":"cli-test"})).await;
        rpc
    }
    async fn call(&mut self, method: &str, mut params: Value) -> Value {
        self.id += 1;
        params["command"] =
            json!({"id":format!("fixture-{}-{}",self.id,now_ms()),"created_at_ms":now_ms()});
        if matches!(
            method,
            "initialize" | "event.subscribe" | "session.list" | "session.get" | "message.content"
        ) {
            params.as_object_mut().unwrap().remove("command");
        }
        self.ws
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"jsonrpc":"2.0","id":self.id.to_string(),"method":method,"params":params})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        loop {
            let frame = self.ws.next().await.unwrap().unwrap();
            if let tokio_tungstenite::tungstenite::Message::Text(text) = frame {
                let v: Value = serde_json::from_str(&text).unwrap();
                if v["id"] == self.id.to_string() {
                    assert!(v.get("error").is_none(), "{method}: {v}");
                    return v["result"].clone();
                }
                self.notifications.push_back(v);
            }
        }
    }
}
include!("support/client_sync.rs");
include!("support/local_cli.rs");
include!("support/tui_sync.rs");

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_resumes_after_disconnect_and_persists_reported_usage() {
    run_through_disconnect(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_recovers_through_baseline_when_resume_cursor_expires() {
    run_through_disconnect(true).await;
}

async fn run_through_disconnect(expire_cursor: bool) {
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::{client::IntoClientRequest, handshake::server::{Request, Response}, Message},
    };

    let mut f = Fixture::start();
    f.setup().await;
    assert_eq!(f.cli(&["sessions"], "").0, 0);
    let sid = f.session(f.dir.path()).await;
    let mut credential: Value = serde_json::from_slice(&std::fs::read(&f.token).unwrap()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("{}/rpc", f.url.replacen("http", "ws", 1));
    f.url = format!("http://{}", listener.local_addr().unwrap());
    credential["url"] = json!(f.url);
    f.token = f.dir.path().join("proxy-token");
    std::fs::write(&f.token, credential.to_string()).unwrap();
    let store = f.store.clone();
    let stream = sid.clone();
    let continue_run = f._provider.disconnect_continue.clone();
    let proxy = tokio::spawn(async move {
        let mut last_delivered = Value::Null;
        for reconnecting in [false, true] {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut request = upstream.as_str().into_client_request().unwrap();
            let mut client = accept_hdr_async(tcp, |incoming: &Request, mut result: Response| {
                request.headers_mut().insert("Authorization", incoming.headers()["Authorization"].clone());
                result.headers_mut().insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
                Ok(result)
            }).await.unwrap();
            request.headers_mut().insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
            let (mut server, _) = tokio_tungstenite::connect_async(request).await.unwrap();
            let mut saw_resume = false;
            let mut saw_fallback = false;
            loop {
                tokio::select! {
                    frame = client.next() => {
                        let frame = frame.unwrap().unwrap();
                        if let Message::Text(text) = &frame {
                            let rpc: Value = serde_json::from_str(text).unwrap();
                            if reconnecting && rpc["method"] == "event.subscribe" {
                                match rpc["params"]["mode"].as_str() {
                                    Some("resume") => {
                                        assert_eq!(rpc["params"]["cursor"]["gseq"], last_delivered);
                                        saw_resume = true;
                                        if expire_cursor {
                                            client.send(Message::Text(json!({"jsonrpc":"2.0","id":rpc["id"],"error":{"code":-32012,"message":"CURSOR_EXPIRED"}}).to_string().into())).await.unwrap();
                                            continue;
                                        }
                                    }
                                    Some("baseline") => { assert!(saw_resume && expire_cursor); saw_fallback = true; }
                                    _ => panic!("invalid subscription mode"),
                                }
                            }
                        }
                        server.send(frame).await.unwrap();
                    }
                    frame = server.next() => {
                        let frame = frame.unwrap().unwrap();
                        let payload = match &frame {
                            Message::Text(text) => serde_json::from_str::<Value>(text).unwrap(),
                            _ => Value::Null,
                        };
                        client.send(frame).await.unwrap();
                        let params = &payload["params"];
                        if !reconnecting && params["type"] == "message.part" {
                            last_delivered = params["gseq"].clone();
                            break;
                        }
                        let terminal = params["type"] == "run.finished"
                            || params["timeline"].as_array().is_some_and(|events| events.iter().any(|e| e["type"] == "run.finished"));
                        if reconnecting && terminal {
                            assert!(saw_resume);
                            assert_eq!(saw_fallback, expire_cursor);
                            return;
                        }
                    }
                }
            }
            drop(client);
            drop(server);
            let finished = || store.read_with(|c| Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND type='run.finished')", [&stream], |r| r.get::<_, bool>(0),
            )?)).unwrap();
            assert!(!finished(), "the original client must disconnect before the provider completes");
            continue_run.send(()).unwrap();
            // Do not reconnect upstream until the run has finished without any subscriber.
            tokio::time::timeout(Duration::from_secs(10), async {
                while !finished() { tokio::time::sleep(Duration::from_millis(20)).await; }
            }).await.unwrap();
        }
        panic!("did not deliver replayed run.finished");
    });

    let result = f.cli(&["run", "DISCONNECT_TEST", "--session", &sid, "--json", "--no-autostart"], "");
    assert_eq!(result.0, 0, "{}", result.2);
    assert!(result.2.contains("subscription disconnected"), "{}", result.2);
    proxy.await.unwrap();
    let events: Vec<Value> = result.1.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(events.iter().filter(|v| v["params"]["type"] == "run.started").count(), 1);
    assert_eq!(events.iter().filter(|v| v["params"]["type"] == "run.finished").count(), 1);
    assert!(events.iter().any(|v| v["params"]["type"] == "run.finished" && v["params"]["data"]["status"] == "succeeded"));
    let mut ids = std::collections::HashSet::new();
    assert!(events.iter().filter_map(|v| v["params"]["event_id"].as_str()).all(|id| ids.insert(id)));
    let (inputs, usage) = f.store.read_with(|c| {
        let inputs: u64 = c.query_row("SELECT count(*) FROM event WHERE stream_id=?1 AND type='input.enqueued'", [&sid], |r| r.get(0))?;
        let usage = c.query_row("SELECT u.source,u.input_uncached,u.output_total FROM usage u JOIN run r ON r.id=u.run_id WHERE r.session_id=?1", [&sid], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?, r.get::<_, u64>(2)?))
        })?;
        Ok((inputs, usage))
    }).unwrap();
    assert_eq!(inputs, 1);
    assert_eq!(usage, ("reported".to_owned(), 37, 11));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_serve_cli_roundtrip_and_demo() {
    let mut f = Fixture::start();
    f.setup().await;
    let code = f.code();
    let result = f.cli(&["run", "OUTPUT_TEST"], &format!("{code}\n"));
    println!("$ harness run OUTPUT_TEST\n{}[exit {}]", result.1, result.0);
    assert_eq!(result.0, 0, "{}", result.2);
    assert_eq!(result.1, "hello from mock\n");
    assert_eq!(f.devices(), 1);
    let unmapped:u64=f.store.read_with(|c|Ok(c.query_row("SELECT count(*) FROM event r WHERE r.type='run.started' AND NOT EXISTS(SELECT 1 FROM event i WHERE i.stream_id=r.stream_id AND i.type='input.enqueued' AND json_extract(i.payload_json,'$.input_id')=json_extract(r.payload_json,'$.input_ids[0]'))",[],|r|r.get(0))?)).unwrap();
    assert_eq!(
        unmapped, 0,
        "turn.send acceptance must correlate with run.started"
    );
    let credential = std::fs::read(&f.token).unwrap();
    let result = f.cli(&["run", "JSON_TEST", "--json"], "");
    println!("$ harness run JSON_TEST --json");
    assert_eq!(result.0, 0, "{}", result.2);
    let events: Vec<Value> = result
        .1
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(events
        .iter()
        .any(|v| v["params"]["type"] == "run.finished"
            && v["params"]["data"]["status"] == "succeeded"));
    assert!(events.iter().any(|v| v["method"] == "stream.snapshot"));
    let mut live = None::<harness_types::events::LiveBlock>;
    let mut deltas = 0;
    for event in &events {
        match event["method"].as_str() {
            Some("stream.snapshot") => {
                live = Some(serde_json::from_value(event["params"].clone()).unwrap());
            }
            Some("stream.delta") => {
                let delta = serde_json::from_value(event["params"].clone()).unwrap();
                assert!(live.as_mut().expect("delta requires a prior snapshot").apply_delta(delta));
                deltas += 1;
            }
            _ => {}
        }
    }
    assert!(deltas > 0, "the opted-in JSON CLI must emit deltas, not re-expanded snapshots");
    assert_eq!(live.unwrap().text, "hello from mock");
    for event in events
        .iter()
        .filter(|v| v["params"]["type"] == "run.finished")
    {
        println!("{event}");
    }
    println!("[exit {}]", result.0);
    assert_eq!(std::fs::read(&f.token).unwrap(), credential);
    assert_eq!(f.devices(), 1);
    let result = f.cli(&["run", "LONG_TEST"], "");
    assert_eq!(result.0, 0, "{}", result.2);
    assert_eq!(result.1.trim_end().len(), 45000);
    let long_sid = result
        .2
        .lines()
        .find_map(|line| line.strip_prefix("Session: "))
        .unwrap()
        .to_owned();
    let history = f.cli(&["chat", "--session", &long_sid], "/exit\n");
    assert_eq!(history.0, 0, "{}", history.2);
    assert!(
        history.1.contains(&"L".repeat(45000)),
        "baseline must retrieve complete deferred message content"
    );
    let result = f.cli(&["run", "FAIL_TEST"], "");
    println!("$ harness run FAIL_TEST\n{}[exit {}]", result.2, result.0);
    assert_eq!(result.0, 1);
    let failed_json = f.cli(&["run", "FAIL_TEST", "--json"], "");
    assert_eq!(failed_json.0, 1);
    assert!(failed_json
        .1
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .any(
            |e| e["params"]["type"] == "run.finished" && e["params"]["data"]["status"] == "failed"
        ));
    for choice in ["once", "always", "reject", ""] {
        let ws = f.dir.path().join(format!("ws-{choice}"));
        std::fs::create_dir(&ws).unwrap();
        let sid = f.session(&ws).await;
        let result = f.cli(
            &["run", "APPROVE_TEST", "--session", &sid],
            &if choice.is_empty() { String::new() } else { format!("/approve {choice}\n") },
        );
        println!(
            "$ harness run APPROVE_TEST --session <temporary>  # {choice:?}\n{}{}[exit {}]",
            result.2, result.1, result.0
        );
        assert_eq!(
            result.0,
            if choice == "reject" || choice.is_empty() {
                3
            } else {
                0
            },
            "{}",
            result.2
        );
        assert_eq!(
            ws.join("approved.txt").exists(),
            choice == "once" || choice == "always"
        );
        if choice == "always" {
            let again = f.cli(&["run", "APPROVE_TEST AGAIN", "--session", &sid], "");
            assert_eq!(again.0, 0, "{}", again.2);
            assert!(!again.2.contains("[approval:"));
        }
    }
    let ws = f.dir.path().join("ws-no-stream");
    std::fs::create_dir(&ws).unwrap();
    let sid = f.session(&ws).await;
    let result = f.cli(&["run", "APPROVE_TEST JSON_NO_STREAM", "--session", &sid, "--json", "--no-stream"], "/approve once\n");
    assert_eq!(result.0, 0, "{}", result.2);
    let events: Vec<Value> = result.1.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert!(events.iter().all(|event| !matches!(event["method"].as_str(), Some("stream.snapshot" | "stream.delta"))));
    for kind in ["run.started", "tool.state", "message.finalized", "run.finished"] {
        assert!(events.iter().any(|event| event["params"]["type"] == kind), "missing {kind}: {events:?}");
    }
    assert!(events.iter().any(|event| event["params"]["type"] == "run.finished" && event["params"]["data"]["usage"].is_object()));
    assert!(ws.join("approved.txt").exists());
    let cwd = f.dir.path().to_string_lossy().into_owned();
    let result = f.cli(&["chat", "--new", "--cwd", &cwd], "CHAT_TEST\n/exit\n");
    println!(
        "$ harness chat --new --cwd <temporary>\n{}{}[exit {}]",
        result.2, result.1, result.0
    );
    assert_eq!(result.0, 0, "{}", result.2);
    assert!(result.1.contains("hello from mock"));
    assert_eq!(result.2.matches("[thinking]").count(), 1);
    let result = f.cli(&["sessions"], "");
    println!("$ harness sessions\n{}[exit {}]", result.1, result.0);
    assert_eq!(result.0, 0);
    assert!(result.1.contains("CLI"));
    assert_eq!(f.devices(), 1);
    let result = f.cli(&["run", "NO_SUCH_SESSION", "--session", "missing"], "");
    assert_eq!(result.0, 1);
    let out = harness_process::command(env!("CARGO_BIN_EXE_harness"))
        .args(["run"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let auth = Auth::new(f.store.clone());
    let device: String = f
        .store
        .read_with(
            |c| Ok(c.query_row("SELECT id FROM device WHERE label='CLI'", [], |r| r.get(0))?),
        )
        .unwrap();
    auth.revoke(&auth.local_admin().unwrap(), &device, now_ms())
        .unwrap();
    assert_eq!(f.cli(&["sessions"], "").0, 0);
    assert_eq!(
        f.devices(),
        2,
        "local revoked token must reauthenticate (never resurrect revoked device)"
    );
    // Fixture Drop kills/waits for serve and joins provider; TempDir removes all test data.
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_help_version_and_chat_local_commands() {
    // 1. --version / -V / help / --help
    for args in [["--version"].as_slice(), &["-V"]] {
        let out = harness_process::command(env!("CARGO_BIN_EXE_harness"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("harness"), "version stdout: {stdout}");
    }
    for args in [
        ["help", "settings"].as_slice(),
        &["settings", "--help"],
        &["--help"],
    ] {
        let out = harness_process::command(env!("CARGO_BIN_EXE_harness"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Harness CLI"), "help stdout: {stdout}");
        assert!(stdout.contains("harness settings"), "help stdout: {stdout}");
    }
    for bad in [
        ["settings", "nonexistent"].as_slice(),
        &["settings", "--session", "s1"],
    ] {
        let out = harness_process::command(env!("CARGO_BIN_EXE_harness"))
            .args(bad)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {bad:?}");
    }

    // 2. Live server tests via temporary Fixture
    let mut f = Fixture::start();

    // All sections overview (text)
    let all = f.cli(&["settings"], "");
    assert_eq!(all.0, 0, "stderr: {}", all.2);
    println!("$ harness settings\n{}", all.1);
    for header in [
        "=== Features & Presets (features) ===",
        "=== Model Tiers (tiers) ===",
        "=== Decision API (decision) ===",
        "=== Providers & Accounts (providers) ===",
        "=== MCP Servers (mcp) ===",
        "=== Devices (devices) ===",
        "=== Usage & Quota (usage) ===",
        "=== Appearance & Language (appearance) ===",
    ] {
        assert!(all.1.contains(header), "missing {header} in:\n{}", all.1);
    }

    // Individual sections + JSON
    for sec in ["features", "tiers", "decision", "providers", "mcp", "devices", "usage", "appearance"] {
        let txt = f.cli(&["settings", sec], "");
        assert_eq!(txt.0, 0, "section {sec} failed: {}", txt.2);
        let js = f.cli(&["settings", sec, "--json"], "");
        assert_eq!(js.0, 0, "section {sec} --json failed: {}", js.2);
        let parsed: Value = serde_json::from_str(&js.1)
            .unwrap_or_else(|e| panic!("invalid json for {sec}: {e}\n{}", js.1));
        assert!(parsed.is_object(), "expected object for {sec}");
    }

    // Verify sessions shows readable UTC timestamp
    let ws = f.dir.path().join("ws");
    std::fs::create_dir(&ws).unwrap();
    let _sid = f.session(&ws).await;
    let sess = f.cli(&["sessions"], "");
    assert_eq!(sess.0, 0);
    assert!(sess.1.contains("LAST ACTIVE\t"), "header: {}", sess.1);
    assert!(sess.1.contains("UTC\t"), "expected readable UTC time in:\n{}", sess.1);

    // Chat local slash commands (/help, /settings appearance) must not trigger model run
    let cwd = f.dir.path().to_string_lossy().into_owned();
    let chat = f.cli(
        &["chat", "--new", "--cwd", &cwd],
        "/help\n/settings appearance\n/exit\n",
    );
    assert_eq!(chat.0, 0, "chat stderr: {}", chat.2);
    assert!(chat.1.contains("Chat commands:"), "chat stdout: {}", chat.1);
    assert!(chat.1.contains("Appearance & Language (appearance)"), "chat stdout: {}", chat.1);
    assert!(!chat.1.contains("hello from mock"), "local slash command must not hit model");

    let sid = f.session(&ws).await;
    let chat = f.cli(&["chat", "--session", &sid], "1\nreject\nonce\n/approve reject\n/exit\n");
    assert_eq!(chat.0, 0, "{}", chat.2);
    assert_eq!(chat.2.matches("No pending approval; answer ignored.").count(), 1);
    assert_eq!(chat.1.matches("hello from mock").count(), 3, "{}", chat.1);
}
