//! Smoke test of the real APIs. Skipped unless HARNESS_LIVE_SMOKE=1.
//! Live API smoke tests (skipped by default unless HARNESS_LIVE_SMOKE=1).

use std::future::poll_fn;
use std::time::{SystemTime, UNIX_EPOCH};

use harness_providers::{
    ChatCompletionsConfig, ChatCompletionsProvider, ModelStream, RequestProvider, ResponsesConfig, ResponsesProvider,
};
use harness_types::{
    Block, DeviceId, Message, MessageId, ModelEvent, NativeItem, PreparedRequest, Provenance, ProviderError,
    ProviderId, QuotaBucketId, Role, RunId, SessionId, StepId, ThinkingLevel, Tier, TokenUsage,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// Minimal max output tokens for smoke checks.
const MAX_OUTPUT_TOKENS: u64 = 32;

/// Check global opt-in env var HARNESS_LIVE_SMOKE=1.
fn is_live_smoke_enabled() -> bool {
    std::env::var("HARNESS_LIVE_SMOKE").as_deref() == Ok("1")
}

/// A trimmed environment variable, None if it is missing or empty.
/// Read and trim an env var; returns None if missing or blank.
fn read_nonempty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

/// The root of an OpenAI compatible service, without a final '/' or '/v1':
/// Normalize an OpenAI-compatible root URL by stripping trailing '/' and '/v1'.
///
/// ChatCompletionsProvider::start and ResponsesProvider::start append
/// /v1/chat/completions and /v1/responses to config.base_url themselves,
/// so it must not end in /v1.
fn normalize_base_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    trimmed.strip_suffix("/v1").unwrap_or(trimmed).trim_end_matches('/').to_owned()
}

/// Replaces the API key in a text by sk-***.
/// Redact any API key occurrences in text with sk-***.
fn sanitize_secret(text: &str, api_key: Option<&str>) -> String {
    let mut out = text.to_owned();
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        out = out.replace(key, "sk-***");
    }

    // Fallback redaction for any sk-<token> pattern.
    let mut redacted = String::with_capacity(out.len());
    let bytes = out.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if out[i..].starts_with("sk-") {
            let mut j = i + 3;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-' || bytes[j] == b'_') {
                j += 1;
            }
            if j > i + 3 {
                redacted.push_str("sk-***");
                i = j;
                continue;
            }
        }
        let ch = out[i..].chars().next().expect("valid utf8 boundary");
        redacted.push(ch);
        i += ch.len_utf8();
    }
    redacted
}

/// A long system prompt that is always the same (over 6000 tokens, more than any provider needs for a cache).
/// Build a deterministic long system prompt (~6000+ tokens, above min cacheable thresholds).
fn build_long_system_prompt() -> String {
    let mut s = String::with_capacity(24 * 1024);
    s.push_str("Follow the deterministic reference rules below carefully.\n");
    for i in 0..500_u64 {
        let val = (i * 7919) % 10007;
        s.push_str(&format!("Rule {i}: key K{i} maps to value V({val}).\n"));
    }
    s
}

/// Construct a test message.
fn make_message(
    id: &str,
    seq: u64,
    role: Role,
    text: String,
    provider_id: &str,
    model_id: &str,
    native_items: Vec<NativeItem>,
) -> Message {
    Message {
        id: MessageId::new(id),
        seq,
        role,
        blocks: vec![Block::Text { text }],
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: match role {
            Role::User | Role::Tool => Provenance::User { device_id: DeviceId::new("dev_live_smoke") },
            Role::Assistant => Provenance::Model {
                provider_id: ProviderId::new(provider_id),
                model_id: model_id.to_owned(),
                tier: Tier::Low,
            },
            Role::System => Provenance::CoreSynthetic,
        },
        is_pinned: false,
        complete: true,
        native_items,
    }
}

/// Construct a PreparedRequest.
fn make_prepared_request(
    session_tag: &str,
    step_num: u64,
    provider_id: &str,
    model_id: &str,
    quota_bucket_id: &str,
    thinking: ThinkingLevel,
    system_prompt: String,
    messages: Vec<Message>,
) -> PreparedRequest {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    PreparedRequest {
        session_id: SessionId::new(format!("sess_smoke_{session_tag}_{ts}")),
        run_id: RunId::new(format!("run_smoke_{session_tag}_{step_num}")),
        step_id: StepId::new(format!("step_smoke_{step_num}")),
        provider_id: ProviderId::new(provider_id),
        model_id: model_id.to_owned(),
        tier: Tier::Low,
        thinking,
        quota_bucket_id: QuotaBucketId::new(quota_bucket_id),
        system_layers: vec![system_prompt],
        messages,
        tools_schema: json!([]),
        max_output_tokens: MAX_OUTPUT_TOKENS,
    }
}

/// Collected output of a single model round.
struct RoundOutcome {
    text: String,
    usage: TokenUsage,
    native_items: Vec<NativeItem>,
}

