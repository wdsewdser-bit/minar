//! In-flight tool approvals, their events, and the permission reply RPC.

use super::*;

mod policy;
mod preview;
mod rules;
#[cfg(test)]
pub(super) mod tests;

pub(super) use policy::{denied, ApprovalPolicy, Gate};
pub(super) use preview::tool_permission_preview;
pub(super) use rules::approval_resources;
pub use rules::RuleScope;
use rules::{suggested_rule, ApprovalItems};

const DEFAULT_PERMISSION_TIMEOUT: Duration = Duration::from_secs(300);

/// The kind of a wait for an approval in the handoff to the next process. The name is older than the approvals of other
/// tools than `write` and `edit`.
const APPROVAL_WAIT: &str = "file_approval";

/// An approval that waits for the user: its id, the answer, and when it expires.
pub(super) type OpenApproval = (String, oneshot::Receiver<PermissionDecisionKind>, tokio::time::Instant);

/// An approval that was open when a hot switch moved its call to this process, with the action it is for.
pub(super) type MovedApproval = (String, OpenApproval);

/// One approval. What it asks for never changes; how it was answered is in `state`.
///
/// Lock order: `answering`, then the map of all approvals, then `state`.
pub(super) struct PendingPermission {
    pub(super) call_id: String,
    pub(super) session_id: String,
    pub(super) background_child: Option<String>,
    pub(super) action: String,
    pub(super) expires_at_ms: i64,
    /// The call has done nothing but ask, so the next process can run it again from the start.
    movable: bool,
    /// Held while the request or an answer to it is being stored, so that a second answer waits for the first.
    /// Other approvals, and whoever only looks at the state, do not wait for that commit.
    answering: Mutex<()>,
    /// Held for a moment only, never during a commit.
    state: Mutex<PermissionState>,
}

#[derive(Default)]
pub(super) struct PermissionState {
    /// The last event about this approval; 0 until the request itself is stored.
    pub(super) seq: u64,
    pub(super) decision: Option<PermissionDecisionKind>,
    pub(super) waiter: Option<oneshot::Sender<PermissionDecisionKind>>,
}

impl PendingPermission {
    pub(super) fn new(
        session_id: &str,
        call_id: &str,
        action: &str,
        background_child: Option<String>,
        expires_at_ms: i64,
        movable: bool,
        state: PermissionState,
    ) -> Arc<Self> {
        Arc::new(Self {
            call_id: call_id.to_owned(),
            session_id: session_id.to_owned(),
            background_child,
            action: action.to_owned(),
            expires_at_ms,
            movable,
            answering: Mutex::default(),
            state: Mutex::new(state),
        })
    }

    fn answering(&self) -> std::sync::MutexGuard<'_, ()> {
        self.answering.lock().expect("permission answer")
    }

    pub(super) fn state(&self) -> std::sync::MutexGuard<'_, PermissionState> {
        self.state.lock().expect("permission state")
    }

    /// Reads the state once nothing about this approval is being stored any more.
    pub(super) fn settled<T>(&self, read: impl FnOnce(&PermissionState) -> T) -> T {
        let _answering = self.answering();
        read(&self.state())
    }

    /// Whether an answer can still reach the call. No waiter at all means that the call is moving to another process.
    pub(super) fn awaits_answer(&self) -> bool {
        let state = self.state();
        state.seq > 0 && state.decision.is_none() && state.waiter.as_ref().is_none_or(|waiter| !waiter.is_closed())
    }
}

impl PermissionDecisionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Always => "always",
            Self::Reject => "reject",
        }
    }
}

impl PermissionManager {
    pub fn new(dispatcher: Dispatcher) -> Self {
        Self::with_clock(dispatcher, Arc::new(harness_types::SystemClock))
    }

    pub(super) fn dispatcher(&self) -> &Dispatcher {
        &self.dispatcher
    }

    pub fn with_clock(dispatcher: Dispatcher, clock: Arc<dyn harness_types::Clock>) -> Self {
        Self {
            dispatcher,
            entries: Default::default(),
            hot_resends: Default::default(),
            always_rules: Default::default(),
            scoped_rules: Default::default(),
            store: None,
            background_child: None,
            clock,
        }
    }

