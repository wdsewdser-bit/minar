//! Quota wrap-up of running subagents, delivered as a real input on the child's own channel.
//!
//! The delivery is stored only after it happened, so a child without that record is told again on
//! the next tick. That also covers a restart or a hot switch in the middle of a delivery.
use super::*;
use crate::runtime_bridge::subagent::message::{deliver, Outcome};
use rusqlite::OptionalExtension;

#[cfg(test)]
pub(in crate::runtime_bridge) mod tests;

/// The parent hears about a notice that has been waiting this long behind a running step.
pub(in crate::runtime_bridge) const WAITING_REPORT_AFTER: Duration = Duration::from_secs(60);
/// The parent hears about a child that still works this long after it was told.
const OVERDUE_MS: i64 = 300_000;
/// `quota_notice.window` of a child that could not be told yet: the failure is reported once per
/// window, and the child stays in the parent's list of subagents to check after the reset.
pub(super) const MISSED: &str = "five_hour_missed";

/// A running subagent whose account reached the threshold.
#[derive(Clone)]
pub(super) struct RunningChild {
    pub id: String,
    pub parent: String,
    pub provider: String,
    pub account: QuotaAccount,
    pub started_ms: i64,
}

/// One delivery at a time per child. The mark goes away with the task, however it ends.
struct InFlight(Arc<ProviderRegistry>, String);

impl InFlight {
    fn claim(registry: &Arc<ProviderRegistry>, child: &str) -> Option<Self> {
        let mut children = registry.cache_keepalive.child_notices.lock().expect("child notices");
        children.insert(child.to_owned()).then(|| Self(Arc::clone(registry), child.to_owned()))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.cache_keepalive.child_notices.lock().expect("child notices").remove(&self.1);
    }
}

impl RuntimeService {
    /// Tells a running child to wrap up: once per window, retried on every tick until it arrives.
    pub(super) fn wrap_child(&self, child: RunningChild, window: Window, now: i64) -> Result<()> {
        let Some(in_flight) = InFlight::claim(&self.registry, &child.id) else { return Ok(()) };
        // Read after the claim: a delivery that ended a moment ago has stored its result by now.
        if let Some(reset) = self.store.read_with(|c| told_reset(c, &child, now))? {
            return report_overdue(&self.store, &self.dispatcher, &child, Window { reset, ..window }, now);
        }
        let dispatcher = self.dispatcher.clone();
        tokio::spawn(async move {
            let attempt = deliver(&in_flight.0, &child.id, &child.provider, quota_text(window, now, CHILD_WRAP));
            tokio::pin!(attempt);
            let outcome = match tokio::time::timeout(WAITING_REPORT_AFTER, &mut attempt).await {
                Ok(outcome) => outcome,
                Err(_) => {
                    let waiting = Outcome::Failed("it is in a long step; the notice follows after that step".into());
                    record(&dispatcher, &child, window, waiting).await;
                    attempt.await
                }
            };
            let running = in_flight.0.subagent_runs.lock().expect("subagent runs").contains_key(&child.id);
            if running || matches!(outcome, Outcome::Told) {
                record(&dispatcher, &child, window, outcome).await;
            }
        });
        Ok(())
    }
}

/// The reset stored with the delivery to this child, while that window lasts.
///
/// The `quota_notice` row alone does not prove a delivery: a lead also gets one when it hears that a
/// member's account ran low.
fn told_reset(
    c: &rusqlite::Connection,
    child: &RunningChild,
    now: i64,
) -> std::result::Result<Option<i64>, harness_store::StoreError> {
    let reset = c
        .query_row(
            "SELECT reset_at_ms FROM quota_notice WHERE session_id=?1 AND account=?2 AND window=?3 AND reset_at_ms>?4",
            (&child.id, &child.account, Period::FiveHour.id(), now),
            |r| r.get(0),
        )
        .optional()?;
    let Some(reset) = reset else { return Ok(None) };
    Ok(event_at(c, &event_id("told", &child.id, child, reset))?.map(|_| reset))
}

fn event_at(c: &rusqlite::Connection, id: &str) -> rusqlite::Result<Option<i64>> {
    c.query_row("SELECT at_ms FROM event WHERE event_id=?1", [id], |r| r.get(0)).optional()
}

