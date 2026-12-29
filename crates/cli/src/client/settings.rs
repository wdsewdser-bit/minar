//! The settings of the server, read only: `harness settings`, `/settings` in a chat and F6 in full screen.

mod format;
mod redact;

use super::{
    clean, fields,
    rpc::Rpc,
    style::{stdout_is_terminal, terminal_width, Paint},
};
pub(super) use format::format_timestamp_ms;
use redact::{sanitize_mcp, sanitize_value};
use serde_json::{json, Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsSection {
    All,
    Features,
    Tiers,
    Decision,
    Providers,
    Mcp,
    Devices,
    Usage,
    Appearance,
}

/// Every section but `All`, in the order in which they are shown.
pub(super) const INDIVIDUAL_SECTIONS: &[SettingsSection] = &[
    SettingsSection::Features,
    SettingsSection::Tiers,
    SettingsSection::Decision,
    SettingsSection::Providers,
    SettingsSection::Mcp,
    SettingsSection::Devices,
    SettingsSection::Usage,
    SettingsSection::Appearance,
];

/// The names of the sections, for messages.
pub(super) fn section_names() -> String {
    INDIVIDUAL_SECTIONS.iter().map(|section| section.key()).collect::<Vec<_>>().join(", ")
}

impl SettingsSection {
    pub(super) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "features" => Some(Self::Features),
            "tiers" | "tier" => Some(Self::Tiers),
            "decision" => Some(Self::Decision),
            "providers" | "provider" => Some(Self::Providers),
            "mcp" => Some(Self::Mcp),
            "devices" | "device" => Some(Self::Devices),
            "usage" => Some(Self::Usage),
            "appearance" => Some(Self::Appearance),
            _ => None,
        }
    }

    pub(super) fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Features => "features",
            Self::Tiers => "tiers",
            Self::Decision => "decision",
            Self::Providers => "providers",
            Self::Mcp => "mcp",
            Self::Devices => "devices",
            Self::Usage => "usage",
            Self::Appearance => "appearance",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "All Settings",
            Self::Features => "Features & Presets",
            Self::Tiers => "Model Tiers",
            Self::Decision => "Decision API",
            Self::Providers => "Providers & Accounts",
            Self::Mcp => "MCP Servers",
            Self::Devices => "Devices",
            Self::Usage => "Usage & Quota",
            Self::Appearance => "Appearance & Language",
        }
    }
}

/// The text of the settings as standard output shows it.
pub(super) fn for_terminal(text: &str) -> String {
    if stdout_is_terminal() {
        fields::text(&fields::settings_fields(&clean(text)), Paint::stdout(), terminal_width())
    } else {
        text.to_owned()
    }
}

/// What the server said about one setting, or why it could not. None when the section was not asked for.
pub(super) type Answer = Option<Result<Value, String>>;

