//! Image generation on the signed-in accounts.

use super::*;
use crate::{HttpRequestSpec, HttpSseResponse, HttpStatusFailure, HttpTransport, HttpTransportError};

const EXHAUSTED: &str = r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":7200}}"#;

struct Once(Option<bytes::Bytes>);
impl futures_core::Stream for Once {
    type Item = Result<bytes::Bytes, ProviderError>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(self.0.take().map(Ok))
    }
}
/// Answers with the listed status for an account, otherwise with one image.
#[derive(Default)]
struct Images {
    sent: Mutex<Vec<(String, String, Value)>>,
    fail: Vec<(&'static str, u16, &'static str)>,
}
impl HttpTransport for Images {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        _: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
        let id = req.headers.iter().find(|(k, _)| k == "chatgpt-account-id").unwrap().1.clone();
        let failure = self.fail.iter().find(|f| f.0 == id).map(|f| HttpStatusFailure {
            status: f.1,
            retry_after_ms: None,
            body: f.2.into(),
        });
        self.sent.lock().unwrap().push((id, req.url, req.body.json()));
        Box::pin(async move {
            match failure {
                Some(failure) => Err(HttpTransportError::Status(failure)),
                None => Ok(HttpSseResponse {
                    status: 200,
                    stream: Box::pin(Once(Some(r#"{"data":[{"b64_json":"aW1n"}],"size":"1024x1024"}"#.into()))),
                }),
            }
        })
    }
}
impl Images {
    fn accounts(&self) -> Vec<String> {
        self.sent.lock().unwrap().iter().map(|s| s.0.clone()).collect()
    }
}

async fn fixture(fail: Vec<(&'static str, u16, &'static str)>) -> (ChatGptSession, Arc<Images>) {
    let http = Arc::new(Images { fail, ..Default::default() });
    let session = ChatGptSession {
        storage: Arc::new(MemoryVault::default()),
        transport: Some(http.clone()),
        ..Default::default()
    };
    session.install(tokens("alice"), true).await.unwrap();
    session.install(tokens("bob"), true).await.unwrap();
    (session, http)
}
fn request() -> ImageRequest {
    ImageRequest { prompt: "a fox".into(), references: vec![] }
}
async fn generate(s: &ChatGptSession) -> Result<GeneratedImage, ProviderError> {
    s.generate_image(&request(), &CancellationToken::new()).await
}

#[tokio::test]
async fn exhausted_image_quota_uses_the_next_account_and_leaves_chat_alone() {
    let (s, http) = fixture(vec![("alice", 429, EXHAUSTED)]).await;
    let active = s.current_account_key();
    let image = generate(&s).await.unwrap();
    assert_eq!(
        (image.bytes.as_slice(), image.size.as_deref(), image.accounts_tried),
        (b"img".as_slice(), Some("1024x1024"), 2)
    );
    // The exhausted account is not asked again before its reset.
    assert_eq!(generate(&s).await.unwrap().accounts_tried, 1);
    assert_eq!(http.accounts(), ["alice", "bob", "bob"]);
    assert_eq!(s.current_account_key(), active);
    assert!(s
        .accounts
        .lock()
        .unwrap()
        .entries
        .iter()
        .all(|a| a.record.cooldown.is_none() && a.eligible(quota_now_ms())));
}

#[tokio::test]
async fn all_exhausted_reports_every_account_and_the_earliest_reset() {
    let (s, http) = fixture(vec![("alice", 429, EXHAUSTED), ("bob", 403, "{}")]).await;
    let Err(ProviderError::RateLimited { message, retry_after_ms: Some(wait) }) = generate(&s).await else {
        panic!("expected a quota error")
    };
    assert!(
        message.contains("account 1: no image quota until") && message.contains("account 2: HTTP 403"),
        "{message}"
    );
    assert!((7_100_000..=7_200_000).contains(&wait), "{wait}");
    assert_eq!(http.accounts().len(), 2);
}

#[tokio::test]
async fn a_rejected_prompt_is_not_repeated_on_other_accounts() {
    let (s, http) =
        fixture(vec![("alice", 400, r#"{"error":{"code":"moderation_blocked","message":"secret detail"}}"#)]).await;
    let error = generate(&s).await.unwrap_err().to_string();
    assert!(error.contains("moderation_blocked") && !error.contains("secret"), "{error}");
    assert_eq!(http.accounts(), ["alice"]);
}

#[tokio::test]
async fn paid_credits_and_manual_account_choice_are_respected() {
    let (s, http) = fixture(vec![]).await;
    {
        let accounts = s.accounts.lock().unwrap();
        let now = quota_now_ms();
        accounts.entries[0].quota.lock().unwrap().observe_usage(
            &json!({
                "credits": {"has_credits": true},
                "rate_limit": {"primary_window": {"used_percent": 100, "limit_window_seconds": 18000}},
            }),
            now,
        );
    }
    generate(&s).await.unwrap();
    assert_eq!(http.accounts(), ["bob"]);
    s.set_auto_rotate(false).await.unwrap();
    let error = generate(&s).await.unwrap_err().to_string();
    assert!(error.contains("spending credits is off") && error.contains("switching is off"), "{error}");
    assert_eq!(http.accounts().len(), 1);
}

#[tokio::test]
async fn references_go_to_the_edit_endpoint() {
    let (s, http) = fixture(vec![]).await;
    let edit = ImageRequest { references: vec!["data:image/png;base64,AA==".into()], ..request() };
    s.generate_image(&edit, &CancellationToken::new()).await.unwrap();
    generate(&s).await.unwrap();
    let sent = http.sent.lock().unwrap();
    assert!(sent[0].1.ends_with("/images/edits") && sent[1].1.ends_with("/images/generations"));
    assert_eq!(sent[0].2["images"], json!([{"image_url": "data:image/png;base64,AA=="}]));
    assert_eq!((&sent[1].2["prompt"], sent[1].2.get("images")), (&json!("a fox"), None));
}

/// Spends image quota on the real subscription. Read-only: never refreshes or rewrites a stored login.
/// IMAGE_PROBE_OUT=dir cargo test -p harness-providers --features chatgpt-experimental live_image -- --ignored --nocapture
#[tokio::test]
#[ignore = "real subscription request"]
async fn live_image_probe() {
    struct ReadOnly(Arc<dyn TokenKeyring>);
    impl TokenKeyring for ReadOnly {
        fn load(&self) -> Result<Option<TokenSet>, AuthError> {
            self.0.load()
        }
        fn store(&self, _: &TokenSet) -> Result<(), AuthError> {
            Err(AuthError::KeyringUnavailable)
        }
    }
    struct Vault;
    impl AccountVault for Vault {
        fn slot(&self, name: &str) -> Result<Arc<dyn TokenKeyring>, AuthError> {
            Ok(Arc::new(ReadOnly(OsAccountVault.slot(name)?)))
        }
        fn load_index(&self) -> Result<Option<AccountIndex>, AuthError> {
            OsAccountVault.load_index()
        }
        fn store_index(&self, _: &AccountIndex) -> Result<(), AuthError> {
            Err(AuthError::KeyringUnavailable)
        }
    }
    let out = std::path::PathBuf::from(std::env::var("IMAGE_PROBE_OUT").expect("IMAGE_PROBE_OUT"));
    // An unreachable issuer makes an expired login fail here instead of rotating the stored one.
    let s = ChatGptSession {
        storage: Arc::new(Vault),
        oauth: Arc::new(NativeOAuth::new("http://127.0.0.1:9")),
        ..Default::default()
    };
    let mut request = ImageRequest {
        prompt: "A lighthouse keeper's desk at dawn, warm painterly illustration, no text".into(),
        references: vec![],
    };
    let started = std::time::Instant::now();
    let first = s.generate_image(&request, &CancellationToken::new()).await.unwrap();
    eprintln!(
        "generate: {} bytes, size {:?}, accounts tried {}, {:?}",
        first.bytes.len(),
        first.size,
        first.accounts_tried,
        started.elapsed()
    );
    std::fs::write(out.join("probe-1.png"), &first.bytes).unwrap();
    use base64::Engine;
    request.references =
        vec![format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&first.bytes))];
    request.prompt = "Same picture, but it is night and the lamp on the desk is lit.".into();
    let started = std::time::Instant::now();
    let edit = s.generate_image(&request, &CancellationToken::new()).await.unwrap();
    eprintln!(
        "edit: {} bytes, size {:?}, accounts tried {}, {:?}",
        edit.bytes.len(),
        edit.size,
        edit.accounts_tried,
        started.elapsed()
    );
    std::fs::write(out.join("probe-2.png"), &edit.bytes).unwrap();
}
