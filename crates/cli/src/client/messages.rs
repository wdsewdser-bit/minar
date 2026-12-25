//! The text of finished messages. The server sends a long one in pages.

use super::{endpoint::RunEndpoint, rpc, rpc::Rpc, string, Error, Result};
use serde_json::{json, Value};

pub(super) async fn full_message(rpc: &Rpc, sid: &str, data: &Value) -> Result<String> {
    read_full_message(rpc, sid, data, None).await
}

#[cfg(test)]
pub(super) async fn full_reasoning(rpc: &Rpc, sid: &str, data: &Value) -> Result<String> {
    read_message_field(rpc, sid, data, None, Some("reasoning")).await
}

pub(super) async fn read_message_field_with_client(
    client: &rpc::RpcClient,
    sid: &str,
    message_id: &str,
    field: Option<&str>,
) -> Result<String> {
    let mut text = String::new();
    let mut offset = 0;
    loop {
        let mut params = json!({"session_id":sid,"message_id":message_id,"offset":offset,"limit":32768});
        if let Some(field) = field {
            params["field"] = json!(field);
        }
        let page = client.call("message.content", params).await?;
        text.push_str(&string(&page, "text"));
        match page["next_offset"].as_u64() {
            Some(next) if next > offset => offset = next,
            None => return Ok(text),
            _ => return Err(Error::client("Invalid message pagination")),
        }
    }
}

pub(super) async fn read_full_message(
    rpc: &Rpc,
    sid: &str,
    data: &Value,
    endpoint: Option<&RunEndpoint<'_>>,
) -> Result<String> {
    if data["content_deferred"] != true {
        return Ok(string(data, "text"));
    }
    read_message_field(rpc, sid, data, endpoint, None).await
}

async fn read_message_field(
    rpc: &Rpc,
    sid: &str,
    data: &Value,
    endpoint: Option<&RunEndpoint<'_>>,
    field: Option<&str>,
) -> Result<String> {
    let mut text = String::new();
    let mut offset = 0;
    loop {
        let mut params = json!({"session_id":sid,"message_id":data["message_id"],"offset":offset,"limit":32768});
        if let Some(field) = field {
            params["field"] = json!(field);
        }
        let page = match endpoint {
            Some(endpoint) => endpoint.call(rpc, "message.content", params).await?,
            None => rpc.call("message.content", params).await?,
        };
        text.push_str(&string(&page, "text"));
        match page["next_offset"].as_u64() {
            Some(next) if next > offset => offset = next,
            None => return Ok(text),
            _ => return Err(Error::client("Invalid message pagination")),
        }
    }
}
