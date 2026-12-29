//! The text of finished messages. The server sends a long one in pages.

use super::{endpoint::RunEndpoint, one_line, rpc::Rpc, rpc::RpcClient, string, Error, Result};
use harness_runtime::actor::{
    RUN_FINISHED_REASON_BLOCKER_PREFIX, RUN_FINISHED_REASON_QUOTA_PAUSED, RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX,
    RUN_FINISHED_REASON_TRUNCATED,
};
use serde_json::{json, Value};

/// The text of a message whose event may have only its start.
pub(super) async fn full_message(rpc: &Rpc, sid: &str, data: &Value) -> Result<String> {
    if data["content_deferred"] != true {
        return Ok(string(data, "text"));
    }
    read_message(&rpc.client(), sid, &string(data, "message_id"), None).await
}

/// The same for a run that survives a lost connection.
pub(super) async fn full_message_of_run(
    endpoint: &RunEndpoint<'_>,
    rpc: &Rpc,
    sid: &str,
    data: &Value,
) -> Result<String> {
    if data["content_deferred"] != true {
        return Ok(string(data, "text"));
    }
    let mut pages = Pages::new(sid, &string(data, "message_id"), None);
    while pages.add(&endpoint.call(rpc, "message.content", pages.next()).await?)? {}
    Ok(pages.text)
}

/// How a turn ended, when the user should know more than that it is over.
pub(super) fn run_outcome(data: &Value) -> Option<String> {
    let reason = one_line(&string(data, "reason"));
    if let Some(question) = reason.strip_prefix(RUN_FINISHED_REASON_BLOCKER_PREFIX) {
        return Some(format!("The model needs your help: {question}"));
    }
    if let Some(why) = reason.strip_prefix(RUN_FINISHED_REASON_SAFETY_BLOCK_PREFIX) {
        return Some(format!("The model stopped for safety: {why}"));
    }
    let because = if reason.is_empty() { String::new() } else { format!(": {reason}") };
    let text = match (string(data, "status").as_str(), reason.as_str()) {
        ("succeeded" | "cancelled", RUN_FINISHED_REASON_QUOTA_PAUSED) => {
            "Paused until the quota is back. The turn goes on by itself; do not send it again.".into()
        }
        ("succeeded", RUN_FINISHED_REASON_TRUNCATED) => {
            "The answer was cut off at the output limit of the model".into()
        }
        ("cancelled", "user_steered") | ("succeeded" | "", _) => return None,
        ("cancelled" | "interrupted", _) => "Stopped".into(),
        ("partial", _) => format!("The answer is there, but a later step failed{because}"),
        ("uncertain", _) => {
            format!("It is not known how this turn ended{because}. Check the result before you send it again.")
        }
        _ => format!("The turn failed{because}"),
    };
    Some(text)
}

/// What a tool works on, from its event. Only the event of its start has it.
pub(super) fn tool_detail(data: &Value) -> Option<String> {
    ["command_summary", "rationale"].iter().map(|key| one_line(&string(data, key))).find(|text| !text.is_empty())
}

/// The whole text of a message, or another field of it.
pub(super) async fn read_message(
    client: &RpcClient,
    sid: &str,
    message_id: &str,
    field: Option<&str>,
) -> Result<String> {
    let mut pages = Pages::new(sid, message_id, field);
    while pages.add(&client.call("message.content", pages.next()).await?)? {}
    Ok(pages.text)
}

/// A message that is read page by page.
struct Pages {
    params: Value,
    offset: u64,
    text: String,
}

impl Pages {
    fn new(sid: &str, message_id: &str, field: Option<&str>) -> Self {
        let mut params = json!({"session_id": sid, "message_id": message_id, "limit": 32768});
        if let Some(field) = field {
            params["field"] = json!(field);
        }
        Self { params, offset: 0, text: String::new() }
    }

    /// What to ask for the next page.
    fn next(&self) -> Value {
        let mut params = self.params.clone();
        params["offset"] = json!(self.offset);
        params
    }

    /// Takes a page. Returns whether another one follows.
    fn add(&mut self, page: &Value) -> Result<bool> {
        self.text.push_str(page["text"].as_str().unwrap_or(""));
        match page["next_offset"].as_u64() {
            None => Ok(false),
            Some(next) if next > self.offset => {
                self.offset = next;
                Ok(true)
            }
            Some(_) => Err(Error::client("Invalid message pagination")),
        }
    }
}
