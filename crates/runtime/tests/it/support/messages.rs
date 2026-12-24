//! Messages of a stored dialogue.

use harness_types::message::Block;
use harness_types::{DeviceId, Message, MessageId, NativeItem, Provenance, Role};
use serde_json::json;

pub(crate) fn mk_msg(id: &str, seq: u64, role: Role, source: Provenance, blocks: Vec<Block>) -> Message {
    Message {
        id: MessageId::new(id),
        seq,
        role,
        blocks,
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    }
}

pub(crate) fn mk_real_user(id: &str, seq: u64, text: &str) -> Message {
    mk_msg(
        id,
        seq,
        Role::User,
        Provenance::User { device_id: DeviceId::new("dev") },
        vec![Block::Text { text: text.to_string() }],
    )
}

pub(crate) fn mk_job_notification(id: &str, seq: u64, text: &str) -> Message {
    let mut m = mk_msg(id, seq, Role::User, Provenance::CoreSynthetic, vec![Block::Text { text: text.to_string() }]);
    m.native_items.push(NativeItem {
        backend: "harness".into(),
        kind: "job_notification".into(),
        payload: json!({"kind": "job.subagent", "job_id": "job-1"}),
    });
    m
}
