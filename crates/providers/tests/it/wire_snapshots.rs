//! Pins the exact request every adapter sends: URL, headers and body.
//!
//! Prompt caches match on bytes. A refactoring that moves a key, renames a field or changes a separator makes every
//! running session pay for a cold prompt, and no other test notices. After a deliberate change run the tests once with
//! `UPDATE_WIRE_SNAPSHOTS=1` and review the diff of `tests/snapshots`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use harness_providers::{
    AnthropicConfig, AnthropicProvider, BoxFuture, CapabilityTable, ChatCompletionsConfig, ChatCompletionsProvider,
    GeminiNativeConfig, GeminiNativeProvider, HttpRequestSpec, HttpSseResponse, HttpTransport, HttpTransportError,
    ImageResolver, RequestProvider, ResponsesConfig, ResponsesProvider,
};
use harness_types::{
    BlobRef, Block, CallId, DeviceId, Message, MessageId, NativeItem, PrefetchedSlice, PreparedRequest, Provenance,
    ProviderError, ProviderId, QuotaBucketId, Role, RunId, SessionId, StepId, ThinkingLevel, Tier, ToolImage,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

const TEST_KEY: &str = "sk-test-dummy-000000";
const LEVELS: [ThinkingLevel; 7] = [
    ThinkingLevel::Off,
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
    ThinkingLevel::XHigh,
    ThinkingLevel::Max,
    ThinkingLevel::Persistent,
];

/// Compares `actual` with the stored file, or rewrites the file when an update was asked for.
fn assert_snapshot(name: &str, actual: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("snapshots").join(name);
    if std::env::var_os("UPDATE_WIRE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_default().replace("\r\n", "\n");
    if expected == actual {
        return;
    }
    let line = expected.lines().zip(actual.lines()).take_while(|(old, new)| old == new).count();
    let context = |text: &str| text.lines().skip(line.saturating_sub(6)).take(14).collect::<Vec<_>>().join("\n");
    panic!(
        "{name} differs from line {}.\n--- stored\n{}\n--- sent now\n{}",
        line + 1,
        context(&expected),
        context(actual)
    );
}

/// Records the request and refuses it, so no adapter reads a response.
#[derive(Default)]
struct CaptureTransport {
    requests: Mutex<Vec<HttpRequestSpec>>,
}

impl HttpTransport for CaptureTransport {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        _cancel: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
        self.requests.lock().unwrap().push(req);
        Box::pin(async { Err(HttpTransportError::Transport { message: "captured".into(), retryable: false }) })
    }
}

/// Every image resolves to the same three bytes.
struct FixedImage;

impl ImageResolver for FixedImage {
    fn resolve(&self, _blob: &BlobRef) -> Result<Vec<u8>, ProviderError> {
        Ok(vec![1, 2, 3])
    }
}

fn message(seq: u64, role: Role, blocks: Vec<Block>) -> Message {
    Message {
        id: MessageId::new(format!("m{seq}")),
        seq,
        role,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: match role {
            Role::User | Role::Tool => Provenance::User { device_id: DeviceId::new("device") },
            Role::Assistant => Provenance::Model {
                provider_id: ProviderId::new("origin"),
                model_id: "origin-model".to_owned(),
                tier: Tier::High,
            },
            Role::System => Provenance::CoreSynthetic,
        },
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    }
}

fn text(value: &str) -> Block {
    Block::Text { text: value.to_owned() }
}

fn tool_use(id: &str, name: &str, input: Value) -> Block {
    Block::ToolUse { call_id: CallId::new(id), name: name.to_owned(), input, rationale: Some("why".to_owned()) }
}

fn tool_result(id: &str, content: &str, is_error: bool, images: Vec<ToolImage>) -> Block {
    Block::ToolResult { images, call_id: CallId::new(id), content: content.to_owned(), is_error, artifact_ref: None }
}

fn blob() -> BlobRef {
    BlobRef::from_bytes(&[1, 2, 3], "image/png")
}

/// The provider items each channel stores next to an assistant message; every adapter must pick only its own.
fn native_items(id: &str) -> Vec<NativeItem> {
    let item = |backend: &str, kind: &str, payload: Value| NativeItem {
        backend: backend.to_owned(),
        kind: kind.to_owned(),
        payload,
    };
    vec![
        item("anthropic", "thinking", json!({"type":"thinking","thinking":format!("think {id}"),"signature":"sig"})),
        item("anthropic", "redacted_thinking", json!({"type":"redacted_thinking","data":"opaque"})),
        item(
            "responses",
            "reasoning",
            json!({"id":format!("rs_{id}"),"summary":[{"type":"summary_text","text":"plan"}],"encrypted_content":"enc"}),
        ),
    ]
}

fn assistant_with_tools(seq: u64, native: bool) -> Message {
    let mut assistant = message(
        seq,
        Role::Assistant,
        vec![
            Block::Reasoning { text: format!("reasoning {seq}"), signature: None },
            text("Reading two files."),
            tool_use(&format!("call_{seq}a"), "read_file", json!({"path":"src/main.rs","limit":20})),
            tool_use(&format!("call_{seq}b"), "read_file", json!({"path":"missing.rs"})),
        ],
    );
    if native {
        assistant.native_items = native_items(&seq.to_string());
    }
    assistant
}

fn tool_results(seq: u64, call_seq: u64, images: Vec<ToolImage>) -> Message {
    message(
        seq,
        Role::Tool,
        vec![
            tool_result(&format!("call_{call_seq}a"), "fn main() {}\n", false, images),
            tool_result(&format!("call_{call_seq}b"), "{\"error\":\"NOT_FOUND\"}", true, Vec::new()),
        ],
    )
}

/// The conversation shapes whose encoding differs between the adapters.
fn conversations() -> Vec<(&'static str, Vec<Message>)> {
    let screenshot = ToolImage { blob: blob(), path: "shot.png".to_owned(), width: 8, height: 4 };
    vec![
        (
            "first_turn_with_image",
            vec![message(1, Role::User, vec![text("Look at this."), Block::Image { blob: blob(), alt_text: None }])],
        ),
        (
            "active_tool_loop",
            vec![
                message(1, Role::User, vec![text("Fix the build.")]),
                assistant_with_tools(2, true),
                tool_results(3, 2, vec![screenshot]),
            ],
        ),
        (
            "finished_turn_then_question",
            vec![
                message(1, Role::User, vec![text("Fix the build.")]),
                assistant_with_tools(2, true),
                tool_results(3, 2, Vec::new()),
                {
                    let mut answer = message(4, Role::Assistant, vec![text("Done.")]);
                    answer.native_items = native_items("4");
                    answer
                },
                message(5, Role::User, vec![text("Thanks. What next?")]),
            ],
        ),
        (
            "history_without_native_items",
            vec![
                message(1, Role::User, vec![text("Fix the build.")]),
                assistant_with_tools(2, false),
                tool_results(3, 2, Vec::new()),
                message(4, Role::Assistant, vec![text("Done.")]),
                message(5, Role::User, vec![text("Again.")]),
            ],
        ),
        (
            "squash_prefetch_and_notes",
            vec![
                message(
                    1,
                    Role::System,
                    vec![
                        Block::SystemSquash { summary: "Summary of 40 messages.".to_owned(), squashed_through_seq: 40 },
                        text("Extra system text."),
                    ],
                ),
                message(
                    2,
                    Role::User,
                    vec![
                        Block::PrefetchedContext {
                            slices: vec![PrefetchedSlice {
                                path: "src/lib.rs".to_owned(),
                                start_line: 3,
                                end_line: 4,
                                rev_short: "abcd1234".to_owned(),
                                verbatim_lines: "3: a\n4: b".to_owned(),
                                reason: "named in the request".to_owned(),
                            }],
                        },
                        text("Continue."),
                        Block::HarnessNote { source: "clock".to_owned(), text: "It is noon.".to_owned() },
                    ],
                ),
            ],
        ),
        (
            "text_between_calls_and_results",
            vec![
                message(1, Role::User, vec![text("Fix the build.")]),
                message(
                    2,
                    Role::Assistant,
                    vec![
                        text("First the source."),
                        tool_use("call_1", "read_file", json!({"path":"src/main.rs"})),
                        text("Then the tests."),
                        tool_use("call_2", "read_file", json!({"path":"tests/it.rs"})),
                    ],
                ),
                message(
                    3,
                    Role::User,
                    vec![
                        Block::SystemSquash { summary: "Summary of 2 messages.".to_owned(), squashed_through_seq: 2 },
                        tool_result("call_1", "fn main() {}\n", false, Vec::new()),
                        text("The tests come next."),
                        tool_result("call_2", "mod it;\n", false, Vec::new()),
                        text("Go on."),
                    ],
                ),
            ],
        ),
    ]
}

fn request(provider: &str, model: &str, messages: Vec<Message>) -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new("session-1-subagent-2"),
        run_id: RunId::new("run-1"),
        step_id: StepId::new("step-1"),
        provider_id: ProviderId::new(provider),
        model_id: model.to_owned(),
        tier: Tier::High,
        thinking: ThinkingLevel::High,
        quota_bucket_id: QuotaBucketId::new(""),
        system_layers: vec!["Rules.".to_owned(), String::new(), "Project.".to_owned(), "Handoff.".to_owned()],
        messages,
        tools_schema: json!([
            {
                "name": "read_file",
                "description": "Read a file.",
                "parameters": {"type":"object","properties":{"path":{"type":"string"},"limit":{"type":"integer"}},"required":["path"]}
            },
            {"type":"function","function":{"name":"report","description":"Report progress.","parameters":{"type":"object","properties":{}}}}
        ]),
        max_output_tokens: 32_000,
    }
}

