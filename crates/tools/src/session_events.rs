//! One way for a tool to write an event into the stream of its session.

use harness_store::{AppendEventRequest, IdempotentCommand, Store};
use harness_types::clock::now_ms;
use harness_types::events::PersistentEvent;
use harness_types::{CommandId, DeviceId, EventId, SessionId, StreamId};
use serde_json::Value;

use crate::files::compute_blake3;
use crate::journal::{audit_device, persistent_id};

/// Appends an event. `about` names its subject in the ids. What the store refuses is lost: an event is news for the page
/// and for the audit, the thing itself has happened.
pub(crate) fn append(
    store: &Store,
    session: &SessionId,
    device: Option<&DeviceId>,
    event_type: &str,
    about: &str,
    payload_json: Value,
) {
    let at_ms = now_ms();
    let Ok(device_id) = audit_device(store, device, session, at_ms) else {
        return;
    };
    let (params_hash, _) = compute_blake3(payload_json.to_string().as_bytes());
    let _ = store.append_event_idempotent(
        IdempotentCommand {
            device_id,
            command_id: CommandId::new(persistent_id(&format!("cmd-{about}"))),
            method: event_type.to_owned(),
            params_hash,
            expected_seq: None,
            created_at_ms: at_ms,
        },
        AppendEventRequest {
            event_id: EventId::new(persistent_id(&format!("ev-{about}"))),
            stream_id: StreamId::new(session.as_str()),
            event_type: event_type.to_owned(),
            event_version: 1,
            at_ms,
            operation_id: None,
            run_id: None,
            payload_json,
        },
    );
}

/// The data of an event of the protocol, as the stream holds it.
pub(crate) fn data(event: &PersistentEvent) -> Value {
    serde_json::to_value(event).ok().and_then(|mut event| event.as_object_mut()?.remove("data")).unwrap_or_default()
}
