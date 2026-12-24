//! Explicit opt-in live check. Never writes credentials or uses the OS vault.
//! Default: ~/.codex/auth.json, no refresh. --plus-check: CPA file via environment,
//! with user-authorized refresh held in memory only, one usage GET and one text turn.
use harness_providers::{
    chatgpt::{native, quota::QuotaSnapshot, *},
    *,
};
use harness_types::*;
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;
struct Volatile(Mutex<TokenSet>);
impl TokenKeyring for Volatile {
    fn load(&self) -> Result<Option<TokenSet>, AuthError> {
        Ok(Some(self.0.lock().unwrap().clone()))
    }
    fn store(&self, t: &TokenSet) -> Result<(), AuthError> {
        *self.0.lock().unwrap() = t.clone();
        Ok(())
    }
}
struct NoRefresh;
impl OAuthTransport for NoRefresh {
    fn exchange(&self, _: CodeExchange) -> BoxFuture<Result<TokenSet, AuthError>> {
        Box::pin(async { Err(AuthError::LoginRequired) })
    }
    fn refresh(&self, _: TokenSet) -> BoxFuture<Result<TokenSet, AuthError>> {
        Box::pin(async { Err(AuthError::LoginRequired) })
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("live_check: {e}");
        std::process::exit(1);
    }
}
fn safe_error(e: ProviderError) -> String {
    let (kind, message) = match e {
        ProviderError::AuthRequired { message } => ("auth_required", message),
        ProviderError::CapabilityUnsupported { capability } => ("capability_unsupported", capability),
        ProviderError::RateLimited { message, .. } => ("rate_limited", message),
        ProviderError::Protocol { message } => ("protocol", message),
        _ => return "transport_or_stream_error (detail redacted)".into(),
    };
    let status = message
        .split("HTTP ")
        .nth(1)
        .and_then(|s| s.get(..3))
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or("unknown");
    format!("http_status={status} error_type={kind} (detail redacted; no unchanged retry)")
}
async fn team_fast_probe() -> Result<(), String> {
    use harness_providers::chatgpt::session::{ChatGptSession, FastMode};
    let session = Arc::new(ChatGptSession::default());
    let a = session
        .team_probe_provider(FastMode::Off)
        .await
        .map_err(|_| "no readable Team credential with at least 3 minutes remaining; no refresh attempted")?;
    let b = session.team_probe_provider(FastMode::TeamOnly).await.map_err(|_| "Team credential unavailable")?;
    for n in 1..=3 {
        for (group, provider) in [("A", &a), ("B", &b)] {
            let message = Message {
                id: "probe".into(),
                seq: 1,
                role: Role::User,
                blocks: vec![Block::Text { text: "写 400 字关于海的短文。".into() }],
                extracted_notes: vec![],
                skeletal_summary: String::new(),
                canonical_bytes_ref: None,
                source: Provenance::User { device_id: "probe".into() },
                is_pinned: false,
                complete: true,
                native_items: vec![],
            };
            let wire = provider
                .prepare(PreparedRequest {
                    session_id: "probe".into(),
                    run_id: format!("{group}-{n}").into(),
                    step_id: "step".into(),
                    provider_id: "chatgpt".into(),
                    model_id: "gpt-6.2-sol".into(),
                    tier: Tier::Low,
                    thinking: ThinkingLevel::Low,
                    quota_bucket_id: native::QUOTA_BUCKET.into(),
                    system_layers: vec![],
                    messages: vec![message],
                    tools_schema: serde_json::json!([]),
                    max_output_tokens: 512,
                })
                .map_err(safe_error)?;
            println!("{group}{n} payload_keys={:?}", wire.payload.as_object().unwrap().keys().collect::<Vec<_>>());
            let mut stream = provider.start(wire, CancellationToken::new()).await.map_err(safe_error)?;
            let (mut first, mut output, mut created, mut completed, mut done) = (None, None, None, None, false);
            while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
                match event.map_err(safe_error)? {
                    ModelEvent::TextDelta { .. } | ModelEvent::ReasoningDelta { .. } => {
                        first.get_or_insert_with(std::time::Instant::now);
                    }
                    ModelEvent::Usage { usage } => output = Some(usage.output_tokens),
                    ModelEvent::NativeItemCaptured { item } if item.kind == "service_tier" => {
                        let value = item.payload["service_tier"].as_str().map(str::to_owned);
                        if item.payload["event"] == "response.created" {
                            created = value;
                        } else {
                            completed = value;
                        }
                    }
                    ModelEvent::Finished { .. } => {
                        done = true;
                        break;
                    }
                    _ => {}
                }
            }
            let seconds = first.ok_or("no first token")?.elapsed().as_secs_f64();
            let tokens = output.filter(|_| done && seconds > 0.0).ok_or("no completed usage")?;
            println!("{group}{n} created={created:?} completed={completed:?} output_tokens={tokens} generation_seconds={seconds:.3} tokens_per_second={:.2}", tokens as f64 / seconds);
        }
    }
    Ok(())
}