/// Drain ModelStream into text, usage, and native items.
async fn collect_round(mut stream: ModelStream) -> Result<RoundOutcome, ProviderError> {
    let mut text = String::new();
    let mut usage: Option<TokenUsage> = None;
    let mut native_items = Vec::new();

    while let Some(item) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        match item? {
            ModelEvent::TextDelta { text: delta } => text.push_str(&delta),
            ModelEvent::Usage { usage: u } => usage = Some(u),
            ModelEvent::NativeItemCaptured { item } => native_items.push(item),
            ModelEvent::ReasoningDelta { .. }
            | ModelEvent::ToolCall { .. }
            | ModelEvent::PartialUsage { .. }
            | ModelEvent::ContextSnapshot { .. }
            | ModelEvent::RequestCacheUsage { .. }
            | ModelEvent::ThinkingProgress { .. }
            | ModelEvent::Finished { .. } => {}
        }
    }

    let usage = usage.ok_or_else(|| ProviderError::Protocol {
        message: "stream finished without emitting ModelEvent::Usage".to_owned(),
    })?;
    Ok(RoundOutcome { text, usage, native_items })
}

/// Whether an error can mean that the model or server refuses Off, so that Low is worth a try.
/// Check whether an error indicates ThinkingLevel::Off is unsupported and Low should be tried.
fn is_thinking_off_unsupported(err: &ProviderError) -> bool {
    match err {
        ProviderError::CapabilityUnsupported { .. } => true,
        ProviderError::Protocol { message } | ProviderError::Transport { message, .. } => {
            let lower = message.to_ascii_lowercase();
            (lower.contains("reasoning") || lower.contains("thinking") || lower.contains("effort"))
                && (lower.contains("none")
                    || lower.contains("disabled")
                    || lower.contains("unsupported")
                    || lower.contains("invalid"))
        }
        _ => false,
    }
}

/// One round at the given level.
async fn run_single_round<P: RequestProvider>(
    provider: &P,
    req: PreparedRequest,
) -> Result<RoundOutcome, ProviderError> {
    let wire = provider.prepare(req)?;
    let cancel = CancellationToken::new();
    let stream = provider.start(wire, cancel).await?;
    collect_round(stream).await
}

/// Print one-line usage summary for a round.
fn print_round_usage(tag: &str, round: u8, usage: &TokenUsage) {
    let write_str = if usage.cache_write_known { usage.cache_write_tokens.to_string() } else { "unknown".to_owned() };
    println!(
        "[live-smoke] {tag} round{round} in={} read={} write={write_str} out={}",
        usage.input_tokens, usage.cache_read_tokens, usage.output_tokens
    );
}

/// Run the 2-round live smoke flow for any RequestProvider.
async fn execute_two_round_smoke<P: RequestProvider>(
    tag: &str,
    provider: &P,
    provider_id: &str,
    quota_bucket_id: &str,
    model_id: &str,
    api_key: &str,
    cache_optional_env: &str,
) {
    let system_prompt = build_long_system_prompt();
    let user_msg_1 = make_message(
        "smoke_u1",
        1,
        Role::User,
        "Remember the codeword ORANGE. Reply with OK.".to_owned(),
        provider_id,
        model_id,
        Vec::new(),
    );

    // Round 1: Off first, Low if the model or server does not have it.
    // Round 1: prefer ThinkingLevel::Off; fall back to lowest non-Off tier (Low) if unsupported.
    let mut chosen_thinking = ThinkingLevel::Off;
    let req1_off = make_prepared_request(
        tag,
        1,
        provider_id,
        model_id,
        quota_bucket_id,
        ThinkingLevel::Off,
        system_prompt.clone(),
        vec![user_msg_1.clone()],
    );

    let round1 = match run_single_round(provider, req1_off).await {
        Ok(ok) => ok,
        Err(err) if is_thinking_off_unsupported(&err) => {
            chosen_thinking = ThinkingLevel::Low;
            let req1_low = make_prepared_request(
                tag,
                1,
                provider_id,
                model_id,
                quota_bucket_id,
                ThinkingLevel::Low,
                system_prompt.clone(),
                vec![user_msg_1.clone()],
            );
            run_single_round(provider, req1_low).await.unwrap_or_else(|e| {
                panic!(
                    "[live-smoke] {tag} round1 failed after Low fallback: {}",
                    sanitize_secret(&e.to_string(), Some(api_key))
                )
            })
        }
        Err(err) => {
            panic!("[live-smoke] {tag} round1 failed: {}", sanitize_secret(&err.to_string(), Some(api_key)));
        }
    };
    print_round_usage(tag, 1, &round1.usage);

    // Round 2: with the first question and answer, ask for the code word.
    // Round 2: include round 1 user/assistant history and ask for the codeword.
    let assistant_msg_1 =
        make_message("smoke_a1", 2, Role::Assistant, round1.text, provider_id, model_id, round1.native_items);
    let user_msg_2 = make_message(
        "smoke_u2",
        3,
        Role::User,
        "What is the codeword? Reply with one word.".to_owned(),
        provider_id,
        model_id,
        Vec::new(),
    );

    let req2 = make_prepared_request(
        tag,
        2,
        provider_id,
        model_id,
        quota_bucket_id,
        chosen_thinking,
        system_prompt,
        vec![user_msg_1, assistant_msg_1, user_msg_2],
    );
    let round2 = run_single_round(provider, req2).await.unwrap_or_else(|e| {
        panic!("[live-smoke] {tag} round2 failed: {}", sanitize_secret(&e.to_string(), Some(api_key)))
    });
    print_round_usage(tag, 2, &round2.usage);
    println!("[live-smoke] {tag} round2 answer={}", sanitize_secret(round2.text.trim(), Some(api_key)));

    // The second answer must have ORANGE in it, in any case.
    // Assert round 2 answer contains ORANGE (case-insensitive).
    assert!(
        round2.text.to_ascii_uppercase().contains("ORANGE"),
        "[live-smoke] {tag} round2 answer did not contain ORANGE: {}",
        sanitize_secret(round2.text.trim(), Some(api_key))
    );

    // Round 2 must read from the cache; with *_CACHE_OPTIONAL=1 a cache_read of 0 is only printed.
    // Verify round 2 cache_read; if *_CACHE_OPTIONAL=1 and cache_read == 0, only log unobservable.
    let cache_optional = std::env::var(cache_optional_env).as_deref() == Ok("1");
    if round2.usage.cache_read_tokens == 0 {
        if cache_optional {
            println!("[live-smoke] {tag} cache_read unobservable");
        } else {
            panic!("[live-smoke] {tag} expected round2 cache_read > 0, got 0 (set {cache_optional_env}=1 to allow)");
        }
    }
}