/// Sends one request through `prepare` and `start` and returns what reached the transport, without the key.
async fn sent(provider: &dyn RequestProvider, transport: &CaptureTransport, request: PreparedRequest) -> Value {
    let wire = match provider.prepare(request) {
        Ok(wire) => wire,
        Err(error) => return json!({ "refused": error.to_string() }),
    };
    let wire_hash = wire.wire_hash.clone();
    let _ = provider.start(wire, CancellationToken::new()).await;
    let spec = transport.requests.lock().unwrap().pop().expect("the adapter sends one request");
    let bytes = spec.body.text().as_bytes();
    assert_eq!(blake3::hash(bytes).to_hex().as_str(), wire_hash, "wire_hash describes the body that is sent");
    let headers: Vec<String> = spec
        .headers
        .iter()
        .map(|(name, value)| format!("{name}: {}", value.replace(TEST_KEY, "<key>").replace("access-old", "<token>")))
        .collect();
    json!({ "url": spec.url, "headers": headers, "bytes": bytes.len(), "body_blake3": wire_hash, "body": spec.body.json() })
}

async fn assert_conversations(
    file: &str,
    provider: &dyn RequestProvider,
    transport: &CaptureTransport,
    ids: (&str, &str),
) {
    let mut cases = BTreeMap::new();
    for (name, messages) in conversations() {
        cases.insert(name, sent(provider, transport, request(ids.0, ids.1, messages)).await);
    }
    assert_snapshot(&format!("wire/{file}.json"), &format!("{}\n", serde_json::to_string_pretty(&cases).unwrap()));
}

