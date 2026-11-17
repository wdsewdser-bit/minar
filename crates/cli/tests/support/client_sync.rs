// Shared fixture from client.rs; this file is included, not an independent test target.
impl TestRpc {
    async fn browser(f: &Fixture) -> Self {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let response = reqwest::Client::new()
            .post(format!("{}/auth/pair/consume", f.url))
            .header("Origin", &f.url)
            .header("Content-Type", "application/json")
            .body(
                json!({"code_or_token":f.code(),"label":"web fixture","client_kind":"web"})
                    .to_string(),
            )
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success());
        let cookie = response
            .headers()
            .get("set-cookie")
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let mut request = format!("{}/rpc", f.url.replacen("http", "ws", 1))
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("Origin", f.url.parse().unwrap());
        request
            .headers_mut()
            .insert("Cookie", cookie.parse().unwrap());
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
        let (ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let mut rpc = Self {
            ws,
            id: 0,
            notifications: Default::default(),
        };
        rpc.call("initialize",json!({"client":{"name":"web","version":"fixture"},"protocol":{"major":1,"min_minor":0,"max_minor":0},"features":["ephemeral_blocks_v1"],"client_instance_id":"web-sync-test"})).await;
        rpc
    }
    async fn notification(&mut self) -> Value {
        if let Some(value) = self.notifications.pop_front() {
            return value;
        }
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let frame = self.ws.next().await.unwrap().unwrap();
                if let tokio_tungstenite::tungstenite::Message::Text(text) = frame {
                    return serde_json::from_str(&text).unwrap();
                }
            }
        })
        .await
        .expect("web notification timeout")
    }
    async fn until(&mut self, method: &str, kind: Option<&str>) -> Value {
        loop {
            let v = self.notification().await;
            if v["method"] == method && kind.is_none_or(|k| v["params"]["type"] == k) {
                return v;
            }
        }
    }
    async fn baseline(&mut self, ids: &[&str], global: bool) -> Vec<Value> {
        self.call(
            "event.subscribe",
            json!({"session_ids":ids,"include_global":global,"mode":"baseline"}),
        )
        .await;
        let mut events = vec![];
        loop {
            let event = self.notification().await;
            let synced = event["method"] == "subscription.synced";
            events.push(event);
            if synced {
                return events;
            }
        }
    }
    async fn send(&mut self, sid: &str, text: &str) -> Value {
        let summary = self.call("session.get", json!({"session_id":sid})).await;
        self.call("turn.send",json!({"session_id":sid,"expected_seq":summary["view_revision"],"content":[{"type":"text","text":text}],"delivery":"queue"})).await
    }
}
struct Interactive {
    process: Process,
    out: PathBuf,
    err: PathBuf,
}
impl Interactive {
    fn start(f: &Fixture, args: &[&str], tag: &str) -> Self {
        let out = f.dir.path().join(format!("{tag}.out"));
        let err = f.dir.path().join(format!("{tag}.err"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_harness"));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x10);
        }
        let process = Process(
            command
                .args(args)
                .arg("--url")
                .arg(&f.url)
                .env("HARNESS_CLI_TOKEN_FILE", &f.token)
                .current_dir(f.dir.path())
                .stdin(Stdio::piped())
                .stdout(std::fs::File::create(&out).unwrap())
                .stderr(std::fs::File::create(&err).unwrap())
                .spawn()
                .unwrap(),
        );
        Self { process, out, err }
    }
    fn write(&mut self, text: &str) {
        self.process
            .0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }
    async fn wait_text(&mut self, text: &str, stderr: bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let path = if stderr { &self.err } else { &self.out };
            if std::fs::read_to_string(path).unwrap().contains(text) {
                return;
            }
            assert!(
                Instant::now() < deadline && self.process.0.try_wait().unwrap().is_none(),
                "missing {text:?}: stderr={} stdout={}",
                std::fs::read_to_string(&self.err).unwrap(),
                std::fs::read_to_string(&self.out).unwrap()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    #[cfg(windows)]
    fn ctrl_c(&self) {
        // A helper attaches ONLY to this child's fresh console, never the test/production console.
        let source = r#"using System;using System.Runtime.InteropServices;public class ConsoleSignal {
            [DllImport("kernel32.dll")] public static extern bool FreeConsole();
            [DllImport("kernel32.dll")] public static extern bool AttachConsole(uint pid);
            [DllImport("kernel32.dll")] public static extern bool SetConsoleCtrlHandler(IntPtr handler,bool add);
            [DllImport("kernel32.dll")] public static extern bool GenerateConsoleCtrlEvent(uint evt,uint group);
        }"#;
        let script=format!("Add-Type -TypeDefinition '{source}';[ConsoleSignal]::FreeConsole()|Out-Null;if(-not [ConsoleSignal]::AttachConsole({})){{exit 11}};[ConsoleSignal]::SetConsoleCtrlHandler([IntPtr]::Zero,$true)|Out-Null;if(-not [ConsoleSignal]::GenerateConsoleCtrlEvent(0,0)){{exit 12}};Start-Sleep -Milliseconds 150;[ConsoleSignal]::FreeConsole()|Out-Null",self.process.0.id());
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "signal helper: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    async fn finish(&mut self, expected: i32) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.process.0.try_wait().unwrap() {
                assert_eq!(
                    status.code(),
                    Some(expected),
                    "{}",
                    std::fs::read_to_string(&self.err).unwrap()
                );
                return;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bidirectional_web_cli_synchronization() {
    let mut f = Fixture::start();
    f.setup().await;
    let pairing = f.code();
    assert_eq!(f.cli(&["sessions"], &format!("{pairing}\n")).0, 0);
    let mut web = TestRpc::browser(&f).await;
    web.baseline(&[], true).await;
    // CLI-created session arrives on global without a list refresh, then full history is replayable.
    let mut cli = Interactive::start(&f, &["run", "SLOW_TEST"], "cli-created");
    let listed = web.until("event", Some("session.listed")).await;
    let sid = listed["params"]["data"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let baseline = web.baseline(&[&sid], true).await;
    let mut timeline: Vec<Value> = baseline
        .iter()
        .flat_map(|v| {
            v["params"]["timeline"]
                .as_array()
                .into_iter()
                .flatten()
                .cloned()
        })
        .collect();
    let mut running = timeline.iter().any(|v| v["type"] == "run.started");
    let mut streamed = baseline
        .iter()
        .flat_map(|v| v["params"]["live_blocks"].as_array().into_iter().flatten())
        .any(|b| {
            b["text"]
                .as_str()
                .is_some_and(|t| t.contains("slow prefix"))
        });
    while !running || !streamed {
        let v = web.notification().await;
        running |= v["params"]["type"] == "run.started";
        streamed |= v["method"] == "stream.snapshot"
            && v["params"]["text"]
                .as_str()
                .is_some_and(|t| t.contains("slow prefix"));
        if v["method"] == "event" {
            timeline.push(v["params"].clone());
        }
    }
    assert_eq!(
        web.call("session.get", json!({"session_id":sid})).await["summary"]["state"],
        "running"
    );
    let run = timeline
        .iter()
        .find(|v| v["type"] == "run.started")
        .unwrap()["data"]["run_id"]
        .clone();
    web.call("turn.interrupt", json!({"session_id":sid,"run_id":run}))
        .await;
    cli.finish(130).await;
    let history = web.baseline(&[&sid], true).await;
    assert!(history
        .iter()
        .flat_map(|v| v["params"]["timeline"].as_array().into_iter().flatten())
        .any(|e| e["type"] == "input.enqueued" && e["data"]["text"] == "SLOW_TEST"));
    web.baseline(&[], true).await;
    let mut fresh_chat = Interactive::start(&f, &["chat", "--new"], "chat-new-directory");
    let listed_chat = web.until("event", Some("session.listed")).await;
    assert_ne!(listed_chat["params"]["data"]["session_id"], sid);
    fresh_chat.write("/exit\n");
    fresh_chat.finish(0).await;
    web.baseline(&[&sid], true).await;
    println!(
        "sync 1: CLI run/chat --new -> web global directory, history, live state and web stop: OK"
    );

    // Web-originated ongoing run: attach CLI after prefix, recover previous history and partial output.
    let mut follower = Interactive::start(&f, &["chat", "--session", &sid], "idle-follow");
    follower.wait_text("SLOW_TEST", false).await;
    follower.wait_text("> ", true).await;
    web.send(&sid, "SLOW_TEST WEB").await;
    follower.wait_text("slow prefix", false).await;
    follower.wait_text("[running:", true).await;
    let current = web.until("event", Some("run.started")).await;
    web.call(
        "turn.interrupt",
        json!({"session_id":sid,"run_id":current["params"]["data"]["run_id"]}),
    )
    .await;
    follower.wait_text("[run cancelled:", true).await;
    follower.write("/exit\n");
    follower.finish(0).await;

    web.baseline(&[&sid], true).await;
    web.send(&sid, "SLOW_TEST MIDSTREAM").await;
    loop {
        let v = web.until("stream.snapshot", None).await;
        if v["params"]["text"]
            .as_str()
            .is_some_and(|s| s.contains("slow prefix"))
        {
            break;
        }
    }
    let mut attached = Interactive::start(&f, &["chat", "--session", &sid], "midstream");
    attached.wait_text("SLOW_TEST MIDSTREAM", false).await;
    attached.wait_text("slow prefix", false).await;
    attached.wait_text("[running:", true).await;
    attached.wait_text("slow suffix", false).await;
    attached.wait_text("[run succeeded:", true).await;
    attached.write("/exit\n");
    attached.finish(0).await;
    #[cfg(windows)]
    {
        web.baseline(&[&sid], true).await;
        web.send(&sid, "SLOW_TEST CTRL_C").await;
        loop {
            let v = web.until("stream.snapshot", None).await;
            if v["params"]["text"]
                .as_str()
                .is_some_and(|s| s.contains("slow prefix"))
            {
                break;
            }
        }
        let mut terminal = Interactive::start(&f, &["chat", "--session", &sid], "ctrl-c");
        terminal.wait_text("[running:", true).await;
        terminal.ctrl_c();
        terminal.wait_text("Stopping turn", true).await;
        let finished = web.until("event", Some("run.finished")).await;
        assert_eq!(finished["params"]["data"]["status"], "cancelled");
        terminal.ctrl_c();
        terminal.finish(130).await;
        println!("sync 2: real Ctrl+C stops web-originated run; second Ctrl+C exits 130: OK");
    }
    println!("sync 2: web -> CLI idle follow and midstream attach/history/partial text: OK");

    // Attach during pending approval: replay must show only the unresolved request.
    for terminal_answers in [false, true] {
        let ws = f
            .dir
            .path()
            .join(format!("sync-approval-{terminal_answers}"));
        std::fs::create_dir(&ws).unwrap();
        let approval_sid = f.session(&ws).await;
        web.baseline(&[&approval_sid], true).await;
        web.send(&approval_sid, "APPROVE_TEST").await;
        let approval = web.until("event", Some("permission.requested")).await;
        let mut terminal = Interactive::start(
            &f,
            &["chat", "--session", &approval_sid],
            if terminal_answers {
                "terminal-answer"
            } else {
                "web-answer"
            },
        );
        terminal.wait_text("[approval:", true).await;
        terminal.wait_text("[tool:", true).await;
        if terminal_answers {
            terminal.write("once\n");
        } else {
            web.call("permission.reply",json!({"permission_id":approval["params"]["data"]["permission_id"],"decision":"once"})).await;
            terminal.wait_text("[approval resolved:", true).await;
            terminal.write("reject\n");
        }
        let resolved = web.until("event", Some("permission.resolved")).await;
        assert_eq!(resolved["params"]["data"]["decision"], "once");
        terminal.wait_text("[run succeeded:", true).await;
        terminal.write("/exit\n");
        terminal.finish(0).await;
        assert!(ws.join("approved.txt").exists());
        let replay = web.baseline(&[&approval_sid], true).await;
        let events: Vec<_> = replay
            .iter()
            .flat_map(|v| v["params"]["timeline"].as_array().into_iter().flatten())
            .collect();
        assert_eq!(
            events
                .iter()
                .filter(|e| e["type"] == "permission.resolved")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e["type"] == "input.enqueued")
                .count(),
            1,
            "late approval answer must not send a prompt"
        );
    }
    let cli_ws = f.dir.path().join("cli-approval");
    std::fs::create_dir(&cli_ws).unwrap();
    let cli_sid = f.session(&cli_ws).await;
    web.baseline(&[&cli_sid], true).await;
    let mut cli_run = Interactive::start(
        &f,
        &["run", "APPROVE_TEST", "--session", &cli_sid],
        "run-web-approval",
    );
    let request = web.until("event", Some("permission.requested")).await;
    cli_run.wait_text("[approval:", true).await;
    web.call(
        "permission.reply",
        json!({"permission_id":request["params"]["data"]["permission_id"],"decision":"once"}),
    )
    .await;
    cli_run.finish(0).await;
    assert!(cli_ws.join("approved.txt").exists());
    println!("sync 3: web/CLI approval answers broadcast, resolved requests removed, late answer ignored: OK");
    let summary = web.call("session.get", json!({"session_id":sid})).await;
    web.call(
        "session.update",
        json!({"session_id":sid,"expected_seq":summary["view_revision"],"patch":{"archived":true}}),
    )
    .await;
    let web_list = web.call("session.list", json!({"limit":500})).await;
    let cli_list = f.cli(&["sessions"], "");
    assert_eq!(cli_list.0, 0);
    let rows: Vec<Vec<_>> = cli_list
        .1
        .lines()
        .skip(1)
        .map(|l| l.split('\t').collect())
        .collect();
    let web_items = web_list["items"].as_array().unwrap();
    assert_eq!(rows.len(), web_items.len());
    for (row, item) in rows.iter().zip(web_items) {
        assert_eq!(row[0], item["session_id"].as_str().unwrap());
        assert_eq!(row[1], item["state"].as_str().unwrap());
        assert_eq!(row[2], item["archived"].to_string());
    }
    println!("sync 4: CLI/web session IDs, ordering, archived and runtime states identical: OK");
}