fn answer_json(answer: &Answer) -> Value {
    match answer {
        None => Value::Null,
        Some(Ok(value)) => value.clone(),
        Some(Err(error)) => json!({ "error": error }),
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct SettingsSnapshot {
    pub(super) features: Answer,
    tiers: Answer,
    models: Answer,
    decision: Answer,
    providers: Answer,
    chatgpt: Answer,
    claude_channel: Answer,
    cache_keepalive: Answer,
    mcp: Answer,
    devices: Answer,
    usage: Answer,
}

/// Asks for all parts of the section at once. Secrets in the answers are masked.
pub(super) async fn fetch(rpc: &Rpc, section: SettingsSection) -> SettingsSnapshot {
    use SettingsSection::{All, Decision, Devices, Features, Mcp, Providers, Tiers, Usage};
    let ask = |of: SettingsSection, method: &'static str, params: Value| async move {
        if section != All && section != of {
            return None;
        }
        let answer = rpc.call(method, params).await;
        let masked = answer.map(|value| if of == Mcp { sanitize_mcp(&value) } else { sanitize_value(&value) });
        Some(masked.map_err(|error| error.message))
    };
    let (features, tiers, models, decision, providers, chatgpt, claude_channel, cache_keepalive, mcp, devices, usage) = tokio::join!(
        ask(Features, "features.get", json!({})),
        ask(Tiers, "tier.list", json!({})),
        ask(Tiers, "model.list", json!({"include_disabled": true})),
        ask(Decision, "decision.get", json!({})),
        ask(Providers, "provider.list", json!({})),
        ask(Providers, "chatgpt.status", json!({})),
        ask(Providers, "claude.channel.get", json!({})),
        ask(Providers, "cache.keepalive.get", json!({})),
        ask(Mcp, "mcp.get", json!({})),
        ask(Devices, "device.list", json!({})),
        ask(Usage, "usage.get", json!({})),
    );
    SettingsSnapshot {
        features,
        tiers,
        models,
        decision,
        providers,
        chatgpt,
        claude_channel,
        cache_keepalive,
        mcp,
        devices,
        usage,
    }
}

impl SettingsSnapshot {
    pub(super) fn to_json(&self, section: SettingsSection) -> Value {
        match section {
            SettingsSection::All => {
                let sections = INDIVIDUAL_SECTIONS.iter().map(|&one| (one.key().to_owned(), self.to_json(one)));
                Value::Object(sections.collect::<Map<_, _>>())
            }
            SettingsSection::Features => answer_json(&self.features),
            SettingsSection::Tiers => json!({
                "tiers": answer_json(&self.tiers),
                "models": answer_json(&self.models),
            }),
            SettingsSection::Decision => answer_json(&self.decision),
            SettingsSection::Providers => json!({
                "providers": answer_json(&self.providers),
                "chatgpt": answer_json(&self.chatgpt),
                "claude_channel": answer_json(&self.claude_channel),
                "cache_keepalive": answer_json(&self.cache_keepalive),
            }),
            SettingsSection::Mcp => answer_json(&self.mcp),
            SettingsSection::Devices => answer_json(&self.devices),
            SettingsSection::Usage => answer_json(&self.usage),
            SettingsSection::Appearance => json!({
                "storage": "browser_local",
                "note": "Appearance preferences (theme, language, notifications, message timestamps) are stored locally in the Web browser."
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn all_parts_are_asked_for_at_once() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{
            handshake::server::{Request, Response},
            Message,
        };

        // The server answers nothing until all 11 questions are there: one after the other they would never end.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_hdr_async(stream, |_req: &Request, mut resp: Response| {
                resp.headers_mut().insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
                Ok(resp)
            })
            .await
            .unwrap();
            let (mut sink, mut rx) = ws.split();
            let mut batch: Vec<(Value, String)> = Vec::new();
            while let Some(Ok(Message::Text(raw))) = rx.next().await {
                let req: Value = serde_json::from_str(&raw).unwrap();
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("").to_owned();
                if method == "initialize" {
                    let reply = json!({"jsonrpc":"2.0","id":id,"result":{"protocol_version":1,"log_epoch":"ep1"}});
                    sink.send(Message::Text(reply.to_string().into())).await.unwrap();
                    continue;
                }
                batch.push((id, method));
                if batch.len() == 11 {
                    for (req_id, req_method) in batch.drain(..) {
                        let result = if req_method == "features.get" {
                            json!({"active_preset":"balanced","features":{"soft_gate":true}})
                        } else {
                            json!({"method": req_method})
                        };
                        let reply = json!({"jsonrpc":"2.0","id":req_id,"result":result});
                        sink.send(Message::Text(reply.to_string().into())).await.unwrap();
                    }
                }
            }
        });

        let rpc = Rpc::connect(&format!("http://{addr}"), "tok").await.unwrap();
        let snap = tokio::time::timeout(std::time::Duration::from_secs(30), fetch(&rpc, SettingsSection::All))
            .await
            .expect("all 11 questions are asked at once");

        for answer in [
            &snap.features,
            &snap.tiers,
            &snap.models,
            &snap.decision,
            &snap.providers,
            &snap.chatgpt,
            &snap.claude_channel,
            &snap.cache_keepalive,
            &snap.mcp,
            &snap.devices,
            &snap.usage,
        ] {
            assert!(matches!(answer, Some(Ok(_))), "{answer:?}");
        }
        drop(rpc);
        server.abort();
    }
}
