//! Web search on the signed-in accounts.

use super::images::Once;
use super::*;
use crate::{HttpRequestSpec, HttpSseResponse, HttpStatusFailure, HttpTransport, HttpTransportError};

/// Alice has no quota. Bob answers with the texts in turn.
struct Web {
    sent: Mutex<Vec<(String, Value)>>,
    texts: Mutex<Vec<&'static str>>,
}
impl HttpTransport for Web {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        _: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
        let id = req.headers.iter().find(|(k, _)| k == "chatgpt-account-id").unwrap().1.clone();
        let answer = if id == "alice" {
            let body = r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":7200}}"#.into();
            Err(HttpTransportError::Status(HttpStatusFailure { status: 429, retry_after_ms: None, body }))
        } else {
            let text = self.texts.lock().unwrap().remove(0);
            let body = json!({"encrypted_output": "x", "output": text, "results": [{"title": text}]}).to_string();
            Ok(HttpSseResponse { status: 200, stream: Box::pin(Once(Some(body.into()))) })
        };
        self.sent.lock().unwrap().push((id, req.body.json()));
        Box::pin(async move { answer })
    }
}

async fn fixture(texts: &[&'static str]) -> (ChatGptSession, Arc<Web>) {
    let http = Arc::new(Web { sent: Default::default(), texts: Mutex::new(texts.to_vec()) });
    let session = ChatGptSession {
        storage: Arc::new(MemoryVault::default()),
        transport: Some(http.clone()),
        ..Default::default()
    };
    session.install(tokens("alice"), true).await.unwrap();
    session.install(tokens("bob"), true).await.unwrap();
    (session, http)
}

#[tokio::test]
async fn commands_share_one_id_on_the_next_account_with_quota() {
    let (session, http) = fixture(&["page", "linked page", "third"]).await;
    let commands = [json!({"open": 1}), json!({"click": 2})];
    let answer = session.browse_web(&commands, &CancellationToken::new()).await.unwrap();
    assert_eq!((answer.text.as_str(), &answer.results[0]["title"]), ("linked page", &json!("linked page")));
    session.browse_web(&commands[..1], &CancellationToken::new()).await.unwrap();
    let sent = http.sent.lock().unwrap();
    let accounts: Vec<_> = sent.iter().map(|(account, _)| account.as_str()).collect();
    assert_eq!(accounts, ["alice", "bob", "bob", "bob"], "an exhausted account is not asked again before its reset");
    assert_eq!((&sent[1].1["commands"], &sent[2].1["commands"]), (&commands[0], &commands[1]));
    assert_eq!(sent[1].1["id"], sent[2].1["id"]);
    assert_ne!(sent[2].1["id"], sent[3].1["id"]);
}

#[tokio::test]
async fn a_page_that_cannot_be_opened_is_an_error_and_ends_the_commands() {
    let (session, http) = fixture(&["Internal Error ()\nnot accessible", "never"]).await;
    let commands = [json!({"open": 1}), json!({"click": 2})];
    let error = session.browse_web(&commands, &CancellationToken::new()).await.unwrap_err().to_string();
    assert!(error.contains("not accessible"), "{error}");
    assert_eq!(http.sent.lock().unwrap().len(), 2, "one for each account");
}
