//! A message between a session and one of its children, and its way into a running child.
//!
//! A child gets it as an input of its own, never inside a tool result: a model rightly distrusts instructions there.

use super::*;
use harness_runtime::{InputDisposition, InputPolicy};

/// One message between a session and one of its children.
pub(super) struct Message {
    pub id: String,
    /// The tool call that sends it.
    pub call: String,
    pub parent: String,
    /// The run of the parent it belongs to. A revert of that run takes back the notice about the message.
    pub origin_run: Option<String>,
    pub child: String,
    pub name: String,
    pub text: String,
}

impl Message {
    pub fn new_id() -> String {
        let unique = auth::random_secret().unwrap_or_else(|_| auth::now_ms().to_string());
        format!("msg-{unique}")
    }

    /// Shows the message in both sessions, with what became of it.
    pub fn record(&self, dispatcher: &Dispatcher, direction: &str, state: &str, reason: Option<&str>) {
        let event = json!({
            "message_id": self.id,
            "call_id": self.call,
            "child_id": self.child,
            "child_name": self.name,
            "direction": direction,
            "text": self.text,
            "state": state,
            "reason": reason,
        });
        for session in [&self.parent, &self.child] {
            observe_event(dispatcher, session, "subagent.message", None, event.clone(), None, auth::now_ms());
        }
    }

    /// Tells the parent about the message in a turn of its own.
    pub fn notify_parent(
        &self,
        store: &Store,
        registry: &ProviderRegistry,
        status: &str,
        summary: String,
    ) -> std::result::Result<(), harness_store::StoreError> {
        let payload = json!({
            "version": 1,
            "job_id": self.id,
            "job_kind": "subagent_message",
            "status": status,
            "origin_run_id": self.origin_run,
            "summary": summary,
            "name": self.name,
            "child_id": self.child,
            "output": self.text,
        });
        let (id, kind) = (format!("notif-{}", self.id), harness_store::job_notifications::SUBAGENT_MESSAGE_KIND);
        store.enqueue_job_notification(&id, &self.parent, kind, &payload.to_string(), auth::now_ms())?;
        registry.bridge_mcp().wake_jobs(&self.parent);
        Ok(())
    }
}

/// Goes under the report of a child whose last answer had begun when these texts arrived.
pub(in crate::runtime_bridge) fn unread_note(texts: &[String]) -> String {
    // The other texts are notices of the server. They mean nothing to a child that has ended.
    let sent: Vec<_> = texts.iter().filter_map(|text| text.strip_prefix(control::FROM_PARENT)).map(str::trim).collect();
    if sent.is_empty() {
        return String::new();
    }
    let hint = "it ended before it read what you sent last. Resume it with that if it still matters.";
    format!("\n\n[subagent_message: {hint}]\n{}", sent.join("\n\n"))
}

/// How one attempt to reach a child ended.
pub(in crate::runtime_bridge) enum Outcome {
    Told,
    /// The turn ended first.
    Ended,
    Failed(String),
}

/// Resolves once the child has the text as an input of its own, or cannot get it any more.
pub(in crate::runtime_bridge) async fn deliver(
    registry: &ProviderRegistry,
    child: &str,
    provider: &str,
    text: String,
) -> Outcome {
    // Only the bridge of the SDK takes a message into a running turn. Elsewhere the next step has it.
    if registry.channel(provider, None) == Some(harness_types::ChannelKind::ClaudeSdk) {
        let Some(bridge) = registry.claude_bridge() else {
            return Outcome::Failed("the Claude bridge is not available".into());
        };
        return match bridge.signal_session_steer(child, text).await {
            Ok(true) => Outcome::Told,
            Ok(false) => Outcome::Failed("it has no turn that takes a message now".into()),
            Err(error) => Outcome::Failed(error.to_string()),
        };
    }
    let Some(actor) = registry.bridge_mcp().session_actor(child) else {
        return Outcome::Failed("it has no turn that takes a message now".into());
    };
    let admitted = actor.admit_turn(TurnRequest::new(text), InputPolicy::Queue).await;
    // Waiting can take as long as a tool call; it must not keep a finished child's actor alive.
    drop(actor);
    let (disposition, _prepare, _reply) = match admitted {
        Ok(channels) => channels,
        Err(error) => return Outcome::Failed(error.to_string()),
    };
    match disposition.await {
        Ok(InputDisposition::Injected) => Outcome::Told,
        // Dropping the prepare channel withdraws the input: a finished child gets no extra run.
        Ok(InputDisposition::Prepare) | Err(_) => Outcome::Ended,
        // The request failed on its way, and the child's history does not contain the text.
        Ok(InputDisposition::Uncertain) => Outcome::Failed("the request with this message was not confirmed".into()),
    }
}
