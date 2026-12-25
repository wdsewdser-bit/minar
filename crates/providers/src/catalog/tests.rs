use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::agy_models::agy_models_from;
use super::cli_probe::{probe_cli, CliProbeOutput, CLI_PROBE_TIMEOUT};
use super::inspect::{show_agy_models, show_claude_models};
use super::*;

/// An API that gives these answers in turn, each on a connection of its own, and keeps what it was asked.
struct Api {
    url: String,
    requests: tokio::task::JoinHandle<Vec<String>>,
}

impl Api {
    async fn with(answers: Vec<(&'static str, &'static str)>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in answers {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                requests.push(String::from_utf8(request).unwrap());
                let length = body.len();
                let answer =
                    format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}");
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
            requests
        });
        Self { url, requests }
    }

    async fn requests(self) -> Vec<String> {
        tokio::time::timeout(Duration::from_secs(30), self.requests).await.expect("a request is missing").unwrap()
    }
}

async fn inspect_with(p: &ProviderConfig, key: &str) -> Value {
    inspect_with_key(p, &harness_types::SystemClock, false, crate::ClaudeChannel::default(), Some(key.into())).await
}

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
async fn an_anthropic_service_without_a_model_list_keeps_the_configured_model() {
    let api = Api::with(vec![("404 Not Found", ""); 3]).await;
    let p = ProviderConfig {
        id: "fixture".into(),
        kind: "anthropic".into(),
        base_url: format!("{}/proxy/anthropic", api.url),
        api_key_env: String::new(),
        models: vec!["saved-model".into()],
        ..Default::default()
    };
    let state = inspect_with(&p, "fixture-api-key").await;
    assert_eq!(state["available"], true);
    assert_eq!(state["conversation_status"], "unverified");
    assert_eq!(state["models"], json!(["saved-model"]));
    assert!(state["reason"].as_str().unwrap().contains("模型列表"));
    let requests = api.requests().await;
    for (request, path) in requests.iter().zip(["/proxy/anthropic/v1/models", "/v1/models", "/models"]) {
        assert!(request.starts_with(&format!("GET {path} ")), "{request}");
    }
}

