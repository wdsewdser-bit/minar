//! Web search and page reading on the ChatGPT subscription, used by h.web_search and h.web_open.
//!
//! The backend does both without a model, in one or two seconds, and only reaches public pages. Live probe (12-31): the
//! chat quota did not move, and the name of the model makes no difference.

use std::time::Duration;

use harness_types::ProviderError;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::beside_chat::{malformed, Side};
use super::ChatGptSession;
use crate::chatgpt::{native, persistent};
use crate::RequestBody;

const TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// About 16,000 characters, which is what a model reads of one program.
const MAX_OUTPUT_TOKENS: u64 = 4_000;
/// How the text of an answer begins when the backend could not do what it was asked. The status is 200 all the same.
const FAILURES: [&str; 2] = ["Internal Error ()", "Error parsing function call:"];

#[derive(Debug)]
pub struct WebAnswer {
    /// Written for a model, with marks around sources and links.
    pub text: String,
    /// The pages that a search found.
    pub results: Vec<Value>,
}

impl ChatGptSession {
    /// Runs the commands in order and returns the last answer. They share one id, so that a later one can refer to a page
    /// of an earlier one: the first page that is opened is `turn0view0`.
    pub async fn browse_web(&self, commands: &[Value], cancel: &CancellationToken) -> Result<WebAnswer, ProviderError> {
        let side = &Side {
            what: "web search",
            purpose: "search the web",
            timeout: TIMEOUT,
            max_response_bytes: MAX_RESPONSE_BYTES,
            cooldowns: &self.web_cooldowns,
        };
        let (answer, _) = self
            .on_some_account(side, cancel, |account| async move {
                let id = crate::agy_accounts::random_hex(16);
                let mut answer = Value::Null;
                for commands in commands {
                    let body = RequestBody::new(&json!({
                        "id": id,
                        "model": persistent::MODEL,
                        "commands": commands,
                        "settings": {"external_web_access": true, "allowed_callers": ["direct"]},
                        "max_output_tokens": MAX_OUTPUT_TOKENS,
                    }));
                    answer = self.post_beside_chat(side, &account, native::SEARCH_URL, &body, cancel).await?;
                    if answer["output"].as_str().is_none_or(failed) {
                        break;
                    }
                }
                let text = answer["output"].as_str().ok_or_else(|| malformed(side, "has no text"))?.to_owned();
                let results = answer["results"].as_array().cloned().unwrap_or_default();
                Ok(WebAnswer { text, results })
            })
            .await?;
        if failed(&answer.text) {
            return Err(ProviderError::Protocol { message: answer.text });
        }
        Ok(answer)
    }
}

fn failed(text: &str) -> bool {
    FAILURES.iter().any(|start| text.starts_with(start))
}
