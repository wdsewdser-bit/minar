async fn inspect(p: &ProviderConfig) -> Value {
    let key = crate::user_env::key(&p.api_key_env);
    inspect_with_key(p, &harness_types::SystemClock, false, crate::ClaudeChannel::default(), key).await
}

#[test]
fn discover_models_defaults_on_and_round_trips() {
    let old: ProviderConfig =
        serde_json::from_str(r#"{"id":"a","kind":"responses","base_url":"https://x.test"}"#).unwrap();
    assert!(old.discover_models);
    assert!(ProviderConfig::default().discover_models);
    assert!(!serde_json::to_string(&old).unwrap().contains("discover_models"));
    let mut off = old.clone();
    off.discover_models = false;
    let text = serde_json::to_string(&off).unwrap();
    assert!(text.contains("\"discover_models\":false"));
    assert!(!serde_json::from_str::<ProviderConfig>(&text).unwrap().discover_models);
}

#[test]
fn custom_fields_round_trip_and_old_config_still_reads() {
    let old: ProviderConfig =
        serde_json::from_str(r#"{"id":"a","kind":"responses","base_url":"https://x.test","models":["m"]}"#).unwrap();
    assert!(old.custom_models.is_empty() && old.extra_body.is_none() && old.model_extra_body.is_empty());
    let text = serde_json::to_string(&old).unwrap();
    assert!(!text.contains("custom_models") && !text.contains("extra_body"));
    let mut p = old.clone();
    p.custom_models = vec!["@preset/dsk".into(), "deepseek/deepseek-v4:floor".into()];
    p.extra_body = Some(json!({"provider":{"order":["fireworks"]}}));
    p.model_extra_body.insert("@preset/dsk".into(), json!({"service_tier":"flex"}));
    assert!(p.validate_custom());
    let back: ProviderConfig = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
    assert_eq!(back.custom_models, p.custom_models);
    assert_eq!(back.extra_body, p.extra_body);
    assert_eq!(back.model_extra_body, p.model_extra_body);
    assert_eq!(
        p.with_custom_models(&["m".into(), "@preset/dsk".into()]),
        vec!["m", "@preset/dsk", "deepseek/deepseek-v4:floor"]
    );
    p.extra_body = Some(json!([1]));
    assert!(!p.validate_custom());
}

#[test]
fn stable_developer_prefix_local_config_does_not_opt_in_non_api_routes() {
    let mut provider = ProviderConfig {
        id: "direct".into(),
        kind: "responses".into(),
        base_url: "https://api.openai.com/v1".into(),
        api_key_env: "FIXTURE_KEY_NAME".into(),
        models: vec![],
        ..Default::default()
    };
    assert!(!provider.responses_config_with_opt_in("fixture".into(), false).stable_developer_prefix);
    assert!(provider.responses_config_with_opt_in("fixture".into(), true).stable_developer_prefix);
    provider.kind = "chat_completions".into();
    assert!(!provider.responses_config_with_opt_in("fixture".into(), true).stable_developer_prefix);
    provider.kind = "responses".into();
    provider.base_url = "https://moyuu.example/v1".into();
    assert!(!provider.responses_config_with_opt_in("fixture".into(), true).stable_developer_prefix);
}

// Re-enter this test binary as a fake CLI, without replacing PATH or touching
// the developer's Claude installation. It starts a descendant.
fn fake_cli_command() -> std::process::Command {
    let mut command = harness_process::command(std::env::current_exe().unwrap());
    command.args(["--exact", "catalog::tests::fake_cli_process", "--nocapture"]);
    command
}

#[test]
fn fake_cli_process() {
    let Some(mode) = std::env::var_os("HARNESS_CATALOG_FAKE_CLI") else {
        return;
    };
    if mode == "descendant" {
        std::thread::sleep(Duration::from_secs(60));
        return;
    }
    let mut descendant = fake_cli_command().env("HARNESS_CATALOG_FAKE_CLI", "descendant").spawn().unwrap();
    std::fs::write(mode, format!("{} {}", std::process::id(), descendant.id())).unwrap();
    descendant.wait().unwrap();
}

#[tokio::test]
async fn a_cli_check_that_takes_too_long_ends_with_every_process_it_started() {
    let root = crate::temp_dir::TempDir::new();
    // On a busy machine the program may not be ready within the first limit.
    for limit in [3, 10, 40] {
        let path = root.join(format!("{limit}.pids"));
        let mut command = fake_cli_command();
        command.env("HARNESS_CATALOG_FAKE_CLI", &path);
        let outcome = probe_cli(command, Duration::from_secs(limit)).await;
        assert_eq!(outcome.err().as_deref(), Some(CLI_PROBE_TIMEOUT));
        let Ok(pids) = std::fs::read_to_string(&path) else { continue };
        let pids: Vec<u32> = pids.split_whitespace().map(|pid| pid.parse().unwrap()).collect();
        assert_eq!(pids.len(), 2);
        for pid in pids {
            assert!(!harness_tools::is_process_alive(pid), "the check returned before PID {pid} had ended");
        }
        return;
    }
    panic!("the fake CLI never started");
}

#[tokio::test]
async fn anthropic_missing_directory_does_not_disable_configured_model() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for path in ["/proxy/anthropic/v1/models", "/v1/models", "/models"] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            assert!(request.starts_with(format!("GET {path} ").as_bytes()));
            stream
                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        }
    });
    let p = ProviderConfig {
        id: "fixture".into(),
        kind: "anthropic".into(),
        base_url: format!("http://{addr}/proxy/anthropic"),
        api_key_env: String::new(),
        models: vec!["saved-model".into()],
        ..Default::default()
    };
    let state =
        inspect_with_key(&p, &harness_types::SystemClock, false, Default::default(), Some("fixture-api-key".into()))
            .await;
    assert_eq!(state["available"], true);
    assert_eq!(state["conversation_status"], "unverified");
    assert_eq!(state["models"], json!(["saved-model"]));
    assert!(state["reason"].as_str().unwrap().contains("模型列表"));
    server.await.unwrap();
}