#[tokio::test]
async fn an_anthropic_model_list_is_read_page_by_page() {
    const FIRST: (&str, &str) = ("200 OK", r#"{"data":[{"id":"first"}],"has_more":true,"last_id":"cursor-1"}"#);
    const SECOND: &str = r#"{"data":[{"id":"second"}],"has_more":false}"#;
    const WITHOUT_CURSOR: &str = r#"{"data":[{"id":"second"}],"has_more":true}"#;
    const SAME_CURSOR: &str = r#"{"data":[{"id":"second"}],"has_more":true,"last_id":"cursor-1"}"#;
    for (second, models, missing) in [
        (("200 OK", SECOND), json!(["first", "second"]), None),
        (("500 Error", SECOND), json!(["first"]), Some("续页失败")),
        (("200 OK", WITHOUT_CURSOR), json!(["first", "second"]), Some("缺少分页游标")),
        (("200 OK", SAME_CURSOR), json!(["first", "second"]), Some("游标重复")),
    ] {
        let api = Api::with(vec![FIRST, second]).await;
        let p = ProviderConfig {
            id: "fixture".into(),
            kind: "anthropic".into(),
            base_url: api.url.clone(),
            api_key_env: "PATH".into(),
            models: vec![],
            ..Default::default()
        };
        let result = tokio::time::timeout(Duration::from_secs(30), inspect(&p)).await.unwrap();
        assert_eq!(result["models"], models);
        match missing {
            Some(reason) => assert!(result["models_error"].as_str().unwrap().contains(reason), "{result}"),
            None => assert!(result["models_error"].is_null(), "{result}"),
        }
        let requests = api.requests().await;
        for (request, path) in requests.iter().zip(["/v1/models", "/v1/models?after_id=cursor-1"]) {
            assert!(request.starts_with(&format!("GET {path} ")), "{request}");
            assert!(request.contains("anthropic-version: 2023-06-01"));
        }
    }
}

#[tokio::test]
async fn models_come_from_the_api_and_a_missing_key_is_named() {
    let api = Api::with(vec![("200 OK", r#"{"data":[{"id":"fixture-flash"}]}"#)]).await;
    let mut p = ProviderConfig {
        id: "fixture".into(),
        kind: "chat_completions".into(),
        base_url: api.url.clone(),
        api_key_env: "PATH".into(),
        models: vec![],
        ..Default::default()
    };
    let ready = inspect(&p).await;
    assert!(api.requests().await[0].starts_with("GET /v1/models "));
    assert_eq!(ready["available"], true);
    assert_eq!(ready["models"][0], "fixture-flash");
    assert_eq!(ready["models_source"], "api");
    p.api_key_env = "HARNESS_MISSING_FIXTURE_W16D".into();
    let missing = inspect(&p).await;
    assert_eq!(missing["available"], false);
    assert!(missing["reason"].as_str().unwrap().contains("HARNESS_MISSING_FIXTURE_W16D"));
}

#[tokio::test]
async fn nothing_that_repeats_the_key_is_shown() {
    for (status, body, models, error) in [
        ("401 Unauthorized", "no such key: sk-fixture", json!(["saved"]), json!("no such key: [REDACTED]")),
        (
            "200 OK",
            r#"{"data":[{"id":"of-sk-fixture"},{"id":"a","name":"of sk-fixture"},{"id":"b","display_name":"sk-fixture"},{"id":" "},{"id":"c"}]}"#,
            json!(["c"]),
            Value::Null,
        ),
    ] {
        let api = Api::with(vec![(status, body)]).await;
        let p = ProviderConfig {
            id: "fixture".into(),
            kind: "responses".into(),
            base_url: api.url.clone(),
            models: vec!["saved".into()],
            ..Default::default()
        };
        let state = inspect_with(&p, "sk-fixture").await;
        assert_eq!(state["models"], models);
        assert_eq!(state["models_error"], error);
        assert!(!state.to_string().contains("sk-fixture"), "{state}");
        assert!(api.requests().await[0].contains("authorization: Bearer sk-fixture"));
    }
}

#[tokio::test]
async fn a_workbuddy_bridge_that_does_not_run_is_named() {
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
fn agy_is_ready_with_a_login_and_a_slow_answer_is_no_missing_login() {
    assert_eq!(agy_login_reason(true, true, false), None);
    assert!(agy_login_reason(true, false, false).unwrap().contains("凭证不存在"));
    let timeout = agy_login_reason(false, true, true).unwrap();
    assert!(timeout.contains("超时"));
    assert!(!timeout.contains("登录"));
}

#[test]
fn the_sdk_names_models_by_their_resolved_id() {
    let raw = json!([{"value":"claude-fable-5-1[1m]","resolvedModel":"claude-fable-5-1"},{"value":"haiku","resolvedModel":"claude-haiku-5-5"}]);
    let ids = discovered_claude_models(&raw);
    assert_eq!(ids, vec!["claude-fable-5-1", "claude-haiku-5-5"]);
    assert_eq!(crate::claude_bridge::normalize_claude_model(&ids[0]), ids[0]);
}

#[test]
fn known_claude_models_are_added_once_and_marked() {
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
async fn without_a_model_list_the_address_only_has_to_answer() {
    for (answer, available) in [("503 Service Unavailable", false), ("404 Not Found", true)] {
        let api = Api::with(vec![(answer, "")]).await;
        let cfg = ProviderConfig {
            id: "custom-ds".into(),
            kind: "deepseek".into(),
            base_url: api.url.clone(),
            discover_models: false,
            ..Default::default()
        };
        let res = inspect_with(&cfg, "sk-fixture").await;
        assert_eq!(res["available"], available);
        assert_eq!(res["connectivity"], "reachable");
        assert_eq!(res["models_source"], "config");
        let request = api.requests().await.remove(0);
        assert!(request.starts_with("HEAD / "), "{request}");
        assert!(!request.contains("sk-fixture"), "the key is not needed here: {request}");
    }
}

#[test]
fn models_of_a_program_that_does_not_name_them_stay_known() {
    let mut agy = json!({"models": ["gemini-4-saved"], "models_source": "builtin", "models_error": null});
    show_agy_models(&["gemini-4-saved".into()], Err("agy failed".into()), &mut agy);
    assert_eq!(agy["models"], json!(["gemini-4-saved"]));
    assert_eq!(agy["models_source"], "builtin");
    assert_eq!(agy["models_error"], "agy failed");
    show_agy_models(&["gemini-4-saved".into()], Ok(vec!["gemini-4-new".into()]), &mut agy);
    assert_eq!(agy["models"], json!(["gemini-4-saved", "gemini-4-new"]));
    assert_eq!(agy["models_source"], "discovered");
    assert_eq!(agy["models_error"], Value::Null);

    let mut claude = json!({"models": [], "models_error": null});
    show_claude_models(Err("no SDK".into()), &mut claude);
    assert_eq!(claude["models_source"], "fallback");
    assert!(claude["models_error"].as_str().unwrap().contains("no SDK"));
    for known in CLAUDE_FALLBACK.iter() {
        assert!(claude["models"].as_array().unwrap().contains(&json!(known)), "{known} is missing");
    }
    let mut claude = json!({"models": [], "models_error": null});
    show_claude_models(Ok((vec!["claude-new".into()], json!({"claude-new": ["low"]}))), &mut claude);
    assert_eq!(claude["models_source"], "sdk");
    assert_eq!(claude["models"][0], "claude-new");
    assert_eq!(claude["thinking_capabilities"], json!({"claude-new": ["low"]}));
    let added = claude["models_supplemental"].as_array().unwrap();
    assert_eq!(claude["models"].as_array().unwrap().len(), 1 + added.len(), "every added model is marked");
}
