//! Read-only, cross-session mobile approval snapshot. Never forwards tool payloads.
use super::*;

const MAX_SESSIONS: usize = 40;

#[derive(serde::Serialize)]
struct Waiting {
    count: usize,
    next_expires_at_ms: i64,
}

impl RuntimeService {
    pub fn permission_inbox(&self, device: &Device) -> Result<Value> {
        device.require(harness_types::DeviceScope::Read)?;
        device.require(harness_types::DeviceScope::Approve)?;
        let now = self.permissions.clock.now_ms();
        let mut groups: BTreeMap<String, Waiting> = BTreeMap::new();
        {
            // This live broker is authoritative: an old request event or a stale
            // client's materialized timeline cannot make a closed gate actionable.
            let all = self.permissions.entries.lock().expect("permissions");
            for entry in all.values().filter(|entry| {
                entry.resolved_decision.is_none()
                    && entry.expires_at_ms > now
                    && entry
                        .waiter
                        .as_ref()
                        .is_none_or(|waiter| !waiter.is_closed())
            }) {
                let group = groups.entry(entry.session_id.clone()).or_insert(Waiting {
                    count: 0,
                    next_expires_at_ms: entry.expires_at_ms,
                });
                group.count += 1;
                group.next_expires_at_ms = group.next_expires_at_ms.min(entry.expires_at_ms);
            }
        }
        if groups.is_empty() {
            return Ok(json!({"items": [], "as_of_ms": now, "truncated": false}));
        }
        let pending = serde_json::to_string(&groups)?;
        let mut items = self.store.read_with(move |c| {
            let mut stmt = c.prepare_cached(
                "SELECT s.id, s.title,
                    CAST(json_extract(p.value,'$.count') AS INTEGER),
                    CAST(json_extract(p.value,'$.next_expires_at_ms') AS INTEGER) AS expiry
                 FROM json_each(?1) p CROSS JOIN session s
                 WHERE s.id=p.key AND s.parent_session_id IS NULL AND s.state NOT IN ('deleted','archived')
                 ORDER BY expiry, s.id LIMIT ?2",
            )?;
            let rows = stmt.query_map((pending, MAX_SESSIONS + 1), |r| {
                Ok(json!({
                    "session_id": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?.chars().take(160).collect::<String>(),
                    "pending_count": r.get::<_, usize>(2)?,
                    "next_expires_at_ms": r.get::<_, i64>(3)?,
                }))
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })?;
        let truncated = items.len() > MAX_SESSIONS;
        items.truncate(MAX_SESSIONS);
        Ok(json!({"items": items, "as_of_ms": now, "truncated": truncated}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::{Fixture, command};
    use harness_types::DeviceScope::{Approve, Read};

    fn session(f: &Fixture, label: &str) -> String {
        f.service
            .session_create(
                &f.admin,
                command(label, json!({"workspace_id":"isolated", "title":label})),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shows_only_still_actionable_root_sessions_without_approval_details() {
        let clock = Arc::new(harness_types::ManualClock::new(auth::now_ms()));
        let f = Fixture::with_clock(clock.clone());
        let first = session(&f, "First");
        let second = session(&f, "Second");
        let detached = session(&f, "Not in inbox");
        f.service
            .store
            .write_with({
                let (child, parent) = (detached.clone(), first.clone());
                move |tx, _| {
                    tx.execute(
                        "UPDATE session SET parent_session_id=?2 WHERE id=?1",
                        (child, parent),
                    )?;
                    Ok(())
                }
            })
            .unwrap();
        let p = &f.service.permissions;
        let add = |sid| {
            p.request_permission(
                sid,
                "call-raw",
                "write",
                json!({"private_payload":"raw-path"}),
            )
            .unwrap()
        };
        let (expired, _rx_expired, _) = add(&second);
        clock.advance_ms(60_000);
        let (id, _rx1, _) = add(&first);
        clock.advance_ms(10_000);
        let (_, _rx2, _) = add(&first);
        let (_, _rx3, _) = add(&second);
        let (_, _rx_child, _) = add(&detached);
        drop(add(&second).1); // provider waiter is already gone
        clock.advance_ms(235_000);
        let both = Device {
            scopes: vec![Read, Approve],
            ..f.admin.clone()
        };
        let open = || f.service.permission_inbox(&both).unwrap();
        let snapshot = open();
        assert_eq!(snapshot["items"].as_array().unwrap().len(), 2);
        assert_eq!(snapshot["items"][0]["session_id"], first);
        assert_eq!(snapshot["items"][0]["pending_count"], 2);
        assert_eq!(snapshot["items"][1]["session_id"], second);
        assert_eq!(snapshot["items"][1]["pending_count"], 1);
        let json = snapshot.to_string();
        for secret in ["raw-path", "call-raw", &id, &expired, &detached] {
            assert!(!json.contains(secret));
        }
        assert_eq!(snapshot["truncated"], false);
        assert_eq!(
            f.service
                .permission_inbox(&Device {
                    scopes: vec![Read],
                    ..both.clone()
                })
                .unwrap_err()
                .code,
            -32002
        );
        assert_eq!(
            f.service
                .permission_inbox(&Device {
                    scopes: vec![Approve],
                    ..both.clone()
                })
                .unwrap_err()
                .code,
            -32002
        );
        assert!(f.events(&first, "permission.resolved").is_empty());
        p.reply(&both, &id, PermissionDecisionKind::Once).unwrap();
        assert_eq!(open()["items"][0]["pending_count"], 1);
        clock.advance_ms(65_000); // the last two gates reach their exact expiry
        assert_eq!(open()["items"], json!([]));
    }
}
