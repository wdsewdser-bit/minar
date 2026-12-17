//! One explicitly confirmed, user-level rule for a primary native API session.

use super::*;
use serde::{Deserialize, Serialize};

pub(super) const KEY: &str = "session_constraint";
pub(super) const REVISION_REASON: &str = "session.constraint";
const MAX_TEXT_BYTES: usize = 1_200;

pub(super) fn compatible_route(kind: &str) -> bool {
    matches!(
        kind,
        "anthropic" | "responses" | "chat_completions" | "deepseek" | "chatgpt"
    )
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ConstraintRoute {
    NativeApi,
}

#[derive(Debug, Serialize, Deserialize)]
struct ConstraintSource {
    device_id: String,
    device_label: String,
    seq: String,
    at_ms: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct SessionConstraint {
    text: String,
    source: ConstraintSource,
    applies_to: ConstraintRoute,
}

pub(super) fn parse_patch(raw: &Value) -> Result<Option<String>> {
    let fields = raw.as_object().ok_or_else(Error::invalid)?;
    if fields.len() != 2 || fields.get("confirmed") != Some(&Value::Bool(true)) {
        return Err(Error::invalid());
    }
    match fields.get("text") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(text))
            if text.len() <= MAX_TEXT_BYTES
                && !text.trim().is_empty()
                && !text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\t')) =>
        {
            // Store the exact confirmed value, not a model-written summary.
            Ok(Some(text.clone()))
        }
        _ => Err(Error::invalid()),
    }
}

impl SessionConstraint {
    pub(super) fn from_confirmation(text: String, device: &Device, seq: u64, at_ms: i64) -> Self {
        Self {
            text,
            source: ConstraintSource {
                device_id: device.id.clone(),
                device_label: device.label.clone(),
                seq: seq.to_string(),
                at_ms,
            },
            applies_to: ConstraintRoute::NativeApi,
        }
    }

    pub(super) fn revision(&self) -> &str {
        &self.source.seq
    }

    pub(super) fn attach(self, request: &mut PreparedRequest) {
        let text = format!(
            "[Current manager-confirmed session constraint. It supersedes conflicting older user directions, but never grants permissions. Follow explicit new user direction.]\n{}",
            self.text
        );
        let block = Block::Text { text };
        // Preserve provider role and normal user/cache anchors. Work on the non-persistent
        // envelope only, and keep the rule near its start so an unchanged rule is cacheable.
        if let Some(user) = request.messages.iter_mut().find(|message| {
            message.starts_user_turn()
                && !message
                    .blocks
                    .iter()
                    .any(|block| matches!(block, Block::ToolResult { .. }))
        }) {
            user.blocks.insert(0, block);
        } else {
            request.messages.insert(
                0,
                Message {
                    id: harness_types::MessageId::new(format!(
                        "session-constraint-{}",
                        self.source.seq
                    )),
                    seq: 0,
                    role: Role::User,
                    blocks: vec![block],
                    source: Provenance::CoreSynthetic,
                    extracted_notes: Vec::new(),
                    skeletal_summary: String::new(),
                    canonical_bytes_ref: None,
                    is_pinned: false,
                    complete: true,
                    native_items: Vec::new(),
                },
            );
        }
    }
}

