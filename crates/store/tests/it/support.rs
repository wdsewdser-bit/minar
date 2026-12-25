//! Rows that several test files need and that production code writes outside this crate.

use harness_store::{CreateSessionRequest, Store};
use harness_types::{DeviceId, EventId, SessionId, Tier, WorkspaceId};
use serde_json::json;

/// A paired device. The pairing code in harness-server-core writes the real ones.
pub fn insert_device(store: &Store, id: &str) -> DeviceId {
    let device = id.to_owned();
    store
        .write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO device (id, label, client_kind, token_hash, scopes_json, created_at_ms)
                 VALUES (?1, ?1, 'native', ?1, '[]', 1)",
                [&device],
            )?;
            Ok(())
        })
        .expect("insert device");
    DeviceId::new(id)
}

pub(crate) fn setup_base(store: &Store) -> (DeviceId, WorkspaceId, SessionId) {
    let device_id = insert_device(store, "dev-1");
    let workspace_id = WorkspaceId::new("ws-1");
    let session_id = SessionId::new("sess-1");

    store.create_workspace(workspace_id.clone(), "D:/Harness", "d:/harness", 1_000).expect("create workspace");
    let created = store
        .create_session(CreateSessionRequest {
            session_id: session_id.clone(),
            workspace_id: workspace_id.clone(),
            title: "contract session".to_owned(),
            baseline_tier: Tier::Med,
            backend_id: "fake".to_owned(),
            model_id: "fake-model".to_owned(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 1_001,
            event_id: EventId::new("ev-session-created"),
            command: None,
        })
        .expect("create session");
    assert_eq!(created.result.seq, 1);

    (device_id, workspace_id, session_id)
}