fn anthropic(transport: &Arc<CaptureTransport>) -> AnthropicProvider {
    let config = AnthropicConfig { api_key: Some(TEST_KEY.to_owned()), ..AnthropicConfig::default() };
    AnthropicProvider::with_transport(config, Arc::clone(transport) as _).with_image_resolver(Arc::new(FixedImage))
}

fn responses(transport: &Arc<CaptureTransport>) -> ResponsesProvider {
    let config = ResponsesConfig { api_key: Some(TEST_KEY.to_owned()), ..ResponsesConfig::default() };
    ResponsesProvider::with_transport(config, Arc::clone(transport) as _).with_image_resolver(Arc::new(FixedImage))
}

fn chat(config: ChatCompletionsConfig, transport: &Arc<CaptureTransport>) -> ChatCompletionsProvider {
    let config = ChatCompletionsConfig { api_key: Some(TEST_KEY.to_owned()), ..config };
    ChatCompletionsProvider::with_transport(config, Arc::clone(transport) as _)
        .with_image_resolver(Arc::new(FixedImage))
}

fn gemini(transport: &Arc<CaptureTransport>) -> GeminiNativeProvider {
    let config = GeminiNativeConfig { api_key: Some(TEST_KEY.to_owned()), ..GeminiNativeConfig::agy_gateway() };
    GeminiNativeProvider::with_transport(config, Arc::clone(transport) as _).with_image_resolver(Arc::new(FixedImage))
}

