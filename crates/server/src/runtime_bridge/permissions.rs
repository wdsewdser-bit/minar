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
            always_rules: Default::default(),
            background_child: None,
            clock,
        }
    }

    pub(super) fn for_background_child(&self, parent: &str, child: &str) -> Self {
        Self {
            dispatcher: self.dispatcher.clone(), entries: self.entries.clone(), always_rules: self.always_rules.clone(),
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

    pub fn has_always_rule(&self, session_id: &str, action: &str) -> bool {
        self.always_rules
            .lock()
            .expect("always_rules")
            .contains(&(self.approval_session(session_id).to_owned(), action.to_owned()))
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

    pub fn resolve_timeout(&self, permission_id: &str) {
        let session_id = {
            let mut guard = self.entries.lock().expect("permissions");
            let Some(entry) = guard.get_mut(permission_id) else {
                return;
            };
            if entry.resolved_decision.is_some() {
                return;
            }
            entry.resolved_decision = Some(PermissionDecisionKind::Reject);
            entry.waiter.take();
            entry.session_id.clone()
        };
        let now = self.clock.now_ms();
        let payload = json!({
            "permission_id": permission_id,
            "decision": "reject",
            "reason": "timeout",
        });
        let result = append_internal_event(
            &self.dispatcher,
            &session_id,
            "permission.resolved",
            None,
            payload,
            None,
            now,
        );
        if let Err(e) = result {
            record_runtime_error(
                &self.dispatcher,
                &session_id,
                None,
                "permission.timeout",
                &e.to_string(),
            );
        }
    }

    pub fn resolve_cancelled(&self, permission_id: &str) {
        let session_id = {
            let mut guard = self.entries.lock().expect("permissions");
            let Some(entry) = guard.get_mut(permission_id) else {
                return;
            };
            if entry.resolved_decision.is_some() {
                return;
            }
            entry.resolved_decision = Some(PermissionDecisionKind::Reject);
            entry.waiter.take();
            entry.session_id.clone()
        };
        let now = self.clock.now_ms();
        let payload = json!({
            "permission_id": permission_id,
            "decision": "reject",
            "reason": "cancelled",
        });
        let result = append_internal_event(
            &self.dispatcher,
            &session_id,
            "permission.resolved",
            None,
            payload,
            None,
            now,
        );
        if let Err(e) = result {
            record_runtime_error(
                &self.dispatcher,
                &session_id,
                None,
                "permission.cancelled",
                &e.to_string(),
            );
        }
    }

    pub fn reply(
        &self,
        device: &Device,
        permission_id: &str,
        decision: PermissionDecisionKind,
    ) -> Result<Value> {
        let (session_id, action, waiter) = {
            let mut guard = self.entries.lock().expect("permissions");
            let entry = guard.get_mut(permission_id).ok_or_else(Error::not_found)?;
            if let Some(prev) = &entry.resolved_decision {
                return Ok(json!({
                    "status": "already_resolved",
                    "decision": prev.as_str(),
                    "seq": entry.seq.to_string(),
                }));
            }
            if self.clock.now_ms() >= entry.expires_at_ms {
                drop(guard);
                self.resolve_timeout(permission_id);
                return self.reply(device, permission_id, PermissionDecisionKind::Reject);
            }
            entry.resolved_decision = Some(decision.clone());
            (
                entry.session_id.clone(),
                entry.action.clone(),
                entry.waiter.take(),
            )
        };
        if decision == PermissionDecisionKind::Always {
            self.always_rules
                .lock()
                .expect("always_rules")
                .insert((session_id.clone(), action));
        }
        if let Some(tx) = waiter {
            let _ = tx.send(decision.clone());
        }
        let now = self.clock.now_ms();
        let event_id = format!("evt_{}", auth::random_secret()?);
        let payload = json!({
            "permission_id": permission_id,
            "decision": decision.as_str(),
            "by_device_id": device.id,
            "reason": "user_reply",
        });
        let seq = append_internal_event(
            &self.dispatcher,
            &session_id,
            "permission.resolved",
            None,
            payload,
            Some(event_id),
            now,
        )?;
        {
            let mut guard = self.entries.lock().expect("permissions");
            if let Some(entry) = guard.get_mut(permission_id) {
                entry.seq = seq;
            }
        }
        Ok(json!({
            "status": "applied",
            "decision": decision.as_str(),
            "seq": seq.to_string(),
        }))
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
