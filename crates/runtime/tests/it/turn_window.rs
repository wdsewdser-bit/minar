//! A turn checkpoint names the stored bodies of its window messages instead of repeating them.

use std::fs;
use std::sync::Arc;

use harness_runtime::reconstruct_session_context_from_events;
use harness_runtime::rewind::{persist_turn_commit, ContextSpecPayload, StoreTurnCommitRequest};
use harness_store::Store;
use harness_types::message::{Block, Provenance, Role};
use harness_types::{CheckpointId, Message, MessageId, RunId, SessionId, WorkspaceId};
use serde_json::{json, Value};
use tempfile::TempDir;

use crate::support::open_store_with_session;

struct Fixture {
    store: Arc<Store>,
    sid: SessionId,
    /// Last, so that the database is closed before the directory is deleted.
    _dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("workspace");
        fs::create_dir_all(&root).unwrap();
        let sid = SessionId::new("turn-window");
        let store = open_store_with_session(dir.path(), &root, &sid, &WorkspaceId::new("turn-window-ws"));
        Self { _dir: dir, store, sid }
    }

    /// Commits a turn with one message on top of `window`. Returns the hash of its spec.
    fn turn(&self, window: &mut Vec<Message>, id: &str) -> String {
        let mut req = StoreTurnCommitRequest {
            session_id: self.sid.clone(),
            run_id: RunId::new(format!("run-{id}")),
            messages: vec![message(id)],
            prior_window_messages: window.clone(),
            extracted_notes: vec![],
            checkpoint_id: CheckpointId::new(format!("checkpoint-{id}")),
            is_tx_start: false,
            has_applied_writes: false,
            preflight_status: None,
            mark_tx_start_checkpoint_id: None,
            last_cache_activity_ms: None,
            last_canonical_input_usage: None,
            tower_state: Default::default(),
            context_hash: String::new(),
            at_ms: 100,
        };
        let outcome = persist_turn_commit(&self.store, &mut req).unwrap();
        window.append(&mut req.messages);
        outcome.checkpoint.context_hash
    }

    fn restored_window(&self) -> Vec<Message> {
        reconstruct_session_context_from_events(&self.store, &self.sid).unwrap().window_messages
    }

    fn strings(&self, sql: &'static str) -> Vec<String> {
        self.store
            .read_with(|c| {
                let mut stmt = c.prepare(sql)?;
                let rows = stmt.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
                Ok(rows)
            })
            .unwrap()
    }
}

fn message(id: &str) -> Message {
    Message {
        id: MessageId::new(id),
        seq: 0,
        role: Role::User,
        blocks: vec![Block::Text { text: format!("text of {id}") }],
        extracted_notes: vec![],
        skeletal_summary: format!("summary of {id}"),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    }
}

#[test]
fn a_turn_checkpoint_refers_to_the_stored_messages() {
    let f = Fixture::new();
    let mut window = vec![];
    f.turn(&mut window, "first");
    let spec = f.store.get_blob(&f.turn(&mut window, "second")).unwrap().unwrap();

    let bodies = f.strings("SELECT body_hash FROM message ORDER BY finalized_seq");
    let json: Value = serde_json::from_slice(&spec).unwrap();
    assert_eq!(json["active_message_refs"], json!(bodies));
    assert!(!String::from_utf8(spec.clone()).unwrap().contains("text of"));
    assert_eq!(f.strings("SELECT blob_hash FROM checkpoint_blob"), Vec::<String>::new());
    assert_eq!(f.restored_window(), window);

    // A version without the list must find an empty window, not an error.
    assert!(serde_json::from_slice::<ContextSpecPayload>(&spec).unwrap().active_messages.is_empty());
}

#[test]
fn a_restored_window_has_no_messages_of_a_turn_that_never_sealed() {
    let f = Fixture::new();
    let mut window = vec![];
    f.turn(&mut window, "first");
    let mut failed = window.clone();
    f.turn(&mut failed, "failed");
    // The next turn starts from the window without the failed one.
    f.turn(&mut window, "second");

    let ids: Vec<_> = f.restored_window().into_iter().map(|m| m.id.0).collect();
    assert_eq!(ids, ["first", "second"]);
    assert_eq!(f.strings("SELECT id FROM message ORDER BY finalized_seq"), ["first", "failed", "second"]);
}

#[test]
fn a_message_changed_after_it_was_stored_is_kept_once_until_the_session_goes() {
    let f = Fixture::new();
    let mut window = vec![];
    f.turn(&mut window, "first");
    window[0].is_pinned = true;
    f.turn(&mut window, "second");
    f.turn(&mut window, "third");

    assert_eq!(f.restored_window(), window);
    assert!(f.restored_window()[0].is_pinned);
    assert_eq!(f.strings("SELECT checkpoint_id FROM checkpoint_blob"), ["checkpoint-second"]);

    let sid = f.sid.clone();
    f.store.write_with(move |tx, root| harness_store::delete_session_in_tx(tx, root, sid.as_str(), None)).unwrap();
    assert_eq!(f.strings("SELECT hash FROM blob"), Vec::<String>::new());
}

#[test]
fn a_window_with_an_unreadable_body_is_rebuilt_from_the_message_events() {
    let f = Fixture::new();
    let mut window = vec![];
    f.turn(&mut window, "first");
    window[0].is_pinned = true;
    f.turn(&mut window, "second");
    f.store
        .write_with(|tx, _| {
            tx.execute(
                "UPDATE blob SET storage='evicted', inline_data=NULL, relpath=NULL
                 WHERE hash IN (SELECT blob_hash FROM checkpoint_blob)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

    // Only the pin is lost: the event names the body from before the pin.
    window[0].is_pinned = false;
    assert_eq!(f.restored_window(), window);
}