#[tokio::test]
async fn anthropic_requests_are_unchanged() {
    let transport = Arc::new(CaptureTransport::default());
    assert_conversations("anthropic", &anthropic(&transport), &transport, ("anthropic", "claude-opus-5-6")).await;
}

/// Stripping old thinking and a one-hour cache are options of the same adapter with their own request fields.
#[tokio::test]
async fn anthropic_requests_with_stripped_thinking_are_unchanged() {
    let transport = Arc::new(CaptureTransport::default());
    let config = AnthropicConfig {
        api_key: Some(TEST_KEY.to_owned()),
        strip_historical_thinking: true,
        cache_ttl_secs: 3600,
        beta_headers: vec!["one-beta,two-beta".to_owned(), "one-beta".to_owned()],
        ..AnthropicConfig::default()
    };
    let provider = AnthropicProvider::with_transport(config, Arc::clone(&transport) as _)
        .with_image_resolver(Arc::new(FixedImage));
    assert_conversations("anthropic_strip", &provider, &transport, ("anthropic", "claude-opus-5-6")).await;
}

#[tokio::test]
async fn responses_requests_are_unchanged() {
    let transport = Arc::new(CaptureTransport::default());
    assert_conversations("responses", &responses(&transport), &transport, ("openai", "gpt-6-astra")).await;
}

#[tokio::test]
async fn chat_completions_requests_are_unchanged() {
    let transport = Arc::new(CaptureTransport::default());
    let provider = chat(ChatCompletionsConfig::openai(), &transport);
    assert_conversations("chat_openai", &provider, &transport, ("openai", "gpt-6-astra")).await;
}

#[tokio::test]
async fn deepseek_requests_are_unchanged() {
    let transport = Arc::new(CaptureTransport::default());
    let provider = chat(ChatCompletionsConfig::deepseek(), &transport);
    assert_conversations("chat_deepseek", &provider, &transport, ("deepseek", "deepseek-v4-pro")).await;
}

#[tokio::test]
async fn gemini_requests_are_unchanged() {
    let transport = Arc::new(CaptureTransport::default());
    assert_conversations("gemini", &gemini(&transport), &transport, ("agy", "gemini-4-carbon")).await;
}

/// Everything in the body that depends on the thinking level, for each built-in model of the adapter's providers.
async fn effort_lines(
    codec: &str,
    provider: &dyn RequestProvider,
    transport: &CaptureTransport,
    provider_ids: &[&str],
    out: &mut String,
) {
    let table = CapabilityTable::default();
    let mut models: Vec<(String, String)> = table
        .entries()
        .iter()
        .filter(|entry| provider_ids.contains(&entry.provider_id.as_str()))
        .map(|entry| (entry.provider_id.to_string(), entry.model_id.clone()))
        .collect();
    models.push((provider_ids[0].to_owned(), "vendor-model-without-an-entry".to_owned()));
    models.sort();
    models.dedup();
    for (provider_id, model) in models {
        for level in LEVELS {
            let mut request = request(&provider_id, &model, vec![message(1, Role::User, vec![text("Hi.")])]);
            request.thinking = level;
            let mut sent = sent(provider, transport, request).await;
            let shown = match sent.get_mut("body").and_then(Value::as_object_mut) {
                Some(body) => {
                    for key in ["messages", "input", "contents", "system", "instructions", "systemInstruction", "tools"]
                    {
                        body.remove(key);
                    }
                    Value::Object(std::mem::take(body))
                }
                None => sent,
            };
            out.push_str(&format!("{codec} {provider_id}/{model} {level:?} {shown}\n"));
        }
    }
}