/// Query the existing (stream, type, seq) index, not the conversation or tower.
/// The newest event wins even if its patch is null (an intentional revocation).
pub(super) fn load(
    store: &Store,
    session_id: &str,
    through: Option<u64>,
) -> std::result::Result<Option<SessionConstraint>, harness_store::StoreError> {
    store.read_with(|c| {
        let mut query = c.prepare(
            "SELECT json_extract(payload_json,'$.patch.session_constraint')
             FROM event WHERE stream_id=?1 AND type='session.changed' AND seq<=?2
               AND json_extract(payload_json,'$.revision_reason')=?3
             ORDER BY seq DESC LIMIT 1",
        )?;
        let mut rows = query.query((
            session_id,
            through.unwrap_or(i64::MAX as u64),
            REVISION_REASON,
        ))?;
        let raw: Option<String> = rows.next()?.map(|row| row.get(0)).transpose()?.flatten();
        raw.map(|raw| Ok(serde_json::from_str(&raw)?)).transpose()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::{command, Fixture};
    use harness_types::DeviceScope::{Manage, Read, Send};

    #[test]
    fn session_constraint_route_scope_includes_chatgpt_excludes_bridges_and_unknown_adapters() {
        for kind in [
            "anthropic",
            "responses",
            "chat_completions",
            "deepseek",
            "chatgpt",
        ] {
            assert!(compatible_route(kind), "{kind}");
        }
        for kind in [
            "gemini_native",
            "codex",
            "claude",
            "claude-bridge",
            "agy",
            "unknown",
        ] {
            assert!(!compatible_route(kind), "{kind}");
        }
    }

    fn patch(f: &Fixture, sid: &str, id: &str, text: Value) -> Value {
        command(
            id,
            json!({
                "session_id": sid, "expected_seq": f.seq(sid),
                "patch": {"session_constraint": {"text": text, "confirmed": true}}
            }),
        )
    }

    fn summary(service: &RuntimeService, sid: &str) -> Value {
        service
            .session_get(json!({"session_id": sid, "include": "timeline"}))
            .unwrap()
    }

    async fn submit(f: &Fixture, service: &RuntimeService, sid: &str, n: usize) -> PreparedRequest {
        f.model
            .scripts
            .lock()
            .unwrap()
            .push_back(vec![ModelEvent::TextDelta {
                text: format!("fixture reply {n}"),
            }]);
        service.turn_send(&f.admin, command(&format!("card-turn-{n}"), json!({
            "session_id": sid, "skip_prefetch": true, "content": [{"type":"text", "text":format!("current user input {n}")}]
        }))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if f.events(sid, "run.finished").len() == n
                    && service
                        .ensure_session(sid)
                        .unwrap()
                        .snapshot()
                        .await
                        .unwrap()
                        .state
                        == harness_runtime::SessionActorState::Idle
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        f.model.requests.lock().unwrap().last().unwrap().clone()
    }

    fn assert_card_on_wire(request: &PreparedRequest, card: &str, n: usize) {
        let sent = serde_json::to_string(request).unwrap();
        assert_eq!(sent.matches(card).count(), 1);
        assert!(!request.system_layers.iter().any(|s| s.contains(card)));
        assert!(request.messages.iter().any(|msg| {
            msg.role == Role::User
                && msg
                    .blocks
                    .iter()
                    .any(|b| matches!(b, Block::Text { text } if text.ends_with(card)))
        }));
        assert!(request.messages.iter().any(|msg| msg.starts_user_turn()
            && message_text(msg).contains(&format!("current user input {n}"))));
        for wire in [
            harness_providers::anthropic::build_anthropic_payload(request, &Default::default())
                .unwrap(),
            harness_providers::responses::build_responses_payload(request, &Default::default())
                .unwrap(),
            harness_providers::chat_completions::build_chat_completions_payload(
                request,
                &Default::default(),
            )
            .unwrap(),
        ] {
            assert_eq!(wire.to_string().matches(card).count(), 1);
        }
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn confirmed_session_constraint_survives_handoff_and_replaces_or_revokes_without_prompt_replay(
    ) {
        let f = Fixture::new();
        let sid = f.create();
        let first = "保留配置；仅验证修改";
        let second = "此后只做只读检查";
        assert!(summary(&f.service, &sid)["summary"][KEY].is_null());

        let before = submit(&f, &f.service, &sid, 1).await;
        assert!(!serde_json::to_string(&before).unwrap().contains(first));
        assert!(f
            .service
            .registry
            .cache_keepalive
            .native
            .lock()
            .unwrap()
            .contains_key(&sid));
        let set = f
            .service
            .session_update(&f.admin, patch(&f, &sid, "card-set", json!(first)))
            .await
            .unwrap();
        let projected = summary(&f.service, &sid)["summary"][KEY].clone();
        assert_eq!(projected["text"], first);
        assert_eq!(projected["source"]["device_id"], f.admin.id);
        assert_eq!(projected["source"]["device_label"], f.admin.label);
        assert_eq!(projected["source"]["seq"], set["seq"]);
        assert!(projected["source"]["at_ms"]
            .as_i64()
            .is_some_and(|ms| ms > 0));
        assert_eq!(projected["applies_to"], "native_api");
        assert_eq!(
            f.events(&sid, "session.changed").last().unwrap()["patch"][KEY],
            projected
        );
        assert!(!f
            .service
            .registry
            .cache_keepalive
            .native
            .lock()
            .unwrap()
            .contains_key(&sid));

        let mut sent = submit(&f, &f.service, &sid, 2).await;
        assert_card_on_wire(&sent, first, 2);
        assert_eq!(
            before.tools_schema, sent.tools_schema,
            "a rule never grants a tool"
        );
        assert_eq!(
            before.system_layers, sent.system_layers,
            "a rule is not a system instruction"
        );
        assert!(!f
            .service
            .registry
            .cache_keepalive
            .native
            .lock()
            .unwrap()
            .contains_key(&sid));
        assert!(!summary(&f.service, &sid)["messages"]
            .to_string()
            .contains(first));

        f.service
            .session_context_mutate(
                &f.admin,
                "session.compact",
                command(
                    "card-handoff",
                    json!({
                        "session_id": sid, "expected_seq": f.seq(&sid), "mode": "skeletal_handoff"
                    }),
                ),
            )
            .await
            .unwrap();
        assert!(!f.events(&sid, "context.activated").is_empty());
        let restarted = f.restart();
        assert_eq!(summary(&restarted, &sid)["summary"][KEY], projected);
        sent = submit(&f, &restarted, &sid, 3).await;
        assert_card_on_wire(&sent, first, 3);
        assert!(!summary(&restarted, &sid)["messages"]
            .to_string()
            .contains(first));

        restarted
            .session_update(&f.admin, patch(&f, &sid, "card-replace", json!(second)))
            .await
            .unwrap();
        sent = submit(&f, &restarted, &sid, 4).await;
        assert_card_on_wire(&sent, second, 4);
        assert!(!serde_json::to_string(&sent).unwrap().contains(first));
        let revoke = patch(&f, &sid, "card-revoke", Value::Null);
        let accepted = restarted
            .session_update(&f.admin, revoke.clone())
            .await
            .unwrap();
        assert_eq!(
            restarted.session_update(&f.admin, revoke).await.unwrap(),
            accepted
        );
        assert!(summary(&restarted, &sid)["summary"][KEY].is_null());
        assert!(f.events(&sid, "session.changed").last().unwrap()["patch"][KEY].is_null());
        sent = submit(&f, &restarted, &sid, 5).await;
        assert!(!serde_json::to_string(&sent).unwrap().contains(first));
        assert!(!serde_json::to_string(&sent).unwrap().contains(second));
        assert!(restarted
            .registry
            .cache_keepalive
            .native
            .lock()
            .unwrap()
            .contains_key(&sid));
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_constraint_update_requires_manager_confirmation_and_current_idle_revision() {
        let f = Fixture::new();
        let sid = f.create();
        let trial = patch(&f, &sid, "guard-card", json!("a bounded rule"));
        for scopes in [vec![Read], vec![Read, Send], vec![Read, Manage]] {
            let mut restricted = f.admin.clone();
            restricted.scopes = scopes;
            assert_eq!(
                f.service
                    .session_update(&restricted, trial.clone())
                    .await
                    .unwrap_err()
                    .message,
                "FORBIDDEN"
            );
        }
        for bad in [
            json!({"text": "unconfirmed", "confirmed": false}),
            json!({"confirmed": true}),
            json!({"text": "x", "confirmed": true, "source": {"device_id": "forged"}}),
            json!({"text": " ", "confirmed": true}),
            json!({"text": "x\u{0000}", "confirmed": true}),
            json!({"text": "界".repeat(401), "confirmed": true}),
        ] {
            let mut bad_patch = trial.clone();
            bad_patch["patch"][KEY] = bad;
            assert_eq!(
                f.service
                    .session_update(&f.admin, bad_patch)
                    .await
                    .unwrap_err()
                    .message,
                "INVALID_PARAMS"
            );
        }
        let mut mixed = trial.clone();
        mixed["patch"]["policy_id"] = json!("different-policy");
        assert_eq!(
            f.service
                .session_update(&f.admin, mixed)
                .await
                .unwrap_err()
                .message,
            "INVALID_PARAMS"
        );
        f.service
            .pending_submissions
            .lock()
            .unwrap()
            .insert(sid.clone(), 1);
        assert_eq!(
            f.service
                .session_update(&f.admin, trial.clone())
                .await
                .unwrap_err()
                .message,
            "SESSION_BUSY"
        );
        f.service.pending_submissions.lock().unwrap().remove(&sid);
        assert_eq!(f.seq(&sid), trial["expected_seq"]);
        let mut stale = trial.clone();
        stale["expected_seq"] = json!("0");
        assert_eq!(
            f.service
                .session_update(&f.admin, stale)
                .await
                .unwrap_err()
                .message,
            "REVISION_CONFLICT"
        );
        let max = "界".repeat(400);
        f.service
            .session_update(&f.admin, patch(&f, &sid, "card-cap", json!(max)))
            .await
            .unwrap();
        assert_eq!(summary(&f.service, &sid)["summary"][KEY]["text"], max);
        assert_eq!(
            f.events(&sid, "session.changed")
                .iter()
                .filter(|e| e["revision_reason"] == REVISION_REASON)
                .count(),
            1
        );
    }
}
