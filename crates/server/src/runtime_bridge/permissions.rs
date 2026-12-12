//! In-flight tool approvals, their events, and the permission reply RPC.

use super::*;

const DEFAULT_PERMISSION_TIMEOUT: Duration = Duration::from_secs(300);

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

    pub fn with_clock(dispatcher: Dispatcher, clock: Arc<dyn harness_types::Clock>) -> Self {
        Self {
            dispatcher,
            entries: Default::default(),
            hot_resends: Default::default(),
            always_rules: Default::default(),
            background_child: None,
            clock,
        }
    }

    pub(super) fn for_background_child(&self, parent: &str, child: &str) -> Self {
        Self {
            dispatcher: self.dispatcher.clone(), entries: self.entries.clone(), hot_resends: self.hot_resends.clone(), always_rules: self.always_rules.clone(),
            clock: self.clock.clone(), background_child: Some((self.approval_session(parent).to_owned(), child.to_owned())),
        }
    }

    pub(super) fn cancel_background_child(&self, child: &str) {
        let ids: Vec<_> = self.entries.lock().expect("permissions").iter()
            .filter(|(_, entry)| entry.background_child.as_deref() == Some(child) && entry.resolved_decision.is_none())
            .map(|(id, _)| id.clone()).collect();
        for id in ids { self.resolve_cancelled(&id); }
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
        *self.always_rules.lock().expect("always_rules") = rules
            .into_iter()
            .map(|(sid, action)| (sid, canonical_permission_action(&action).to_owned()))
            .collect();
    }

    // The authoritative receipt lives in permission.resolved and command_dedupe.
    // Keep a grace window for a second device's late reply. Never prune a
    // detached caller before it consumes the approval restored at hot GO.
    fn prune_resolved(&self, entries: &mut HashMap<String, PendingPermission>, now: i64) {
        let resends = self.hot_resends.lock().expect("hot resends");
        let cutoff = now.saturating_sub(DEFAULT_PERMISSION_TIMEOUT.as_millis() as i64);
        entries.retain(|id, e| {
            e.resolved_decision.is_none()
                || e.expires_at_ms > cutoff
                || resends.get(&e.call_id) == Some(id)
        });
    }

    pub(super) fn forget_deleted_session(&self, session: &str) {
        let mut entries = self.entries.lock().expect("permissions");
        entries.retain(|_, e| e.session_id != session && e.background_child.as_deref() != Some(session));
        self.hot_resends.lock().expect("hot resends").retain(|_, id| entries.contains_key(id));
        self.always_rules.lock().expect("always_rules").retain(|(sid, _)| sid != session);
    }

    pub fn request_permission(
        &self,
        session_id: &str,
        call_id: &str,
        action: &str,
        resources: Value,
    ) -> Result<(
        String,
        oneshot::Receiver<PermissionDecisionKind>,
        tokio::time::Instant,
    )> {
        self.request_permission_details(session_id, call_id, action, resources, Value::Null)
    }

    pub fn request_permission_details(
        &self,
        session_id: &str,
        call_id: &str,
        action: &str,
        resources: Value,
        preview: Value,
    ) -> Result<(
        String,
        oneshot::Receiver<PermissionDecisionKind>,
        tokio::time::Instant,
    )> {
        let session_id = self.approval_session(session_id);
        let background_child = self.background_child.as_ref().map(|(_, child)| child.clone());
        let permission_id = format!("perm_{}", auth::random_secret()?);
        let (tx, rx) = oneshot::channel();
        let now = self.clock.now_ms();
        let expires_at_ms = now + DEFAULT_PERMISSION_TIMEOUT.as_millis() as i64;
        let deadline = harness_runtime::clock_util::now(self.clock.as_ref()) + DEFAULT_PERMISSION_TIMEOUT;
        let event_id = format!("evt_{}", auth::random_secret()?);
        let payload = json!({
            "permission_id": permission_id,
            "call_id": call_id,
            "background_child_id": background_child,
            "action": action,
            "resources": resources,
            "preview": preview,
            "rule_matches": [],
            "expires_at_ms": expires_at_ms,
        });
        let mut guard = self.entries.lock().expect("permissions");
        self.prune_resolved(&mut guard, now);
        let seq = append_internal_event(
            &self.dispatcher,
            session_id,
            "permission.requested",
            None,
            payload,
            Some(event_id),
            now,
        )?;
        guard.insert(
            permission_id.clone(),
            PendingPermission {
                call_id: call_id.to_owned(),
                session_id: session_id.to_owned(),
                background_child,
                action: action.to_owned(),
                waiter: Some(tx),
                resolved_decision: None,
                expires_at_ms,
                seq,
            },
        );
        Ok((permission_id, rx, deadline))
    }

    pub(super) async fn wait_until_deadline(&self, deadline: tokio::time::Instant) {
        harness_runtime::clock_util::sleep_until(self.clock.as_ref(), deadline).await;
    }

    /// The HTTP handler has stopped polling its tool future. Only the ordinary top-level
    /// file gate has performed no observable action beyond tool.state and permission.requested.
    pub(super) fn hot_wait_ref(&self, session: &str, call: &CallId) -> Option<Value> {
        self.entries
            .lock()
            .expect("permissions")
            .iter()
            .find_map(|(id, e)| {
                (e.session_id == session
                    && e.call_id == call.as_str()
                    && e.background_child.is_none()
                    && matches!(e.action.as_str(), "write" | "edit")
                    && e.resolved_decision.is_none()
                    && e.waiter.is_some())
                .then(|| {
                    json!({
                        "kind":"file_approval", "id":id, "action":e.action,
                        "expires_at_ms":e.expires_at_ms,"seq":e.seq
                    })
                })
            })
    }

    pub(super) fn restore_hot_wait(
        &self,
        session: &str,
        call: &CallId,
        v: &Value,
    ) -> std::result::Result<(), String> {
        let action = v["action"].as_str().ok_or("missing approval action")?;
        if v["kind"] != "file_approval" || !matches!(action, "write" | "edit") {
            return Err("unsupported approval continuation".into());
        }
        let id = v["id"].as_str().ok_or("missing permission id")?;
        let expires = v["expires_at_ms"]
            .as_i64()
            .ok_or("missing permission deadline")?;
        let seq = v["seq"].as_u64().ok_or("missing permission event")?;
        let mut guard = self.entries.lock().expect("permissions");
        let entry = guard
            .entry(id.to_owned())
            .or_insert_with(|| PendingPermission {
                session_id: session.into(),
                call_id: call.as_str().into(),
                action: action.into(),
                expires_at_ms: expires,
                seq,
                background_child: None,
                resolved_decision: None,
                waiter: None,
            });
        if entry.session_id != session || entry.call_id != call.as_str() || entry.action != action {
            return Err("approval continuation identity mismatch".into());
        }
        entry.waiter.take(); // old handler already relinquished its future (rollback)
        self.hot_resends
            .lock()
            .expect("hot resends")
            .insert(call.as_str().into(), id.into());
        Ok(())
    }

    pub(super) fn take_hot_wait(
        &self,
        session: &str,
        call: &CallId,
        action: &str,
    ) -> Option<(
        String,
        oneshot::Receiver<PermissionDecisionKind>,
        tokio::time::Instant,
    )> {
        if !matches!(action, "write" | "edit") {
            return None;
        }
        // Same order as restore/prune: no gap between unpinning and reading.
        let mut guard = self.entries.lock().expect("permissions");
        let id = self
            .hot_resends
            .lock()
            .expect("hot resends")
            .remove(call.as_str())?;
        let e = guard.get_mut(&id)?;
        debug_assert_eq!(e.session_id, session);
        debug_assert_eq!(e.action, action);
        let (tx, rx) = oneshot::channel();
        if let Some(decision) = e.resolved_decision.as_ref() {
            let _ = tx.send(decision.clone());
        } else {
            e.waiter = Some(tx);
        }
        let remaining = e.expires_at_ms.saturating_sub(self.clock.now_ms()).max(0) as u64;
        Some((
            id,
            rx,
            harness_runtime::clock_util::now(self.clock.as_ref())
                + Duration::from_millis(remaining),
        ))
    }

    fn record_resolution(
        &self,
        id: &str,
        entry: &mut PendingPermission,
        decision: PermissionDecisionKind,
        reason: &str,
        by: Option<&str>,
    ) -> Result<u64> {
        let mut payload = json!({"permission_id":id,"decision":decision.as_str(),"reason":reason});
        if let Some(device) = by {
            payload["by_device_id"] = json!(device);
        }
        // A failed append must leave the waiter, the rule, and the applied status untouched.
        let seq = append_internal_event(
            &self.dispatcher,
            &entry.session_id,
            "permission.resolved",
            None,
            payload,
            None,
            self.clock.now_ms(),
        )?;
        entry.seq = seq;
        entry.resolved_decision = Some(decision.clone());
        if decision == PermissionDecisionKind::Always {
            self.always_rules
                .lock()
                .expect("always_rules")
                .insert((entry.session_id.clone(), canonical_permission_action(&entry.action).to_owned()));
        }
        if let Some(tx) = entry.waiter.take() {
            if reason == "user_reply" {
                let _ = tx.send(decision);
            }
        }
        Ok(seq)
    }

    fn reject_unresolved(&self, id: &str, reason: &str) {
        let mut guard = self.entries.lock().expect("permissions");
        let Some(entry) = guard.get_mut(id) else {
            return;
        };
        if entry.resolved_decision.is_some() {
            return;
        }
        if let Err(e) =
            self.record_resolution(id, entry, PermissionDecisionKind::Reject, reason, None)
        {
            record_runtime_error(
                &self.dispatcher,
                &entry.session_id,
                None,
                &format!("permission.{reason}"),
                &e.to_string(),
            );
        }
    }
    pub fn resolve_timeout(&self, id: &str) {
        self.reject_unresolved(id, "timeout")
    }
    pub fn resolve_cancelled(&self, id: &str) {
        self.reject_unresolved(id, "cancelled")
    }

    pub fn reply(
        &self,
        device: &Device,
        permission_id: &str,
        mut decision: PermissionDecisionKind,
    ) -> Result<Value> {
        let mut guard = self.entries.lock().expect("permissions");
        let entry = guard.get_mut(permission_id).ok_or_else(Error::not_found)?;
        if let Some(prev) = &entry.resolved_decision {
            return Ok(
                json!({"status":"already_resolved","decision":prev.as_str(),"seq":entry.seq.to_string()}),
            );
        }
        let expired = self.clock.now_ms() >= entry.expires_at_ms;
        if expired {
            decision = PermissionDecisionKind::Reject;
        }
        let seq = self.record_resolution(
            permission_id,
            entry,
            decision.clone(),
            if expired { "timeout" } else { "user_reply" },
            if expired {
                None
            } else {
                Some(device.id.as_str())
            },
        )?;
        Ok(
            json!({"status":if expired {"already_resolved"} else {"applied"}, "decision":decision.as_str(),"seq":seq.to_string()}),
        )
    }
}