#[tokio::test]
async fn thinking_level_mapping_is_unchanged() {
    let transport = Arc::new(CaptureTransport::default());
    let mut out = String::new();
    effort_lines("anthropic", &anthropic(&transport), &transport, &["anthropic"], &mut out).await;
    effort_lines("responses", &responses(&transport), &transport, &["openai", "deepseek"], &mut out).await;
    let openai = chat(ChatCompletionsConfig::openai(), &transport);
    effort_lines("chat-openai", &openai, &transport, &["openai", "deepseek"], &mut out).await;
    let deepseek = chat(ChatCompletionsConfig::deepseek(), &transport);
    effort_lines("chat-deepseek", &deepseek, &transport, &["deepseek"], &mut out).await;
    effort_lines("gemini", &gemini(&transport), &transport, &["agy"], &mut out).await;
    assert_snapshot("wire/thinking_levels.txt", &out);
}

/// The built-in model table decides windows, prices, vision and effort names for every channel.
#[test]
fn built_in_model_table_is_unchanged() {
    const VENDORS: [&str; 5] = ["anthropic", "claude-bridge", "openai", "deepseek", "agy"];
    let table = CapabilityTable::default();
    let mut out = String::new();
    for entry in table.entries().iter().filter(|entry| VENDORS.contains(&entry.provider_id.as_str())) {
        out.push_str(&serde_json::to_string(entry).unwrap());
        out.push('\n');
    }
    assert_snapshot("capability_table.jsonl", &out);
}

#[cfg(feature = "chatgpt-experimental")]
mod chatgpt {
    use super::*;
    use harness_providers::chatgpt::{
        AuthError, AuthManager, ChatGptConfig, ChatGptProvider, CodeExchange, OAuthTransport, TokenKeyring, TokenSet,
    };

    struct FixedKeyring;

    impl TokenKeyring for FixedKeyring {
        fn load(&self) -> Result<Option<TokenSet>, AuthError> {
            Ok(Some(TokenSet {
                issuer: "https://issuer.example".into(),
                account_id: "account".into(),
                chatgpt_account_user_id: None,
                email: None,
                display_name: None,
                plan_type: None,
                workspace_id: None,
                workspace_name: None,
                access_token: "access-old".into(),
                refresh_token: "refresh-old".into(),
                expires_at_secs: u64::MAX,
            }))
        }

        fn store(&self, _tokens: &TokenSet) -> Result<(), AuthError> {
            Ok(())
        }
    }

    struct NoOAuth;

    impl OAuthTransport for NoOAuth {
        fn exchange(&self, _request: CodeExchange) -> BoxFuture<Result<TokenSet, AuthError>> {
            unreachable!("the snapshot never signs in")
        }

        fn refresh(&self, _previous: TokenSet) -> BoxFuture<Result<TokenSet, AuthError>> {
            unreachable!("the token never expires")
        }
    }

    #[tokio::test]
    async fn chatgpt_requests_are_unchanged() {
        let transport = Arc::new(CaptureTransport::default());
        let auth = AuthManager::new(
            true,
            "https://issuer.example".into(),
            "account".into(),
            Arc::new(FixedKeyring),
            Arc::new(NoOAuth),
        );
        let provider = ChatGptProvider::with_transport(
            ChatGptConfig { enabled: true, responses_url: "https://approved.example/responses".into() },
            Arc::new(auth.unwrap()),
            Arc::clone(&transport) as _,
        )
        .unwrap()
        .with_image_resolver(Arc::new(FixedImage));
        let mut cases = BTreeMap::new();
        for (name, messages) in conversations() {
            let mut request = request("chatgpt", "gpt-6-astra", messages);
            request.quota_bucket_id = QuotaBucketId::new("chatgpt:subscription");
            cases.insert(name, sent(&provider, &transport, request).await);
        }
        assert_snapshot("wire/chatgpt.json", &format!("{}\n", serde_json::to_string_pretty(&cases).unwrap()));
    }
}
