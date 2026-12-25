//! How a command gets to a server: it signs in, and starts one when there is none.

use std::net::TcpStream;
use std::time::{Duration, Instant};

use harness_cli::config::AppConfig;
use harness_server::auth::{now_ms, Auth};
use serde_json::{json, Value};

use crate::support::{free_port, http_model, local, Client, TestServer};

/// Signs in and returns the token that the client saved.
async fn sign_in(client: &Client) -> String {
    let ran = client.run(&["sessions"], "").await;
    assert_eq!(ran.code, Some(0), "{}", ran.notices);
    assert!(!ran.notices.contains("Pairing code"), "{}", ran.notices);
    let saved = std::fs::read_to_string(client.home.path().join("cli-token")).unwrap();
    serde_json::from_str::<Value>(&saved).unwrap()["token"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_signs_in_once_and_again_when_its_token_is_worth_nothing() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let auth = Auth::new(server.store.clone());
    let device = |token: &str| auth.by_token(token, now_ms()).map(|device| device.id);
    let first = sign_in(&client).await;
    assert_eq!(sign_in(&client).await, first);
    let id = device(&first).unwrap();

    // Another home on this computer signed in: it gets the same device and a new token.
    let (_, other) = auth.login_local_cli(now_ms()).unwrap();
    assert!(device(&first).is_err());
    let second = sign_in(&client).await;
    assert_ne!(second, first);
    assert_eq!(device(&second).unwrap(), id);
    assert!(device(&other).is_err());

    let saved = client.home.path().join("cli-token");
    std::fs::remove_file(&saved).unwrap();
    std::fs::write(&saved, "interrupted while it was wri").unwrap();
    assert_eq!(device(&sign_in(&client).await).unwrap(), id);

    auth.revoke(&auth.local_admin().unwrap(), &id, now_ms(), None).unwrap();
    assert_ne!(device(&sign_in(&client).await).unwrap(), id, "a revoked device came back");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_computer_asks_for_a_pairing_code() {
    let client = Client::new(free_port());
    let ran = client.run(&["sessions", "--url", "https://remote.example.invalid:18887"], "").await;
    assert_eq!(ran.code, Some(1));
    assert!(ran.notices.contains("Pairing code: "), "{}", ran.notices);
    assert!(!client.home.path().join("cli-token").exists());
    assert!(!client.home.path().join("logs").exists(), "a server was started");
}

/// Ends the server that a client started. It does not end with the client.
struct Started<'a>(&'a Client, u16);

impl Drop for Started<'_> {
    fn drop(&mut self) {
        let Self(client, port) = self;
        let number = std::fs::read_to_string(client.home.path().join(format!("logs/cli-serve-{port}.pid")));
        if let Some(number) = number.ok().and_then(|number| number.trim().parse().ok()) {
            harness_process::kill_process_tree(number);
            let started = Instant::now();
            while TcpStream::connect(local(*port)).is_ok() && started.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_starts_the_server_and_leaves_it_running() {
    let port = free_port();
    let mut client = Client::new(port);
    client.environment.insert("HARNESS_TEST_KEY", "not a secret".to_owned());
    let model = http_model("hello from the model");
    let mut config = serde_json::to_value(AppConfig::default()).unwrap();
    config["schema_version"] = json!(AppConfig::CURRENT_SCHEMA_VERSION);
    config["providers"] = json!([{
        "id": "test",
        "kind": "chat_completions",
        "base_url": model,
        "api_key_env": "HARNESS_TEST_KEY",
        "models": ["test"],
    }]);
    let target = json!({"provider_id": "test", "model_id": "test", "default_thinking": "off"});
    for tier in ["low", "med", "high", "xhigh"] {
        config["tiers"][tier] = json!({"primary": target, "fallback": null});
    }
    // Nothing of the test leaves this computer.
    config["decision_api"]["endpoint"] = json!(model);
    config["decision_api"]["api_key_env"] = json!("HARNESS_TEST_NO_KEY");
    std::fs::write(client.home.path().join("config.json"), config.to_string()).unwrap();

    let refused = client.run(&["sessions", "--no-autostart"], "").await;
    assert_eq!(refused.code, Some(1), "{}", refused.notices);
    assert!(TcpStream::connect(local(port)).is_err());

    let _started = Started(&client, port);
    let ran = client.run(&["run", "Say hello"], "").await;
    assert_eq!((ran.code, &*ran.output), (Some(0), "hello from the model\n"), "{}", ran.notices);
    assert!(ran.notices.contains("Starting local Harness"), "{}", ran.notices);
    assert!(!ran.notices.contains("Pairing code"), "{}", ran.notices);
    for host in ["localhost", "[::1]"] {
        let ran = client.run(&["sessions", "--url", &format!("http://{host}:{port}")], "").await;
        assert_eq!(ran.code, Some(0), "{host}: {}", ran.notices);
        assert!(!ran.notices.contains("Starting local Harness"), "{host}: {}", ran.notices);
    }
}
