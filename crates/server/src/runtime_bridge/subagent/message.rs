//! Hands a text to a running child as an input of its own.
//!
//! It never travels inside a tool result: a model rightly distrusts instructions there.

use super::*;
use harness_runtime::{InputDisposition, InputPolicy};

/// How one attempt to reach a child ended.
pub(in crate::runtime_bridge) enum Outcome {
    Told,
    /// The turn ended first.
    Ended,
    Failed(String),
}

/// An input for a child whose CLI reads input only at the start of a turn.
pub(in crate::runtime_bridge) struct NextTurnInput {
    pub text: String,
    /// Answered once a turn has started with the text; dropped when the child ends first.
    pub started: oneshot::Sender<()>,
}

/// Resolves once the child has the text as an input of its own, or cannot get it any more.
pub(in crate::runtime_bridge) async fn deliver(
    registry: &ProviderRegistry,
    child: &str,
    provider: &str,
    text: String,
) -> Outcome {
    let next_turn =
        registry.subagent_runs.lock().expect("subagent runs").get(child).and_then(|run| run.next_turn.clone());
    if let Some(next_turn) = next_turn {
        let (started, confirmed) = oneshot::channel();
        let _ = next_turn.send(NextTurnInput { text, started });
        return confirmed.await.map_or(Outcome::Ended, |()| Outcome::Told);
    }
    if registry.get_provider(provider).is_some_and(|entry| harness_types::is_claude_kind(&entry.kind)) {
        let Some(bridge) = registry.claude_bridge() else { return Outcome::Failed("Claude 桥接不可用".into()) };
        return match bridge.signal_session_steer(child, text).await {
            Ok(true) => Outcome::Told,
            Ok(false) => Outcome::Failed("它当前没有可以插话的回合".into()),
            Err(error) => Outcome::Failed(error.to_string()),
        };
    }
    let Some(actor) = registry.bridge_mcp().session_actor(child) else {
        return Outcome::Failed("它当前没有可以插话的回合".into());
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
        Ok(InputDisposition::Uncertain) => Outcome::Failed("带着这条消息的请求没有得到确认".into()),
    }
}