impl RuntimeService {
    pub fn permission_reply(&self, device: &Device, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "permission.reply", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }

        let permission_id = params
            .get("permission_id")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?;
        let decision_s = params
            .get("decision")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?;
        let decision = match decision_s {
            "once" => PermissionDecisionKind::Once,
            "always" => {
                device.require(harness_types::DeviceScope::Manage)?;
                PermissionDecisionKind::Always
            }
            "reject" => PermissionDecisionKind::Reject,
            _ => return Err(Error::invalid()),
        };
        // Restricted rules are not implemented: never silently broaden their scope.
        if params.get("rule").is_some_and(|r| !r.is_null()) {
            return Err(Error::rpc(
                -32007,
                "CAPABILITY_UNSUPPORTED: restricted permission rules",
            ));
        }
        let acceptance = self.permissions.reply(device, permission_id, decision)?;
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        let out = self.store.write_with(move |tx, _| {
            if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                return Ok(prev);
            }
            let gseq: u64 = tx.query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                [],
                |r| r.get(0),
            )?;
            insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
            Ok(acceptance)
        })?;
        Ok(out)
    }
}

#[cfg(test)]
mod hot_tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::Fixture;

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hot_approval_write_is_not_awakened_when_decision_append_fails() {
        let f = Fixture::new();
        let sid = f.create();
        let manager = &f.service.permissions;
        let (id, mut rx, _) = manager
            .request_permission(&sid, "synthetic-call", "write", json!(["fixture"]))
            .unwrap();
        f.service.store.write_with(|tx,_| {
            tx.execute_batch("CREATE TRIGGER fail_approval BEFORE INSERT ON event WHEN NEW.type='permission.resolved' BEGIN SELECT RAISE(ABORT,'synthetic failure'); END")?;
            Ok(())
        }).unwrap();
        assert!(manager
            .reply(&f.admin, &id, PermissionDecisionKind::Always)
            .is_err());
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(!manager.has_always_rule(&sid, "write"));
        assert!(f.events(&sid, "permission.resolved").is_empty());
        f.service
            .store
            .write_with(|tx, _| {
                tx.execute_batch("DROP TRIGGER fail_approval")?;
                Ok(())
            })
            .unwrap();
        manager
            .reply(&f.admin, &id, PermissionDecisionKind::Always)
            .unwrap();
        assert_eq!(rx.await.unwrap(), PermissionDecisionKind::Always);
        assert_eq!(f.events(&sid, "permission.resolved").len(), 1);
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hot_approval_same_id_deadline_and_no_second_request_on_resend() {
        let clock = Arc::new(harness_types::ManualClock::new(auth::now_ms()));
        let f = Fixture::with_clock(clock.clone());
        let sid = f.create();
        let old = PermissionManager::with_clock(f.service.dispatcher.clone(), clock.clone());
        let call = CallId::new("mcp_synthetic");
        let (id, rx, deadline) = old
            .request_permission(&sid, call.as_str(), "write", json!(["fixture"]))
            .unwrap();
        let wait = old.hot_wait_ref(&sid, &call).unwrap();
        drop(rx);
        clock.advance_ms(42_000);
        let next = PermissionManager::with_clock(f.service.dispatcher.clone(), clock.clone());
        next.restore_hot_wait(&sid, &call, &wait).unwrap();
        // Original UI approval can arrive immediately after GO, before the adapter resends.
        next.reply(&f.admin, &id, PermissionDecisionKind::Once)
            .unwrap();
        let (restored, rx, new_deadline) = next.take_hot_wait(&sid, &call, "write").unwrap();
        assert_eq!(id, restored);
        assert_eq!(new_deadline, deadline);
        assert_eq!(rx.await.unwrap(), PermissionDecisionKind::Once);
        assert!(next.take_hot_wait(&sid, &call, "write").is_none());
        assert_eq!(f.events(&sid, "permission.requested").len(), 1);
        assert_eq!(f.events(&sid, "permission.resolved").len(), 1);
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn always_rule_for_run_code_name_covers_direct_tool() {
        let f = Fixture::new();
        let sid = f.create();
        let manager = PermissionManager::new(f.service.dispatcher.clone());
        let (id, _rx, _) = manager
            .request_permission(&sid, "rc-call", "h.write", json!(["a.txt"]))
            .unwrap();
        manager.reply(&f.admin, &id, PermissionDecisionKind::Always).unwrap();
        assert!(manager.has_always_rule(&sid, "write"));
        assert!(manager.has_always_rule(&sid, "h.write"));
        assert!(!manager.has_always_rule(&sid, "edit"));

        let restored = PermissionManager::new(f.service.dispatcher.clone());
        restored.restore_hot_always_rules(BTreeSet::from([(sid.clone(), "h.edit".to_owned())]));
        assert!(restored.has_always_rule(&sid, "edit"));
        assert!(restored.has_always_rule(&sid, "h.edit"));
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prune_old_receipts_but_not_unresolved_or_detached_approvals() {
        let clock = Arc::new(harness_types::ManualClock::new(auth::now_ms()));
        let f = Fixture::with_clock(clock.clone());
        let sid = f.create();
        let manager = PermissionManager::with_clock(f.service.dispatcher.clone(), clock.clone());
        let request = |call: &str| manager.request_permission(&sid, call, "write", json!([])).unwrap();
        let (old, _old_rx, _) = request("old");
        manager.reply(&f.admin, &old, PermissionDecisionKind::Always).unwrap();
        let (pending, mut pending_rx, _) = request("pending");
        let call = CallId::new("detached");
        let (detached, rx, _) = request(call.as_str());
        drop(rx);
        let wait = manager.hot_wait_ref(&sid, &call).unwrap();
        manager.restore_hot_wait(&sid, &call, &wait).unwrap();
        manager.reply(&f.admin, &detached, PermissionDecisionKind::Once).unwrap();
        assert_eq!(manager.reply(&f.admin, &old, PermissionDecisionKind::Reject).unwrap()["status"], "already_resolved");
        clock.advance_ms(601_000);
        let (_new, _rx, _) = request("more");
        assert!(!manager.entries.lock().unwrap().contains_key(&old));
        assert!(manager.entries.lock().unwrap().contains_key(&pending));
        assert!(matches!(pending_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        assert!(manager.has_always_rule(&sid, "write"));
        assert_eq!(manager.take_hot_wait(&sid, &call, "write").unwrap().1.await.unwrap(), PermissionDecisionKind::Once);
        assert_eq!(f.events(&sid, "permission.resolved").len(), 2);
        manager.forget_deleted_session(&sid);
        assert!(!manager.has_always_rule(&sid, "write"));
        assert!(manager.entries.lock().unwrap().is_empty());
    }
}
