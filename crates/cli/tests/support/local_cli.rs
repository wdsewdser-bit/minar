// Real detached autostart in an isolated HARNESS_HOME and random HARNESS_PORT.
struct AutoHome {
    dir: tempfile::TempDir,
    port: u16,
}
impl Drop for AutoHome {
    fn drop(&mut self) {
        let path = self
            .dir
            .path()
            .join(format!("logs/cli-serve-{}.pid", self.port));
        if let Ok(pid) = std::fs::read_to_string(path) {
            let pid = pid.trim();
            assert!(pid.chars().all(|c| c.is_ascii_digit()));
            #[cfg(windows)]
            {
                let _ = harness_process::command("taskkill.exe")
                    .args(["/PID", pid, "/T", "/F"])
                    .output();
            }
            #[cfg(unix)]
            {
                let _ = harness_process::command("kill").args(["-TERM", pid]).output();
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while TcpStream::connect(("127.0.0.1", self.port)).is_ok() && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}
impl AutoHome {
    fn cli(&self, args: &[&str]) -> (i32, String, String) {
        let out = self.dir.path().join("command.out");
        let err = self.dir.path().join("command.err");
        let mut child = Process(
            harness_process::command(env!("CARGO_BIN_EXE_harness"))
                .args(args)
                .env("HARNESS_HOME", self.dir.path())
                .env("HARNESS_PORT", self.port.to_string())
                .env("HARNESS_CLI_FIXTURE_KEY", "fixture-only")
                .env_remove("HARNESS_URL")
                .env_remove("HARNESS_CLI_TOKEN_FILE")
                .current_dir(self.dir.path())
                .stdin(Stdio::null())
                .stdout(std::fs::File::create(&out).unwrap())
                .stderr(std::fs::File::create(&err).unwrap())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(80);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "local CLI timeout: {}",
                std::fs::read_to_string(&err).unwrap()
            );
            thread::sleep(Duration::from_millis(25));
        };
        (
            status.code().unwrap_or(-1),
            std::fs::read_to_string(out).unwrap(),
            std::fs::read_to_string(err).unwrap(),
        )
    }
}
#[test]
fn zero_configuration_local_login_and_detached_autostart() {
    let mock = Provider::start();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    assert_ne!(port, 8787);
    let home = AutoHome {
        dir: tempfile::tempdir().unwrap(),
        port,
    };
    assert!(!home.dir.path().join("cli-token").exists());
    assert!(!home.dir.path().join("data").exists());
    let mut cfg = serde_json::to_value(AppConfig::default()).unwrap();
    cfg["schema_version"] = json!(20);
    cfg["providers"] = json!([{"id":"cli-fixture","kind":"chat_completions","base_url":format!("http://127.0.0.1:{}/v1",mock.port),"api_key_env":"HARNESS_CLI_FIXTURE_KEY","models":["cli-mock"]}]);
    for tier in ["low", "med", "high", "xhigh"] {
        cfg["tiers"][tier] = json!({"primary":{"provider_id":"cli-fixture","model_id":"cli-mock","default_thinking":"off"},"fallback":null});
    }
    cfg["decision_api"]["api_key_env"] = json!("HARNESS_CLI_NO_DECISION_KEY");
    cfg["decision_api"]["endpoint"] = json!(format!("http://127.0.0.1:{}/unused", mock.port));
    std::fs::write(home.dir.path().join("config.json"), cfg.to_string()).unwrap();
    let remote = home.cli(&["sessions", "--url", "https://remote.example.invalid:18887"]);
    assert_eq!(remote.0, 1);
    assert!(remote.2.contains("Pairing code:"));
    assert!(!remote.2.contains("Starting local Harness"));
    assert!(!home.dir.path().join("cli-token").exists());
    let disabled = home.cli(&["sessions", "--no-autostart"]);
    assert_eq!(disabled.0, 1);
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    let chat = home.cli(&["chat"]);
    println!(
        "$ harness chat  # stdin=EOF, no daemon, isolated home/port\n{}{}[exit {}]",
        chat.2, chat.1, chat.0
    );
    assert_eq!(chat.0, 0, "{}", chat.2);
    assert!(!chat.2.contains("Pairing code"));
    assert!(chat.2.contains("Starting local Harness"));
    assert!(
        TcpStream::connect(("127.0.0.1", port)).is_ok(),
        "detached serve must outlive CLI"
    );
    let first: Value =
        serde_json::from_str(&std::fs::read_to_string(home.dir.path().join("cli-token")).unwrap())
            .unwrap();
    let result = home.cli(&["run", "OUTPUT_TEST"]);
    println!(
        "$ harness run OUTPUT_TEST  # stdin=EOF\n{}{}[exit {}]",
        result.2, result.1, result.0
    );
    assert_eq!(result.0, 0, "{}", result.2);
    assert_eq!(result.1, "hello from mock\n");
    assert!(!result.2.contains("Pairing code"));
    assert!(!result.2.contains("Starting local Harness"));
    let store = Store::open(StoreConfig::new(home.dir.path().join("data"))).unwrap();
    let auth = Auth::new(store.clone());
    let device = auth
        .by_token(first["token"].as_str().unwrap(), now_ms())
        .unwrap();
    assert_eq!(device.label, "CLI");
    let (reused, rotated) = auth.login_local_cli(now_ms()).unwrap();
    assert_eq!(reused.device_id, device.id);
    let result = home.cli(&["sessions"]);
    println!(
        "$ harness sessions  # stale saved token automatically renewed\n{}[exit {}]",
        result.2, result.0
    );
    assert_eq!(result.0, 0, "{}", result.2);
    assert!(!result.2.contains("Pairing code"));
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(home.dir.path().join("cli-token")).unwrap())
            .unwrap();
    assert_ne!(saved["token"], first["token"]);
    assert!(auth.by_token(&rotated, now_ms()).is_err());
    assert_eq!(
        auth.by_token(saved["token"].as_str().unwrap(), now_ms())
            .unwrap()
            .id,
        device.id
    );
    let count: u64 = store
        .read_with(|c| {
            Ok(
                c.query_row("SELECT count(*) FROM device WHERE label='CLI'", [], |r| {
                    r.get(0)
                })?,
            )
        })
        .unwrap();
    assert_eq!(count, 1);
    for host in ["localhost", "[::1]"] {
        let alias = home.cli(&["sessions", "--url", &format!("http://{host}:{port}")]);
        assert_eq!(alias.0, 0, "{}", alias.2);
        assert!(!alias.2.contains("Pairing code"));
    }
    std::fs::remove_file(home.dir.path().join("cli-token")).unwrap();
    std::fs::write(
        home.dir.path().join("cli-token"),
        "interrupted credential write",
    )
    .unwrap();
    assert_eq!(
        home.cli(&["sessions"]).0,
        0,
        "corrupt local credentials must recover without input"
    );
    drop(auth);
    drop(store);
    // A fresh run (not just chat) must bootstrap with no service or token too.
    let second_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    assert_ne!(second_port, 8787);
    let second = AutoHome {
        dir: tempfile::tempdir().unwrap(),
        port: second_port,
    };
    std::fs::write(second.dir.path().join("config.json"), cfg.to_string()).unwrap();
    let run = second.cli(&["run", "OUTPUT_TEST"]);
    println!(
        "$ harness run OUTPUT_TEST  # fresh home, no daemon, stdin=EOF\n{}{}[exit {}]",
        run.2, run.1, run.0
    );
    assert_eq!(run.0, 0, "{}", run.2);
    assert_eq!(run.1, "hello from mock\n");
    assert!(run.2.contains("Starting local Harness"));
    assert!(!run.2.contains("Pairing code"));
}
