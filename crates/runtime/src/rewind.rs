//! Snapshot-level Rewind-Squash, three-way revert (context/files/both), external conflict detection,
//! single-write-tx event persistence, and event-sourced state reconstruction.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use harness_context::{
    assemble_rewind_squash, normalize_newlines, ChapterCard, HandoffInputUsage, HandoffReason, HotFileEntry,
    LedgerNoteEntry, PinnedItem, PreflightGateStatus, RewindSquashInput, SquashOutcome,
};
use harness_store::event_log::{append_in_tx, AppendedEvent, NewEvent};
use harness_store::{meta, FileChangeRecord, OptionalExtension, Store, StoreError, Transaction};
use harness_tools::files::{atomic_remove_file, atomic_write_bytes_cas, file_write_lock, resolve_workspace_path};
use harness_tools::ToolsError;
use harness_types::clock;
use harness_types::events::{
    ContextActivationReason, FileChangePhase, NoteSource, PersistentEvent, PinTargetKind, PreflightCompileStatus,
};
use harness_types::message::{Block, Provenance, Role};
use harness_types::rpc::RevertMode;
use harness_types::{
    BlobRef, CallId, ChangeId, ChapterId, CheckpointId, EpochId, HarnessFeatures, Message, MessageId, NoteId,
    OperationId, RejectionCode, RejectionError, RunId, SessionId, WorkspaceId,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::actor::RuntimeError;
use crate::tower::{ContextAssemblyConfig, SkeletalHandoffResult, TowerEngine, TowerStateSnapshot};

mod file_restore;
mod mutations;
mod recovery_journal;
mod replay;
mod revert;
mod revert_plan;
mod session_tx;
mod turn_commit;
mod turn_window;
mod tx_helpers;
mod types;
mod window_change;

use file_restore::{
    apply_prepared_file_restores, compensate_restored_files, prepare_file_restores, read_regular_file, DiskProblem,
};
use recovery_journal::{
    clear_rewind_intent, complete_rewind_intent, persist_rewind_intent, REWIND_COMPLETE, REWIND_PENDING,
};
use session_tx::{change_session, SessionTx};
use turn_window::{load_spec, WindowRefs};
use tx_helpers::{
    build_context_spec_payload, query_file_changes_after_cut, resolve_target_from_store, REWIND_FILE_SOURCES,
};
use types::{checked_preflight_status, PlannedFileRestore, PreparedFileRestore};

pub(crate) use types::next_uid;
pub use types::{
    apply_checkpoint_sealed, resolve_squash_checkpoint, sealed_checkpoint_native_ref, CheckpointEntry,
    ContextRevertMode, ContextSpecPayload, FileRestoreConflict, FileRestoreReport, PinToggleOutcome,
    ReconstructedSessionContext, RestoreApplyHook, RevertOutcome, RevertPreview, RevertPreviewConflict,
    RevertPreviewPath, RevertRequest, RevertTarget, StoreHandoffOutcome, StoreTurnCommitRequest, TurnCommitOutcome,
    TxAuditStatus,
};
pub(crate) use types::{StoreRewindSquashOutcome, StoreRewindSquashRequest};

pub use recovery_journal::recover_interrupted_reverts;

pub use revert::{execute_store_revert, execute_store_revert_with_hook, preflight_store_revert, preview_store_revert};

pub(crate) use window_change::{
    execute_store_api_delegation_handoff, execute_store_rewind_squash, execute_store_rewind_squash_with_job_withdrawal,
};
pub use window_change::{
    execute_store_bridge_handoff, execute_store_skeletal_handoff, execute_store_skeletal_handoff_with_trigger,
    BridgeFirstRequestMetrics, NativeHandoffCommit,
};

pub use mutations::{
    execute_store_delete_note, execute_store_pin_note, execute_store_pin_toggle, execute_store_record_note,
    execute_store_upsert_hot_files, query_tx_writes_and_preflight,
};

pub use turn_commit::persist_turn_commit;
pub(crate) use turn_commit::{persist_input_dispatch, persist_turn_commit_with_notifications, NotificationTurnCommit};

pub use replay::{reconstruct_session_context_from_events, reconstruct_session_context_up_to};