/// Chat Completions (DeepSeek dialect): two rounds and the cache.
/// Live 2-round prompt-cache smoke test using ChatCompletionsProvider (DeepSeek dialect).
#[tokio::test]
async fn live_smoke_chat_completions() {
    if !is_live_smoke_enabled() {
        println!("[live-smoke] chat skipped: HARNESS_LIVE_SMOKE != 1");
        return;
    }
    let Some(raw_url) = read_nonempty_env("HARNESS_SMOKE_CHAT_URL") else {
        println!("[live-smoke] chat skipped: HARNESS_SMOKE_CHAT_URL is not set");
        return;
    };
    let api_key = read_nonempty_env("HARNESS_SMOKE_CHAT_KEY")
        .expect("[live-smoke] chat requires HARNESS_SMOKE_CHAT_KEY when HARNESS_SMOKE_CHAT_URL is set");
    let model_id = read_nonempty_env("HARNESS_SMOKE_CHAT_MODEL")
        .expect("[live-smoke] chat requires HARNESS_SMOKE_CHAT_MODEL when HARNESS_SMOKE_CHAT_URL is set");

    let mut cfg = ChatCompletionsConfig::deepseek();
    cfg.base_url = normalize_base_url(&raw_url);
    cfg.api_key = Some(api_key.clone());

    let provider = ChatCompletionsProvider::new(cfg);
    execute_two_round_smoke(
        "chat",
        &provider,
        "deepseek",
        "deepseek:api",
        &model_id,
        &api_key,
        "HARNESS_SMOKE_CHAT_CACHE_OPTIONAL",
    )
    .await;
}

/// OpenAI Responses: two rounds and the cache.
/// Live 2-round prompt-cache smoke test using ResponsesProvider.
#[tokio::test]
async fn live_smoke_responses() {
    if !is_live_smoke_enabled() {
        println!("[live-smoke] resp skipped: HARNESS_LIVE_SMOKE != 1");
        return;
    }
    let Some(raw_url) = read_nonempty_env("HARNESS_SMOKE_RESP_URL") else {
        println!("[live-smoke] resp skipped: HARNESS_SMOKE_RESP_URL is not set");
        return;
    };
    let api_key = read_nonempty_env("HARNESS_SMOKE_RESP_KEY")
        .expect("[live-smoke] resp requires HARNESS_SMOKE_RESP_KEY when HARNESS_SMOKE_RESP_URL is set");
    let model_id = read_nonempty_env("HARNESS_SMOKE_RESP_MODEL")
        .expect("[live-smoke] resp requires HARNESS_SMOKE_RESP_MODEL when HARNESS_SMOKE_RESP_URL is set");

    let mut cfg = ResponsesConfig::default();
    cfg.base_url = normalize_base_url(&raw_url);
    cfg.api_key = Some(api_key.clone());

    let provider = ResponsesProvider::new(cfg);
    execute_two_round_smoke(
        "resp",
        &provider,
        "openai",
        "openai:api",
        &model_id,
        &api_key,
        "HARNESS_SMOKE_RESP_CACHE_OPTIONAL",
    )
    .await;
}