    /// Attaches the database and loads the persisted "always allow" rules.
    pub(super) fn with_store(mut self, store: Store) -> Self {
        let rows = store.read_with(|c| {
            let mut q =
                c.prepare("SELECT session_id, action, directory, command_prefix FROM permission_always_rule")?;
            let rows = q
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        });
        match rows {
            Ok(rows) => {
                for (sid, action, dir, prefix) in rows {
                    if dir.is_empty() && prefix.is_empty() {
                        self.always_rules.lock().expect("always_rules").insert((sid, action));
                    } else {
                        self.scoped_rules.lock().expect("scoped_rules").insert((sid, action, dir, prefix));
                    }
                }
            }
            Err(error) => eprintln!("could not load persisted always-allow rules: {error}"),
        }
        self.store = Some(store);
        self
    }

    /// Whether a persisted or in-memory always rule covers this call. A scoped rule needs
    /// `resources` (the approval resources: paths or one command) to match.
    pub(super) fn always_allows(&self, session_id: &str, names: &[&str], resources: &Value) -> bool {
        if names.iter().any(|name| self.has_always_rule(session_id, name)) {
            return true;
        }
        let sid = self.approval_session(session_id);
        let canonical: Vec<&str> = names.iter().map(|n| canonical_permission_action(n)).collect();
        // Matching a directory rule reads the disk, so it works on copies and not under the lock.
        let rules: Vec<(String, String)> = self
            .scoped_rules
            .lock()
            .expect("scoped_rules")
            .iter()
            .filter(|(rule_sid, action, ..)| rule_sid == sid && canonical.contains(&action.as_str()))
            .map(|(_, _, dir, prefix)| (dir.clone(), prefix.clone()))
            .collect();
        let items = resources.as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let items = ApprovalItems::new(items);
        rules.iter().any(|(dir, prefix)| items.covered_by(dir, prefix))
    }

    pub(super) fn entry(&self, id: &str) -> Option<Arc<PendingPermission>> {
        self.entries.lock().expect("permissions").get(id).cloned()
    }