async fn record(dispatcher: &Dispatcher, child: &RunningChild, window: Window, outcome: Outcome) {
    let (dispatcher, child) = (dispatcher.clone(), child.clone());
    let id = child.id.clone();
    let saved = crate::blocking(move || match outcome {
        Outcome::Told => record_told(&dispatcher, child, window, auth::now_ms()),
        Outcome::Failed(reason) => record_missed(&dispatcher, child, window, auth::now_ms(), reason),
        // A child that goes on gets its next attempt with the next tick.
        Outcome::Ended => Ok(()),
    })
    .await;
    if let Err(error) = saved {
        eprintln!("could not record the quota notice of subagent {id}: {error}");
    }
}

fn record_told(dispatcher: &Dispatcher, child: RunningChild, window: Window, now: i64) -> Result<()> {
    dispatcher.commit(|store| {
        Ok(store.write_with(move |tx, _| {
            if told_reset(tx, &child, now)?.is_some() {
                return Ok(());
            }
            tx.execute(
                "DELETE FROM quota_notice WHERE session_id=?1 AND account=?2 AND window IN (?3,?4)",
                (&child.id, &child.account, Period::FiveHour.id(), MISSED),
            )?;
            if claim_notice(tx, &child.id, &child.account, Period::FiveHour.id(), window.reset, now)? {
                for stream in [&child.id, &child.parent] {
                    append(tx, stream, &child, window, now, "told", None)?;
                }
            }
            Ok(())
        })?)
    })
}

fn record_missed(dispatcher: &Dispatcher, child: RunningChild, window: Window, now: i64, reason: String) -> Result<()> {
    dispatcher.commit(|store| {
        Ok(store.write_with(move |tx, _| {
            if claim_notice(tx, &child.id, &child.account, MISSED, window.reset, now)? {
                for stream in [&child.id, &child.parent] {
                    append(tx, stream, &child, window, now, "not_reached", Some(&reason))?;
                }
            }
            Ok(())
        })?)
    })
}

/// `window.reset` is the one stored with the delivery: live readings of it move by seconds.
fn report_overdue(
    store: &Store,
    dispatcher: &Dispatcher,
    child: &RunningChild,
    window: Window,
    now: i64,
) -> Result<()> {
    let told = event_id("told", &child.id, child, window.reset);
    let overdue = event_id("overdue", &child.parent, child, window.reset);
    let due = store.read_with(|c| {
        // A child resumed on purpose in the same window has not ignored anything.
        Ok(event_at(c, &told)?.is_some_and(|at| at >= child.started_ms && now.saturating_sub(at) >= OVERDUE_MS)
            && event_at(c, &overdue)?.is_none())
    })?;
    if !due {
        return Ok(());
    }
    let child = child.clone();
    dispatcher.commit(|store| {
        Ok(store.write_with(move |tx, _| append(tx, &child.parent, &child, window, now, "overdue", None))?)
    })
}

fn event_id(state: &str, stream: &str, child: &RunningChild, reset: i64) -> String {
    let key = json!([stream, child.id, child.account, reset]).to_string();
    format!("evt_quota_child_{state}:{}", blake3::hash(key.as_bytes()).to_hex())
}

fn append(
    tx: &rusqlite::Transaction<'_>,
    stream: &str,
    child: &RunningChild,
    window: Window,
    now: i64,
    state: &str,
    reason: Option<&str>,
) -> std::result::Result<(), harness_store::StoreError> {
    let name: String = tx.query_row(
        "SELECT COALESCE(json_extract(settings_json,'$.subagent_name'),id) FROM session WHERE id=?1",
        [&child.id],
        |r| r.get(0),
    )?;
    let message = match state {
        "told" => format!("Subagent {name} got the quota notice; it saves or notes down its open work and then ends."),
        "overdue" => format!(
            "Subagent {name} is still running {} minutes after the quota notice. It was not stopped by force; you can stop it.",
            OVERDUE_MS / 60_000
        ),
        _ => format!("Subagent {name} has not got the quota notice yet: {}. It is tried again by itself.", reason.unwrap_or("reason unknown")),
    };
    let mut payload = warning_payload("QUOTA_CHILD_NOTICE", &child.provider, &child.account, window, &message);
    payload["state"] = json!(state);
    payload["child_id"] = json!(child.id);
    payload["child_name"] = json!(name);
    payload["reason"] = json!(reason);
    append_warning(tx, stream, &event_id(state, stream, child, window.reset), now, &payload)
}