#[tokio::test]
async fn anthropic_directory_follows_cursor_and_reports_partial_failure() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for second_ok in [true, false] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for (path, status, body) in [
                ("/v1/models", "200 OK", r#"{"data":[{"id":"first"}],"has_more":true,"last_id":"cursor-1"}"#),
                (
                    "/v1/models?after_id=cursor-1",
                    if second_ok { "200 OK" } else { "500 Error" },
                    r#"{"data":[{"id":"second"}],"has_more":false}"#,
                ),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                let request = String::from_utf8(request).unwrap();
                assert!(request.starts_with(&format!("GET {path} ")));
                assert!(request.contains("anthropic-version: 2023-06-01"));
                let reply =
                    format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let p = ProviderConfig {
            id: "fixture".into(),
            kind: "anthropic".into(),
            base_url: format!("http://{addr}"),
            api_key_env: "PATH".into(),
            models: vec![],
            ..Default::default()
        };
        let result = tokio::time::timeout(Duration::from_secs(30), inspect(&p)).await.unwrap();
        assert_eq!(result["models"], if second_ok { json!(["first", "second"]) } else { json!(["first"]) });
        assert_eq!(result["models_error"].is_null(), second_ok);
        tokio::time::timeout(Duration::from_secs(30), server).await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn native_discovery_fetches_models_and_reports_missing_key() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = [0; 8192];
        let n = s.read(&mut buf).unwrap();
        let request = String::from_utf8_lossy(&buf[..n]);
        assert!(request.starts_with("GET /v1/models "));
        let body = r#"{"data":[{"id":"fixture-flash"}]}"#;
        write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    let mut p = ProviderConfig {
        id: "fixture".into(),
        kind: "chat_completions".into(),
        base_url: format!("http://{addr}"),
        api_key_env: "PATH".into(),
        models: vec![],
        ..Default::default()
    };
    let ready = inspect(&p).await;
    worker.join().unwrap();
    assert_eq!(ready["available"], true);
    assert_eq!(ready["models"][0], "fixture-flash");
    assert_eq!(ready["models_source"], "api");
    p.api_key_env = "HARNESS_MISSING_FIXTURE_W16D".into();
    let missing = inspect(&p).await;
    assert_eq!(missing["available"], false);
    assert!(missing["reason"].as_str().unwrap().contains("HARNESS_MISSING_FIXTURE_W16D"));
}

use std::time::Duration;

use serde_json::{json, Value};

use super::agy_models::agy_models_from;
use super::cli_probe::CLI_PROBE_TIMEOUT;
use super::cli_probe::{probe_cli, CliProbeOutput};
use super::*;

#[tokio::test]
async fn r2_workbuddy_unlistening_bridge_has_specific_reason() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let p = ProviderConfig {
        id: "workbuddy".into(),
        kind: "chat_completions".into(),
        base_url: format!("http://127.0.0.1:{port}/v1"),
        api_key_env: "PATH".into(),
        models: vec!["deepseek-v4.1-flash".into()],
        ..Default::default()
    };
    let status = inspect(&p).await;
    assert_eq!(status["available"], false);
    assert!(status["reason"].as_str().unwrap().contains("不可用：workbuddy 桥接未启动"));
}
#[test]
fn e_agy_availability_is_not_usage_and_timeout_is_not_login_failure() {
    assert_eq!(agy_login_reason(true, true, false), None);
    assert!(agy_login_reason(true, false, false).unwrap().contains("凭证不存在"));
    let timeout = agy_login_reason(false, true, true).unwrap();
    assert!(timeout.contains("超时"));
    assert!(!timeout.contains("登录"));
}
#[test]
fn e_sdk_discovery_uses_resolved_fable_id_without_inventing_52() {
    let raw = json!([{"value":"claude-fable-5-1[1m]","resolvedModel":"claude-fable-5-1"},{"value":"haiku","resolvedModel":"claude-haiku-5-5"}]);
    let ids = discovered_claude_models(&raw);
    assert_eq!(ids, vec!["claude-fable-5-1", "claude-haiku-5-5"]);
    assert_eq!(crate::claude_bridge::normalize_claude_model(&ids[0]), ids[0]);
}
#[test]
fn e_known_model_merge_deduplicates_and_marks_only_missing_supplements() {
    let (ids, marked) = merge_claude_models(vec!["claude-fable-5-1".into()]);
    assert_eq!(ids, vec!["claude-fable-5-1", "claude-fable-5-2"]);
    assert_eq!(marked, vec!["claude-fable-5-2"]);
    let (ids, marked) = merge_claude_models(vec!["claude-fable-5-2".into(), "claude-fable-5-2".into()]);
    assert_eq!(ids, vec!["claude-fable-5-2"]);
    assert!(marked.is_empty());
}
#[test]
fn models_are_listed_beside_the_endpoint_of_a_provider() {
    for (kind, base_url, expected) in [
        ("responses", "https://example.test/provider/v1/", "https://example.test/provider/v1/models"),
        ("responses", "https://example.test/provider/v1/responses", "https://example.test/provider/v1/models"),
        ("chat", "https://example.test/v1/chat/completions", "https://example.test/v1/models"),
        ("anthropic", "https://example.test/v1/messages", "https://example.test/v1/models"),
        ("deepseek", "https://api.deepseek.com", "https://api.deepseek.com/models"),
        ("deepseek", "https://api.deepseek.com/v1/", "https://api.deepseek.com/v1/models"),
        ("deepseek", "https://api.deepseek.com/chat/completions", "https://api.deepseek.com/models"),
    ] {
        let provider = ProviderConfig { kind: kind.into(), base_url: base_url.into(), ..Default::default() };
        assert_eq!(models_url(&provider), expected, "{kind} at {base_url}");
    }
}
#[test]
fn a_level_suffix_of_an_agy_model_follows_the_thinking_level() {
    assert_eq!(agy_model("gemini-4-hydrogen-medium", harness_types::ThinkingLevel::High), "gemini-4-hydrogen-high");
}
#[test]
fn agy_models_parse_filters_gemini4_and_merges_without_duplicates() {
    let fake_stdout = "gemini-4-neon-high\tGemini 4 Neon (High)
gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)
gemini-4-neon-medium\tGemini 4 Neon (Medium)
gemini-4-neon-low\tGemini 4 Neon (Low)
gemini-4-carbon-medium\tGemini 4 Carbon (Medium)
gemini-4-carbon-high\tGemini 4 Carbon (High)
gemini-4-carbon-low\tGemini 4 Carbon (Low)
gemini-4-argon-medium\tGemini 4 Argon (Medium)
gemini-4-hydrogen-low\tGemini 4 Hydrogen (Low)
gemini-4-hydrogen-low\tGemini 4 Hydrogen (Low)
gemini-pro-orchestrator-neon\tOrchestrator (Neon)
gemini-pro-orchestrator\tOrchestrator (Carbon)
gemini-helium-high\tGemini Helium (High)
gemini-helium-low\tGemini Helium (Low)
gemini-3.8-flash-high\tGemini 3.8 Flash (High)
claude-opus-5-5-low\tClaude Opus 5.5 (Low)
gpt-oss-120b-medium\tGPT-OSS 120B (Medium)
";
    let parsed = parse_agy_models_output(fake_stdout);
    assert!(parsed.iter().all(|id| !id.starts_with("gemini-4-argon-")));
    assert_eq!(
        parsed,
        vec![
            "gemini-4-neon-high",
            "gemini-4-neon-xhigh",
            "gemini-4-neon-medium",
            "gemini-4-neon-low",
            "gemini-4-carbon-medium",
            "gemini-4-carbon-high",
            "gemini-4-carbon-low",
            "gemini-4-hydrogen-low",
            "gemini-helium-high",
            "gemini-helium-low",
        ]
    );
    let existing = vec!["gemini-4-hydrogen-low".to_owned(), "gemini-4-argon-low".to_owned()];
    let merged = merge_agy_models(&existing, &parsed);
    assert!(merged.iter().all(|id| !id.starts_with("gemini-4-argon-")));
    assert_eq!(
        merged,
        vec![
            "gemini-4-hydrogen-low",
            "gemini-4-neon-high",
            "gemini-4-neon-xhigh",
            "gemini-4-neon-medium",
            "gemini-4-neon-low",
            "gemini-4-carbon-medium",
            "gemini-4-carbon-high",
            "gemini-4-carbon-low",
            "gemini-helium-high",
            "gemini-helium-low",
        ]
    );
}
#[test]
fn agy_models_command_failure_returns_chinese_error() {
    let spawn_err = agy_models_from(Err("agy not found".to_owned()));
    let err_msg = spawn_err.unwrap_err();
    assert!(err_msg.contains("不可用"), "expected Chinese error, got: {err_msg}");

    let empty_err = agy_models_from(Ok(CliProbeOutput {
        status: std::process::ExitStatus::default(),
        stdout: b"claude-opus-5-5-low\tClaude Opus 5.5 (Low)\n".to_vec(),
    }));
    assert!(empty_err.unwrap_err().contains("未发现 gemini-4"));
}

#[tokio::test]
async fn head_5xx_is_not_marked_available_when_discover_models_is_off() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf).await;
        let _ =
            sock.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
    });
    let cfg = ProviderConfig {
        id: "custom-ds".into(),
        kind: "deepseek".into(),
        base_url: format!("http://{addr}"),
        discover_models: false,
        ..Default::default()
    };
    let res =
        inspect_with_key(&cfg, &harness_types::SystemClock, false, crate::ClaudeChannel::default(), Some("k".into()))
            .await;
    let _ = srv.await;
    assert_eq!(res["available"], false);
    assert_eq!(res["connectivity"], "reachable");
}
