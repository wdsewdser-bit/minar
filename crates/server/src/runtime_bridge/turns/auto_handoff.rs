//! After a turn: whether the session goes on in a new window by itself.

use super::*;

/// Tell clients that wait for a continuation (the CLI) that none was scheduled.
/// Only runs that wrote a ledger entry can be continued, so only they get the event.
fn note_handoff_skipped(
    store: &Store,
    dispatcher: &Dispatcher,
    sid: &str,
    run: &str,
    source: &str,
    message: Option<&str>,
) {
    let had_ledger =
        store
            .read_with(|c| {
                Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND run_id=?2 AND type='context.bridge_ledger')",
        [sid, run], |r| r.get::<_, bool>(0))?)
            })
            .unwrap_or(false);
    if had_ledger {
        let mut payload = json!({"source":source});
        if let Some(message) = message {
            payload["message"] = json!(message);
        }
        observe_event(dispatcher, sid, "context.bridge_auto_handoff_skipped", Some(run), payload, None, auth::now_ms());
    }
}

/// User turns and explicit continuations share the same cancellable delay and
/// delivery guards. Other background notifications never start a handoff chain.
pub(in crate::runtime_bridge) async fn consider_auto_handoff(
    registry: &ProviderRegistry,
    store: &Store,
    dispatcher: &Dispatcher,
    update_gate: &tokio::sync::Mutex<()>,
    rewinding: &Mutex<std::collections::HashSet<String>>,
    sid: &str,
    run: &str,
    input: &str,
    outcome: &harness_runtime::TurnOutcome,
) {
    use crate::bridge_mcp::window::AUTO_WAKE_DELAY;
    let Some(window) = registry.bridge_mcp.idle_window(sid) else {
        return note_handoff_skipped(store, dispatcher, sid, run, "context", None);
    };
    let wake = match window.plan_auto_handoff(run, input, outcome.status, &outcome.assistant_text).await {
        Ok(Some(wake)) => wake,
        Ok(None) => {
            let message = if outcome.status == RunStatus::Succeeded {
                window.skipped_continuation(&outcome.assistant_text).await
            } else {
                None
            };
            note_handoff_skipped(store, dispatcher, sid, run, window.source(), message);
            return;
        }
        Err(error) => {
            eprintln!("automatic handoff check for {sid}: {error}");
            note_handoff_skipped(store, dispatcher, sid, run, window.source(), None);
            return;
        }
    };
    tokio::time::sleep(AUTO_WAKE_DELAY).await;
    // Serialize against user input acceptance and rewinds. Check again at delivery.
    let _gate = update_gate.lock().await;
    let queued = !rewinding.lock().expect("rewinding").contains(sid)
        && registry.bridge_mcp.idle_window(sid).is_some_and(|w| Arc::ptr_eq(&w, &window))
        && wake.enqueue(store, sid).unwrap_or_else(|error| {
            eprintln!("automatic handoff enqueue for {sid}: {error}");
            false
        });
    if queued {
        registry.bridge_mcp.wake_jobs(sid);
    } else {
        observe_event(
            dispatcher,
            sid,
            "context.bridge_auto_handoff_cancelled",
            Some(run),
            json!({"source":window.source()}),
            None,
            auth::now_ms(),
        );
    }
}