async fn run() -> Result<(), String> {
    let args = std::env::args().collect::<Vec<_>>();
    if args.iter().any(|a| a == "--team-fast-probe") {
        return team_fast_probe().await;
    }
    let plus = args.iter().any(|a| a == "--plus-check");
    let path = if plus {
        std::path::PathBuf::from(std::env::var_os("CHATGPT_TEST_AUTH_FILE").ok_or("CHATGPT_TEST_AUTH_FILE required")?)
    } else {
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).ok_or("home unavailable")?;
        std::path::PathBuf::from(home).join(".codex/auth.json")
    };
    let text = std::fs::read_to_string(&path).map_err(|_| "credential file unavailable")?;
    let original_hash = Sha256::digest(text.as_bytes());
    let mut tokens = if plus {
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|_| "CPA credential JSON invalid")?;
        native::parse_codex_auth(&serde_json::json!({"tokens":value}).to_string())
            .map_err(|_| "CPA credential fields invalid")?
    } else {
        native::parse_codex_auth(&text).map_err(|_| "Codex credential fields invalid")?
    };
    if args.iter().any(|a| a == "--credential-metadata-only") {
        let access = native::claims(&tokens.access_token).ok_or("invalid access claims")?;
        println!(
            "access_claim_plan_type={}",
            access["https://api.openai.com/auth"]["chatgpt_plan_type"].as_str().unwrap_or("unknown")
        );
        println!(
            "stored_account_matches_access_claim={}",
            access["https://api.openai.com/auth"]["chatgpt_account_id"]
                .as_str()
                .is_none_or(|id| id == tokens.account_id)
        );
        println!("access_expired={}", tokens.expires_at_secs <= auth::unix_now());
        return Ok(());
    }
    if tokens.expires_at_secs <= auth::unix_now() + 60 {
        if !plus {
            return Err("access token expired; no refresh attempted for read-only Codex credentials".into());
        }
        tokens = native::NativeOAuth::default()
            .refresh(tokens)
            .await
            .map_err(|e| format!("memory-only refresh failed: {e}"))?;
        println!("memory_only_refresh=true");
    } else {
        println!("memory_only_refresh=false");
    }
    let quota = Arc::new(Mutex::new(QuotaSnapshot::default()));
    if plus || args.iter().any(|a| a == "--usage-only") {
        let response = native::client()
            .get(native::USAGE_URL)
            .bearer_auth(&tokens.access_token)
            .header("chatgpt-account-id", &tokens.account_id)
            .header("originator", "harness")
            .send()
            .await
            .map_err(|_| "usage transport error")?;
        println!("usage_http_status={}", response.status().as_u16());
        if !response.status().is_success() {
            return Err("usage rejected (body redacted); no unchanged retry".into());
        }
        let value: serde_json::Value = response.json().await.map_err(|_| "usage JSON invalid")?;
        quota.lock().unwrap().observe_usage(&value, (auth::unix_now() * 1000) as i64);
        println!("plan_type={}", value["plan_type"].as_str().unwrap_or("unknown"));
        if !plus {
            print_quota(&quota)?;
            return Ok(());
        }
    }
    let response = native::client()
        .get(format!("{}/models", native::BASE_URL))
        .query(&[("client_version", native::CATALOG_VERSION)])
        .bearer_auth(&tokens.access_token)
        .header("chatgpt-account-id", &tokens.account_id)
        .header("originator", "harness")
        .send()
        .await
        .map_err(|_| "model discovery transport error")?;
    println!("discovery_http_status={}", response.status().as_u16());
    if !response.status().is_success() {
        return Err("model discovery rejected (body redacted); no unchanged retry".into());
    }
    let catalog: serde_json::Value = response.json().await.map_err(|_| "model catalog invalid")?;
    let eligible = catalog["models"]
        .as_array()
        .ok_or("missing model catalog")?
        .iter()
        .filter(|m| m["visibility"].as_str() != Some("hide"))
        .filter_map(|m| m["slug"].as_str())
        .collect::<Vec<_>>();
    println!("eligible_models={}", eligible.join(","));
    if !plus && !args.iter().any(|a| a == "--call") {
        return Ok(());
    }
    let model = args
        .windows(2)
        .find(|w| w[0] == "--model")
        .map(|w| w[1].clone())
        .ok_or("explicit --model required; choose from published Codex credit rates")?;
    if !eligible.contains(&model.as_str()) {
        return Err("model not advertised for this subscription".into());
    }
    let transport: Arc<dyn OAuthTransport> =
        if plus { Arc::new(native::NativeOAuth::default()) } else { Arc::new(NoRefresh) };
    let auth = Arc::new(
        AuthManager::new(
            true,
            native::ISSUER.into(),
            tokens.account_id.clone(),
            Arc::new(Volatile(Mutex::new(tokens))),
            transport,
        )
        .map_err(|_| "auth manager")?,
    );
    let cache = quota.clone();
    let http = ReqwestTransport::with_client(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| "HTTP client")?,
    )
    .with_header_observer(Arc::new(move |h| cache.lock().unwrap().observe(h, (auth::unix_now() * 1000) as i64)));
    let provider = ChatGptProvider::with_transport(
        ChatGptConfig { enabled: true, responses_url: native::RESPONSES_URL.into() },
        auth,
        Arc::new(http),
    )
    .map_err(|_| "adapter config")?;
    for tool in if plus { vec![false] } else { vec![false, true] } {
        let message = Message {
            id: "live-message".into(),
            seq: 1,
            role: Role::User,
            blocks: vec![Block::Text {
                text: if tool {
                    "Call report_ok exactly once with value ok. Do not answer before the tool call."
                } else {
                    "回复 ok"
                }
                .into(),
            }],
            extracted_notes: vec![],
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::User { device_id: "live-device".into() },
            is_pinned: false,
            complete: true,
            native_items: vec![],
        };
        let request = PreparedRequest {
            session_id: "chatgpt-live".into(),
            run_id: "live".into(),
            step_id: if tool { "tool" } else { "text" }.into(),
            provider_id: "chatgpt".into(),
            model_id: model.clone(),
            tier: Tier::Low,
            thinking: ThinkingLevel::Low,
            quota_bucket_id: native::QUOTA_BUCKET.into(),
            system_layers: vec!["You are a concise assistant. Follow the user's request.".into()],
            messages: vec![message],
            tools_schema: if tool {
                serde_json::json!([{"name":"report_ok","description":"Harmless tool contract check","parameters":{"type":"object","properties":{"value":{"type":"string","enum":["ok"]}},"required":["value"],"additionalProperties":false}}])
            } else {
                serde_json::json!([])
            },
            max_output_tokens: 64,
        };
        let mut wire = provider.prepare(request).map_err(safe_error)?;
        if tool {
            wire.payload["tool_choice"] = serde_json::json!({"type":"function","name":"report_ok"});
        }
        let mut stream = provider.start(wire, CancellationToken::new()).await.map_err(safe_error)?;
        let (mut text, mut calls, mut finished) = (String::new(), 0, false);
        loop {
            let event =
                tokio::time::timeout(Duration::from_secs(90), std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)))
                    .await
                    .map_err(|_| "stream timeout")?;
            let Some(event) = event else {
                break;
            };
            match event.map_err(safe_error)? {
                ModelEvent::TextDelta { text: t } => text.push_str(&t),
                ModelEvent::ToolCall { .. } => calls += 1,
                ModelEvent::Finished { .. } => finished = true,
                _ => {}
            }
        }
        println!(
            "case={} model={} finished={} text={:?} tool_calls={}",
            if tool { "tool" } else { "text" },
            model,
            finished,
            text.chars().take(80).collect::<String>(),
            calls
        );
        if !finished || if tool { calls != 1 } else { !text.to_lowercase().contains("ok") } {
            return Err("stream assertion failed".into());
        }
    }
    print_quota(&quota)?;
    let after = std::fs::read(&path).map_err(|_| "credential file verification failed")?;
    if original_hash != Sha256::digest(after) {
        return Err("credential file changed externally during test".into());
    }
    println!("credential_file_unchanged=true");
    let q = quota.lock().unwrap();
    if q.windows.is_empty() {
        return Err("quota remains unknown".into());
    }
    if plus && (!q.windows.iter().any(|w| w.id == "5h") || !q.windows.iter().any(|w| w.id == "weekly")) {
        return Err("Plus usage did not provide 5h and weekly windows; other windows preserved".into());
    }
    Ok(())
}
fn print_quota(q: &Mutex<QuotaSnapshot>) -> Result<(), String> {
    println!("quota={}", serde_json::to_string(&*q.lock().unwrap()).map_err(|_| "quota serialization")?);
    Ok(())
}
