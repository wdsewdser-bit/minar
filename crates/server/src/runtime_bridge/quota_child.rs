//! Quota wrap-up of running subagents, delivered as a real input on the child's own channel.
//!
//! The notice never travels inside a tool result: a model rightly distrusts instructions there.
//! The delivery is stored only after it happened, so a child without that record is told again on
//! the next tick. That also covers a restart or a hot switch in the middle of a delivery.
use super::*;
use harness_runtime::{InputDisposition, InputPolicy};
use harness_store::event_log::{append_in_tx, NewEvent};
use rusqlite::OptionalExtension;

#[cfg(test)]
#[path = "quota_child_tests.rs"]
mod tests;

/// The parent hears about a notice that has been waiting this long behind a running step.
const WAITING_REPORT_AFTER: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 60 });
/// The parent hears about a child that still works this long after it was told.
const OVERDUE_MS: i64 = 300_000;
/// `quota_notice.window` of a child that could not be told yet: the failure is reported once per
/// window, and the child stays in the parent's list of subagents to check after the reset.
pub(super) const MISSED: &str = "five_hour_missed";

/// How one attempt to tell a child ended.
enum Outcome {
    Told,
    /// The turn ended first. A child that goes on gets its next attempt with the next tick.
    Ended,
    Failed(String),
}

/// A running subagent whose account reached the threshold.
#[derive(Clone)]
pub(super) struct RunningChild {
    pub id: String,
    pub parent: String,
    pub provider: String,
    pub account: String,
    pub started_ms: i64,
}

/// An input for a child whose CLI reads input only at the start of a turn.
pub(in crate::runtime_bridge) struct NextTurnInput {
    pub text: String,
    /// Answered once a turn has started with the text; dropped when the child ends first.
    pub started: oneshot::Sender<()>,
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
            let attempt = deliver(&in_flight.0, &child, notice_text(window, now));
            tokio::pin!(attempt);
            let outcome = match tokio::time::timeout(WAITING_REPORT_AFTER, &mut attempt).await {
                Ok(outcome) => outcome,
                Err(_) => {
                    let waiting = Outcome::Failed("它还在执行一个较长的步骤，通知会在这一步之后送达".into());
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

fn notice_text(window: Window, now: i64) -> String {
    let Window { period, used, reset } = window;
    let minutes = reset.saturating_sub(now).saturating_add(59_999) / 60_000;
    format!("【Harness 额度自动通知】{}已用 {used:.1}%，约 {minutes} 分钟后重置。{CHILD_WRAP}", period.label())
}

/// Resolves once the child has the text as an input of its own, or cannot get it any more.
async fn deliver(registry: &ProviderRegistry, child: &RunningChild, text: String) -> Outcome {
    let next_turn =
        registry.subagent_runs.lock().expect("subagent runs").get(&child.id).and_then(|run| run.next_turn.clone());
    if let Some(next_turn) = next_turn {
        let (started, confirmed) = oneshot::channel();
        let _ = next_turn.send(NextTurnInput { text, started });
        return confirmed.await.map_or(Outcome::Ended, |()| Outcome::Told);
    }
    if registry.get_provider(&child.provider).is_some_and(|entry| harness_types::is_claude_kind(&entry.kind)) {
        let Some(bridge) = registry.claude_bridge() else { return Outcome::Failed("Claude 桥接不可用".into()) };
        return match bridge.signal_session_steer(&child.id, text).await {
            Ok(true) => Outcome::Told,
            Ok(false) => Outcome::Failed("它当前没有可以插话的回合".into()),
            Err(error) => Outcome::Failed(error.to_string()),
        };
    }
    let Some(actor) = registry.agy_mcp().session_actor(&child.id) else {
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
        // The request failed on its way, and the child's history does not contain the notice.
        Ok(InputDisposition::Uncertain) => Outcome::Failed("带着通知的请求没有得到确认".into()),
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
        Outcome::Ended => Ok(()),
    })
    .await;
    if let Err(error) = saved {
        eprintln!("could not record the quota notice of subagent {id}: {error}");
    }
}

/// Claims the one record of this kind that a quota window allows.
fn first_in_window(
    tx: &rusqlite::Transaction<'_>,
    child: &RunningChild,
    kind: &str,
    reset: i64,
    now: i64,
) -> std::result::Result<bool, harness_store::StoreError> {
    let changed = tx.execute(
        "INSERT INTO quota_notice(session_id,account,window,reset_at_ms)
         SELECT ?1,?2,?3,?4 WHERE EXISTS(SELECT 1 FROM session WHERE id=?1 AND state IN ('idle','running'))
         ON CONFLICT(session_id,account,window) DO UPDATE SET reset_at_ms=excluded.reset_at_ms
         WHERE quota_notice.reset_at_ms<=?5",
        (&child.id, &child.account, kind, reset, now),
    )?;
    Ok(changed > 0)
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
            if first_in_window(tx, &child, Period::FiveHour.id(), window.reset, now)? {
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
            if first_in_window(tx, &child, MISSED, window.reset, now)? {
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
        "told" => format!("子代理「{name}」已收到额度收尾通知，会提交或记下未完成的工作后结束。"),
        "overdue" => format!(
            "子代理「{name}」收到额度收尾通知 {} 分钟后仍在运行。它没有被强制停止，需要时可以手动停止。",
            OVERDUE_MS / 60_000
        ),
        _ => format!("子代理「{name}」还没有收到额度收尾通知：{}。会自动重试。", reason.unwrap_or("原因未知")),
    };
    let payload = json!({
        "code": "QUOTA_CHILD_NOTICE", "state": state, "provider_id": child.provider, "message": message,
        "child_id": child.id, "child_name": name, "window": window.period.id(), "used_percent": window.used,
        "reset_at_ms": window.reset, "reason": reason,
    });
    let id = event_id(state, stream, child, window.reset);
    append_in_tx(
        tx,
        &NewEvent {
            event_id: &id,
            stream_id: stream,
            kind: "provider.warning",
            at_ms: now,
            operation_id: None,
            run_id: None,
            payload: &payload,
        },
    )?;
    Ok(())
}
