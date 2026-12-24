//! File changes on disk and in the store.

use std::fs;
use std::path::Path;

use harness_store::{CompletePreparedFileChangeRequest, RecordFileChangeRequest, Store};
use harness_types::{ChangeId, EventId, SessionId, WorkspaceId};

pub(crate) fn record_disk_and_store_write(
    store: &Store,
    workspace_id: &WorkspaceId,
    session_id: &SessionId,
    workspace_root: &Path,
    rel_path: &str,
    operation: &str,
    before_bytes: Option<&[u8]>,
    after_bytes: Option<&[u8]>,
    change_seq: u64,
    write_disk: bool,
) {
    let target = workspace_root.join(rel_path);
    if write_disk {
        match after_bytes {
            Some(bytes) => {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(&target, bytes).unwrap();
            }
            None => {
                if target.exists() {
                    fs::remove_file(&target).unwrap();
                }
            }
        }
    }

    let change_id = ChangeId(format!("chg-{change_seq}"));
    store
        .record_file_change(RecordFileChangeRequest {
            change_id: change_id.clone(),
            workspace_id: workspace_id.clone(),
            session_id: session_id.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: rel_path.to_string(),
            path_key: rel_path.to_string(),
            operation: operation.to_string(),
            before_bytes: before_bytes.map(|b| b.to_vec()),
            after_bytes: None,
            unified_diff: String::new(),
            phase: "prepared".to_string(),
            event_id: EventId(format!("ev-chg-prep-{change_seq}")),
            at_ms: 1_700_000_000_200 + change_seq as i64,
        })
        .expect("record prepared file_change");

    store
        .complete_prepared_file_change(CompletePreparedFileChangeRequest {
            change_id,
            session_id: session_id.clone(),
            after_bytes: after_bytes.map(|b| b.to_vec()),
            unified_diff: String::new(),
            event_id: EventId(format!("ev-chg-done-{change_seq}")),
            at_ms: 1_700_000_000_300 + change_seq as i64,
        })
        .expect("complete applied file_change");
}