    /// One wait for a permission decision: reply, timeout, or cancellation (of `cancel` or `extra`).
    /// Err(false) means `cancel` fired, Err(true) means `extra` did; the request is already resolved as cancelled.
    pub(super) async fn await_decision(
        &self,
        id: &str,
        rx: oneshot::Receiver<PermissionDecisionKind>,
        deadline: tokio::time::Instant,
        cancel: &CancellationToken,
        extra: Option<&CancellationToken>,
    ) -> std::result::Result<PermissionDecisionKind, bool> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => { self.reject_off_worker(id, "cancelled").await; Err(false) }
            _ = async { match extra { Some(token) => token.cancelled().await, None => std::future::pending().await } } => {
                self.reject_off_worker(id, "cancelled").await;
                Err(true)
            }
            res = rx => Ok(res.unwrap_or(PermissionDecisionKind::Reject)),
            _ = self.wait_until_deadline(deadline) => Ok(self.reject_off_worker(id, "timeout").await),
        }
    }

    /// Storing the end of an approval waits for the disk; the async worker must not. Returns the decision that counts:
    /// an answer that was being stored when the time ran out stands.
    async fn reject_off_worker(&self, id: &str, reason: &'static str) -> PermissionDecisionKind {
        let (manager, id) = (self.clone(), id.to_owned());
        let decision = crate::blocking(move || Ok(manager.reject_unresolved(&id, reason))).await;
        decision.unwrap_or(PermissionDecisionKind::Reject)
    }

    pub(super) fn for_background_child(&self, parent: &str, child: &str) -> Self {
        Self {
            dispatcher: self.dispatcher.clone(),
            entries: self.entries.clone(),
            hot_resends: self.hot_resends.clone(),
            always_rules: self.always_rules.clone(),
            scoped_rules: self.scoped_rules.clone(),
            store: self.store.clone(),
            clock: self.clock.clone(),
            background_child: Some((self.approval_session(parent).to_owned(), child.to_owned())),
        }
    }

    pub(super) fn cancel_background_child(&self, child: &str) {
        self.cancel_where(|entry| entry.background_child.as_deref() == Some(child));
    }

    /// Ends the approvals of the running turn. Background children go on without it.
    pub(super) fn cancel_turn(&self, session: &str) {
        self.cancel_where(|entry| entry.session_id == session && entry.background_child.is_none());
    }

    fn cancel_where(&self, concerned: impl Fn(&PendingPermission) -> bool) {
        let entries = self.entries.lock().expect("permissions");
        let ids: Vec<_> = entries
            .iter()
            .filter(|(_, entry)| concerned(entry) && entry.state().decision.is_none())
            .map(|(id, _)| id.clone())
            .collect();
        drop(entries);
        for id in ids {
            self.resolve_cancelled(&id);
        }
    }

    /// Recovery stores the end of these approvals itself; only the memory has to follow.
    pub(super) fn reject_recovered(&self, session: Option<&str>) {
        for entry in self.entries.lock().expect("permissions").values() {
            if session.is_none_or(|sid| sid == entry.session_id && entry.background_child.is_none()) {
                let mut state = entry.state();
                if state.decision.is_none() {
                    state.decision = Some(PermissionDecisionKind::Reject);
                    state.waiter.take();
                }
            }
        }
    }

    fn approval_session<'a>(&'a self, session_id: &'a str) -> &'a str {
        self.background_child.as_ref().map_or(session_id, |(parent, _)| parent)
    }

    // “始终允许”按规范动作名记取：h.write 与 write 是同一动作 / Always rules use the canonical action, so h.write and write are one action.
    pub fn has_always_rule(&self, session_id: &str, action: &str) -> bool {
        self.always_rules
            .lock()
            .expect("always_rules")
            .contains(&(self.approval_session(session_id).to_owned(), canonical_permission_action(action).to_owned()))
    }

    pub(super) fn hot_always_rules(&self) -> BTreeSet<(String, String)> {
        self.always_rules.lock().expect("always_rules").clone()
    }

    pub(super) fn restore_hot_always_rules(&self, rules: BTreeSet<(String, String)>) {
        self.always_rules
            .lock()
            .expect("always_rules")
            .extend(rules.into_iter().map(|(sid, action)| (sid, canonical_permission_action(&action).to_owned())));
    }

    pub(super) fn hot_scoped_rules(&self) -> BTreeSet<(String, String, String, String)> {
        self.scoped_rules.lock().expect("scoped_rules").clone()
    }

    pub(super) fn restore_hot_scoped_rules(&self, rules: BTreeSet<(String, String, String, String)>) {
        self.scoped_rules.lock().expect("scoped_rules").extend(
            rules
                .into_iter()
                .map(|(sid, action, dir, prefix)| (sid, canonical_permission_action(&action).to_owned(), dir, prefix)),
        );
    }

    /// Every new request tidies up, so that the map stays bounded and every request in the history gets an end.
    ///
    /// A settled approval stays for a while, because a second device may still answer it; its lasting receipt is
    /// permission.resolved (and command_dedupe). One whose call was dropped while it waited ends when its time is up.
    /// A call that is moving to another process keeps its approval until it is sent again.
    fn sweep(&self, now: i64) {
        let settled_before = now.saturating_sub(DEFAULT_PERMISSION_TIMEOUT.as_millis() as i64);
        let mut abandoned = Vec::new();
        {
            let mut entries = self.entries.lock().expect("permissions");
            let resends = self.hot_resends.lock().expect("hot resends");
            entries.retain(|id, entry| {
                if entry.expires_at_ms > now || resends.get(&entry.call_id) == Some(id) {
                    return true;
                }
                let state = entry.state();
                if state.decision.is_none() && state.waiter.as_ref().is_some_and(|waiter| waiter.is_closed()) {
                    abandoned.push(id.clone());
                }
                state.decision.is_none() || entry.expires_at_ms > settled_before
            });
        }
        for id in abandoned {
            self.reject_unresolved(&id, "timeout");
        }
    }

    pub(super) fn forget_deleted_session(&self, session: &str) {
        let mut entries = self.entries.lock().expect("permissions");
        entries.retain(|_, e| e.session_id != session && e.background_child.as_deref() != Some(session));
        self.hot_resends.lock().expect("hot resends").retain(|_, id| entries.contains_key(id));
        self.always_rules.lock().expect("always_rules").retain(|(sid, _)| sid != session);
        self.scoped_rules.lock().expect("scoped_rules").retain(|(sid, ..)| sid != session);
        if let Some(store) = &self.store {
            let sid = session.to_owned();
            if let Err(error) = store.write_with(move |tx, _| {
                tx.execute("DELETE FROM permission_always_rule WHERE session_id=?1", [&sid])?;
                Ok(())
            }) {
                eprintln!("could not delete persisted always-allow rules of {session}: {error}");
            }
        }
    }

    #[cfg(test)]
    pub fn request_permission(
        &self,
        session_id: &str,
        call_id: &str,
        action: &str,
        resources: Value,
    ) -> Result<OpenApproval> {
        self.request(session_id, call_id, action, resources, Value::Null, true)
    }

    /// Opens an approval from async code: storing the request waits for the disk. `movable` says that the call has done
    /// nothing but ask, so that a hot switch can move it together with its approval.
    pub(super) async fn open_request(
        &self,
        session_id: &str,
        call_id: &str,
        action: &str,
        resources: Value,
        preview: Value,
        movable: bool,
    ) -> Result<OpenApproval> {
        let (manager, action) = (self.clone(), action.to_owned());
        let (session_id, call_id) = (session_id.to_owned(), call_id.to_owned());
        crate::blocking(move || manager.request(&session_id, &call_id, &action, resources, preview, movable)).await
    }

    pub fn request_permission_details(
        &self,
        session_id: &str,
        call_id: &str,
        action: &str,
        resources: Value,
        preview: Value,
    ) -> Result<OpenApproval> {
        self.request(session_id, call_id, action, resources, preview, false)
    }

    fn request(
        &self,
        session_id: &str,
        call_id: &str,
        action: &str,
        resources: Value,
        preview: Value,
        movable: bool,
    ) -> Result<OpenApproval> {
        let session_id = self.approval_session(session_id);
        let background_child = self.background_child.as_ref().map(|(_, child)| child.clone());
        let permission_id = format!("perm_{}", auth::random_secret()?);
        let (tx, rx) = oneshot::channel();
        let now = self.clock.now_ms();
        self.sweep(now);
        let expires_at_ms = now + DEFAULT_PERMISSION_TIMEOUT.as_millis() as i64;
        let deadline = harness_runtime::clock_util::now(self.clock.as_ref()) + DEFAULT_PERMISSION_TIMEOUT;
        let event_id = format!("evt_{}", auth::random_secret()?);
        let payload = json!({
            "permission_id": permission_id,
            "call_id": call_id,
            "background_child_id": background_child,
            "action": action,
            "suggested_rule": suggested_rule(action, &resources),
            "resources": resources,
            "preview": preview,
            "rule_matches": [],
            "expires_at_ms": expires_at_ms,
        });
        let state = PermissionState { waiter: Some(tx), ..Default::default() };
        let entry =
            PendingPermission::new(session_id, call_id, action, background_child, expires_at_ms, movable, state);
        // Whoever finds the entry now, for example a turn that is being cancelled, waits until the request is stored.
        let _answering = entry.answering();
        self.entries.lock().expect("permissions").insert(permission_id.clone(), entry.clone());
        let stored = append_internal_event(
            &self.dispatcher,
            session_id,
            "permission.requested",
            None,
            payload,
            Some(event_id),
            now,
        );
        match stored {
            Ok(seq) => entry.state().seq = seq,
            Err(error) => {
                entry.state().decision = Some(PermissionDecisionKind::Reject);
                self.entries.lock().expect("permissions").remove(&permission_id);
                return Err(error);
            }
        }
        Ok((permission_id, rx, deadline))
    }

    pub(super) async fn wait_until_deadline(&self, deadline: tokio::time::Instant) {
        harness_runtime::clock_util::sleep_until(self.clock.as_ref(), deadline).await;
    }

    /// The approval that a call waits for, if the call can go on in the next process. Its HTTP handler has stopped
    /// polling the call by now.
    pub(super) fn hot_wait_ref(&self, session: &str, call: &CallId) -> Option<Value> {
        let waits: Vec<_> = {
            let entries = self.entries.lock().expect("permissions");
            let of_call = entries.iter().filter(|(_, e)| {
                e.movable && e.session_id == session && e.call_id == call.as_str() && e.background_child.is_none()
            });
            of_call.map(|(id, e)| (id.clone(), e.clone())).collect()
        };
        waits.into_iter().find_map(|(id, e)| {
            let seq = e.settled(|state| (state.decision.is_none() && state.waiter.is_some()).then_some(state.seq))?;
            Some(json!({
                "kind":APPROVAL_WAIT, "id":id, "action":e.action, "expires_at_ms":e.expires_at_ms, "seq":seq
            }))
        })
    }

    pub(super) fn restore_hot_wait(&self, session: &str, call: &CallId, v: &Value) -> std::result::Result<(), String> {
        if v["kind"] != APPROVAL_WAIT {
            return Err("unsupported approval continuation".into());
        }
        let action = v["action"].as_str().ok_or("missing approval action")?;
        let id = v["id"].as_str().ok_or("missing permission id")?;
        let expires = v["expires_at_ms"].as_i64().ok_or("missing permission deadline")?;
        let seq = v["seq"].as_u64().ok_or("missing permission event")?;
        let state = PermissionState { seq, ..Default::default() };
        let restored = PendingPermission::new(session, call.as_str(), action, None, expires, true, state);
        let entry = self.entries.lock().expect("permissions").entry(id.to_owned()).or_insert(restored).clone();
        if entry.session_id != session || entry.call_id != call.as_str() || entry.action != action {
            return Err("approval continuation identity mismatch".into());
        }
        entry.state().waiter.take(); // old handler already relinquished its future (rollback)
        let mut entries = self.entries.lock().expect("permissions");
        entries.entry(id.to_owned()).or_insert(entry); // may have been pruned until it was pinned here
        self.hot_resends.lock().expect("hot resends").insert(call.as_str().into(), id.into());
        Ok(())
    }

    /// The approval that came here together with this call. The call has to wait for its answer instead of asking again.
    pub(super) fn take_hot_wait(&self, session: &str, call: &CallId) -> Option<MovedApproval> {
        // Same order as restore/prune: no gap between unpinning and reading.
        let (id, e) = {
            let entries = self.entries.lock().expect("permissions");
            let id = self.hot_resends.lock().expect("hot resends").remove(call.as_str())?;
            let entry = entries.get(&id)?.clone();
            (id, entry)
        };
        debug_assert_eq!(e.session_id, session);
        let (tx, rx) = oneshot::channel();
        let mut state = e.state();
        if let Some(decision) = &state.decision {
            let _ = tx.send(decision.clone());
        } else {
            state.waiter = Some(tx);
        }
        drop(state);
        let remaining = e.expires_at_ms.saturating_sub(self.clock.now_ms()).max(0) as u64;
        let deadline = harness_runtime::clock_util::now(self.clock.as_ref()) + Duration::from_millis(remaining);
        Some((e.action.clone(), (id, rx, deadline)))
    }

    /// The caller holds `entry.answering`.
    fn record_resolution(
        &self,
        id: &str,
        entry: &PendingPermission,
        decision: PermissionDecisionKind,
        reason: &str,
        by: Option<&str>,
        scope: Option<&RuleScope>,
    ) -> Result<u64> {
        let (seq, _) = self.record_resolution_inner(id, entry, decision, reason, by, scope, None)?;
        Ok(seq)
    }

    fn record_resolution_inner(
        &self,
        id: &str,
        entry: &PendingPermission,
        decision: PermissionDecisionKind,
        reason: &str,
        by: Option<&str>,
        scope: Option<&RuleScope>,
        cmd: Option<IdempotentCommand>,
    ) -> Result<(u64, Option<Value>)> {
        let mut payload = json!({"permission_id":id,"decision":decision.as_str(),"reason":reason});
        if let Some(device) = by {
            payload["by_device_id"] = json!(device);
        }
        let sid = entry.session_id.clone();
        let now = self.clock.now_ms();
        let evt_id = format!("evt_{}", auth::random_secret()?);
        let payload_str = serde_json::to_string(&payload)?;
        let action = canonical_permission_action(&entry.action).to_owned();
        let (dir, prefix) =
            scope.map_or((String::new(), String::new()), |s| (s.directory.clone(), s.command_prefix.clone()));
        let is_always = decision == PermissionDecisionKind::Always;
        let persist_rule = is_always && self.store.is_some();
        let status_label = if reason == "timeout" { "already_resolved" } else { "applied" };
        let decision_str = decision.as_str().to_owned();
        let action_for_tx = action.clone();
        let dir_for_tx = dir.clone();
        let prefix_for_tx = prefix.clone();

        // Single atomic transaction: dedupe check + permission.resolved event + always rule + dedupe insert.
        // A failed append leaves the waiter, in-memory rules, and command_dedupe untouched.
        let (seq, replayed_or_acceptance): (u64, Option<Value>) = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    if let Some(ref c) = cmd {
                        if let Some(prev) = query_dedupe_in_tx(tx, c)? {
                            return Ok((0u64, Some(prev)));
                        }
                    }
                    let current_seq: i64 = tx.query_row(
                        "SELECT last_seq FROM stream WHERE id = ?1",
                        [&sid],
                        |r| r.get(0),
                    )?;
                    let next_seq = current_seq + 1;
                    tx.execute(
                        "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                        (next_seq, &sid),
                    )?;
                    tx.execute(
                        "INSERT INTO event (
                            event_id, stream_id, seq, type, event_version, at_ms,
                            operation_id, run_id, payload_json
                         ) VALUES (?1, ?2, ?3, 'permission.resolved', 1, ?4, NULL, NULL, ?5)",
                        (&evt_id, &sid, next_seq, now, &payload_str),
                    )?;
                    let gseq = tx.last_insert_rowid() as u64;
                    if persist_rule {
                        tx.execute(
                            "INSERT OR IGNORE INTO permission_always_rule(session_id, action, directory, command_prefix, created_at_ms) VALUES (?1,?2,?3,?4,?5)",
                            (&sid, &action_for_tx, &dir_for_tx, &prefix_for_tx, now),
                        )?;
                    }
                    let acceptance = if let Some(ref c) = cmd {
                        let acc = json!({"status": status_label, "decision": decision_str, "seq": next_seq.to_string()});
                        let acc_str = serde_json::to_string(&acc)?;
                        insert_dedupe_in_tx(tx, c, gseq, &acc_str)?;
                        Some(acc)
                    } else {
                        None
                    };
                    Ok((next_seq as u64, acceptance))
                })
                .map_err(Error::from)
        })?;
        // If replayed via command_dedupe, do not mutate in-memory permission state a second time.
        if seq == 0 {
            return Ok((entry.state().seq, replayed_or_acceptance));
        }
        let waiter = {
            let mut state = entry.state();
            state.seq = seq;
            state.decision = Some(decision.clone());
            state.waiter.take()
        };
        if is_always {
            if dir.is_empty() && prefix.is_empty() {
                self.always_rules.lock().expect("always_rules").insert((entry.session_id.clone(), action));
            } else {
                self.scoped_rules.lock().expect("scoped_rules").insert((entry.session_id.clone(), action, dir, prefix));
            }
        }
        if let Some(tx) = waiter {
            if reason == "user_reply" {
                let _ = tx.send(decision);
            }
        }
        Ok((seq, replayed_or_acceptance))
    }

    /// Ends an approval nobody answered. Returns the decision that counts: an answer that was stored first stands.
    fn reject_unresolved(&self, id: &str, reason: &str) -> PermissionDecisionKind {
        let Some(entry) = self.entry(id) else {
            return PermissionDecisionKind::Reject;
        };
        let _answering = entry.answering();
        let answered = entry.state().decision.clone();
        if let Some(decision) = answered {
            return decision;
        }
        if let Err(e) = self.record_resolution(id, &entry, PermissionDecisionKind::Reject, reason, None, None) {
            record_runtime_error(
                &self.dispatcher,
                &entry.session_id,
                None,
                &format!("permission.{reason}"),
                &e.to_string(),
            );
        }
        PermissionDecisionKind::Reject
    }

    pub fn resolve_cancelled(&self, id: &str) {
        self.reject_unresolved(id, "cancelled");
    }

    #[cfg(test)]
    pub fn reply(&self, device: &Device, permission_id: &str, decision: PermissionDecisionKind) -> Result<Value> {
        self.reply_scoped(device, permission_id, decision, None)
    }

    #[cfg(test)]
    pub fn reply_scoped(
        &self,
        device: &Device,
        permission_id: &str,
        decision: PermissionDecisionKind,
        scope: Option<&RuleScope>,
    ) -> Result<Value> {
        self.reply_scoped_recorded(device, permission_id, decision, scope, None)
    }

    pub(super) fn reply_scoped_recorded(
        &self,
        device: &Device,
        permission_id: &str,
        mut decision: PermissionDecisionKind,
        scope: Option<&RuleScope>,
        cmd: Option<IdempotentCommand>,
    ) -> Result<Value> {
        let entry = self.entry(permission_id).ok_or_else(Error::not_found)?;
        let _answering = entry.answering();
        let answered = {
            let state = entry.state();
            state
                .decision
                .as_ref()
                .map(|prev| json!({"status":"already_resolved","decision":prev.as_str(),"seq":state.seq.to_string()}))
        };
        if let Some(acceptance) = answered {
            if let (Some(store), Some(cmd)) = (&self.store, cmd) {
                let acceptance_str = serde_json::to_string(&acceptance)?;
                return Ok(store.write_with(move |tx, _| {
                    if let Some(prev) = query_dedupe_in_tx(tx, &cmd)? {
                        return Ok(prev);
                    }
                    let gseq: u64 = tx.query_row(
                        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                        [],
                        |r| r.get(0),
                    )?;
                    insert_dedupe_in_tx(tx, &cmd, gseq, &acceptance_str)?;
                    Ok(acceptance)
                })?);
            }
            return Ok(acceptance);
        }
        let expired = self.clock.now_ms() >= entry.expires_at_ms;
        if expired {
            decision = PermissionDecisionKind::Reject;
        }
        let (seq, acc) = self.record_resolution_inner(
            permission_id,
            &entry,
            decision.clone(),
            if expired { "timeout" } else { "user_reply" },
            if expired { None } else { Some(device.id.as_str()) },
            scope,
            cmd,
        )?;
        Ok(acc.unwrap_or_else(|| {
            json!({"status":if expired {"already_resolved"} else {"applied"}, "decision":decision.as_str(),"seq":seq.to_string()})
        }))
    }
}

impl RuntimeService {
    pub fn permission_reply(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "permission.reply", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }

        let permission_id = params.get("permission_id").and_then(Value::as_str).ok_or_else(Error::invalid)?;
        let decision_s = params.get("decision").and_then(Value::as_str).ok_or_else(Error::invalid)?;
        let decision = match decision_s {
            "once" => PermissionDecisionKind::Once,
            "always" => {
                device.require(harness_types::DeviceScope::Manage)?;
                PermissionDecisionKind::Always
            }
            "reject" => PermissionDecisionKind::Reject,
            _ => return Err(Error::invalid()),
        };
        // A restricted rule (directory or command prefix) applies only with "always"; anything
        // malformed is rejected rather than silently widened to an unrestricted rule.
        let scope = match params.get("rule").filter(|r| !r.is_null()) {
            None => None,
            Some(rule) => {
                if decision != PermissionDecisionKind::Always {
                    return Err(Error::invalid());
                }
                Some(RuleScope::parse(rule)?)
            }
        };
        self.permissions.reply_scoped_recorded(device, permission_id, decision, scope.as_ref(), Some(cmd))
    }
}
