//! File changes on disk and in the store.

use std::cell::Cell;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harness_context::SquashOutcome;
use harness_runtime::{
    ActorCompactRequest, ActorRevertRequest, ContextRevertMode, RevertOutcome, RevertTarget, RuntimeError,
    SessionActorConfig, SessionActorHandle, ToolExecResult, TurnRequest,
};
use harness_store::{CompletePreparedFileChangeRequest, RecordFileChangeRequest, Store};
use harness_types::events::{PreflightCompileStatus, RunStatus};
use harness_types::features::ContextLimits;
use harness_types::rpc::{CompactMode, RevertMode};
use harness_types::{
    CallId, ChangeId, CheckpointId, EventId, HarnessFeatures, ModelEvent, RequestCapabilities, SessionId, WorkspaceId,
};
use serde_json::json;
use tempfile::TempDir;

use crate::support::config::{one_provider_router, test_context_config};
use crate::support::open_store_with_session;
use crate::support::scripted::{RecordingBackend, ScriptedStep, ScriptedToolRunner};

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

/// An actor whose session owns a workspace directory.
pub(crate) struct WorkspaceActor {
    pub(crate) store: Arc<Store>,
    pub(crate) backend: Arc<RecordingBackend>,
    pub(crate) handle: SessionActorHandle,
    pub(crate) session: SessionId,
    tools: Arc<ScriptedToolRunner>,
    workspace: WorkspaceId,
    root: PathBuf,
    changes: Cell<u64>,
}

impl WorkspaceActor {
    fn new(dir: &Path) -> Self {
        let root = dir.join("workspace");
        fs::create_dir_all(&root).unwrap();
        let (session, workspace) = (SessionId::new("session"), WorkspaceId::new("workspace"));
        let store = open_store_with_session(dir, &root, &session, &workspace);
        let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
        let config =
            SessionActorConfig::new(session.clone(), HarnessFeatures::default(), one_provider_router(&session))
                .with_store(Arc::clone(&store))
                .with_workspace(workspace.clone(), root.clone())
                .with_context_config(test_context_config(200_000, ContextLimits::default()));
        let tools = Arc::new(ScriptedToolRunner::new(vec![]));
        let handle = SessionActorHandle::spawn(config, Arc::clone(&backend), Arc::clone(&tools)).unwrap();
        Self { store, backend, handle, session, tools, workspace, root, changes: Cell::new(0) }
    }

    pub(crate) fn file(&self, path: &str) -> Option<Vec<u8>> {
        fs::read(self.root.join(path)).ok()
    }

    /// Puts a file on disk that no turn has written.
    pub(crate) fn put_file(&self, path: &str, content: &[u8]) {
        let file = self.root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    /// Changes a file as a tool of the running turn does: on disk and in the store.
    pub(crate) fn change_file(&self, path: &str, before: Option<&[u8]>, after: Option<&[u8]>) {
        let operation = match (before, after) {
            (None, _) => "create",
            (_, None) => "delete",
            _ => "replace",
        };
        self.changes.set(self.changes.get() + 1);
        let number = self.changes.get();
        let (store, root) = (&self.store, &self.root);
        record_disk_and_store_write(
            store,
            &self.workspace,
            &self.session,
            root,
            path,
            operation,
            before,
            after,
            number,
            true,
        );
    }

    /// The next turn calls a tool that changes a file and reports how the check of the change went.
    pub(crate) fn next_turn_patches_a_file(&self, check: PreflightCompileStatus) {
        let name = "apply_patch".to_string();
        let call = ModelEvent::ToolCall { call_id: CallId::new("call-patch"), name, input: json!({}) };
        let finish = ModelEvent::Finished { finish_reason: "tool_calls".to_string(), native_finish_reason: None };
        self.backend.steps.lock().unwrap().push_back(ScriptedStep { events: vec![call, finish] });
        self.tools.results.lock().unwrap().push_back(ToolExecResult {
            applied_file_changes: 1,
            tracked_op_succeeded: true,
            preflight_status: Some(check),
            ..ToolExecResult::ok_readonly("applied")
        });
    }

    /// Runs a turn and returns the checkpoint it ends with.
    pub(crate) async fn turn(&self, text: &str) -> CheckpointId {
        let turn = self.handle.submit_turn(TurnRequest::new(text)).await.unwrap();
        assert_eq!(turn.status, RunStatus::Succeeded);
        self.checkpoint().await
    }

    pub(crate) async fn checkpoint(&self) -> CheckpointId {
        self.handle.context_snapshot().await.unwrap().active_checkpoint_id.expect("the session has a checkpoint")
    }

    /// Asks for a squash as session.compact does.
    pub(crate) async fn squash(&self, basis: Option<&CheckpointId>, explicit: bool) -> SquashOutcome {
        let request = ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: basis.cloned(),
            explicit_squash_requested: explicit,
        };
        self.handle.compact(request).await.unwrap().squash_outcome.expect("a squash was asked for")
    }

    pub(crate) async fn revert(
        &self,
        checkpoint: &CheckpointId,
        mode: RevertMode,
        context_revert_mode: ContextRevertMode,
    ) -> Result<RevertOutcome, RuntimeError> {
        let target = RevertTarget::Checkpoint(checkpoint.clone());
        let request = ActorRevertRequest { target, mode, context_revert_mode, expected_seq: None, operation_id: None };
        self.handle.revert(request).await
    }
}

/// Runs `test` with an actor and checks that nothing keeps the store open afterwards.
pub(crate) fn with_workspace_actor<F: Future<Output = ()>>(test: impl FnOnce(WorkspaceActor) -> F) {
    let dir = TempDir::new().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async { test(WorkspaceActor::new(dir.path())).await });
    // The actor ends with its runtime. Windows only deletes the directory of a closed store.
    drop(runtime);
    dir.close().expect("actor and store let go of the directory");
}
