//! harness-store: SQLite persistence, content-addressed blobs and migrations.

pub mod attachments;
mod blob_file;
mod blob_packing;
pub mod blobs;
mod cached_sql;
mod commands;
mod disk_space;
mod event_contract;
mod event_links;
pub mod event_log;
mod evidence;
mod file_changes;
pub mod job_notifications;
pub mod message_cleanup;
pub mod meta;
pub mod metering;
pub mod migrate;
pub mod part_packing;
pub mod queries;
mod request_meter;
pub mod response_observations;
pub mod session_cleanup;
mod sessions;
pub mod stored_values;
pub mod team;
mod tx_blobs;
mod update_copy;
pub mod writer;

use harness_types::RpcErrorCode;
use thiserror::Error;

pub use blob_file::read_blob_file;
pub use blobs::{is_bare_blake3_hex, BlobRecord, BlobStorageKind, INLINE_BLOB_THRESHOLD};
pub use cached_sql::CachedSql;
pub use commands::{AppendEventRequest, AppendEventResult, CommandOutcome, IdempotentCommand};
pub use disk_space::{volume_space, VolumeSpace};
pub use event_links::{link_event_blob_in_tx, link_event_blobs_in_tx};
pub use evidence::{
    EvidenceAnchor, EvidenceHandleMeta, EvidenceSlice, EvidenceSliceRequest, HandleEvidenceSlice,
    DEFAULT_MAX_HANDLE_READ_BYTES, DEFAULT_MAX_SESSION_EVIDENCE_READ_BYTES, MAX_EVIDENCE_SLICE_BYTES,
    RUN_CODE_OUTPUT_SOURCE, SUBAGENT_REPORT_SOURCE,
};
pub use file_changes::{CompletePreparedFileChangeRequest, RecordFileChangeRequest};
pub use job_notifications::{
    enqueue_job_notification_in_tx, mark_job_notification_delivered_in_tx, withdraw_reverted_job_notifications,
    JobNotificationRecord,
};
pub use migrate::{apply_migrations, apply_migrations_with, sql_checksum, Migration, MIGRATIONS};
pub use queries::{EventRecord, FileChangeRecord};
/// The transaction type of `Store::write_with` and the helper that turns "no row" into `None`,
/// for callers that split their work into functions.
pub use rusqlite::{OptionalExtension, Transaction};
pub use session_cleanup::{delete_session_in_tx, DeleteSessionResult, DeletedSessionFiles};
pub use sessions::{CreateSessionRequest, CreateSessionResult};
pub use tx_blobs::TxBlobs;
#[cfg(feature = "test-support")]
pub use writer::test_support::{RecordMessageRequest, RecordMessageResult};
pub use writer::{DiskSpaceStatus, Store, StoreConfig};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("revision conflict on stream {stream_id}: expected seq {expected_seq}, actual {actual_seq}")]
    RevisionConflict { stream_id: String, expected_seq: u64, actual_seq: u64 },
    #[error("command conflict for device {device_id} command {command_id}")]
    CommandConflict { device_id: String, command_id: String },
    #[error("{entity} not found: {id}")]
    NotFound { entity: &'static str, id: String },
    #[error("session is busy: {session_id}")]
    SessionBusy { session_id: String },
    #[error("migration version {version} checksum mismatch: expected {expected}, found {actual}")]
    MigrationChecksumMismatch { version: i64, expected: String, actual: String },
    #[error("unsupported migration version {version} present in database")]
    UnsupportedMigrationVersion { version: i64 },
    #[error("insufficient disk space: available {available_bytes} bytes, required {required_bytes} bytes")]
    StorageFull { available_bytes: u64, required_bytes: u64 },
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("store writer thread closed")]
    ChannelClosed,
    #[error("store writer thread panicked: {0}")]
    WriterPanicked(String),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl StoreError {
    pub fn rpc_code(&self) -> RpcErrorCode {
        match self {
            Self::RevisionConflict { .. } => RpcErrorCode::RevisionConflict,
            Self::CommandConflict { .. } => RpcErrorCode::CommandConflict,
            Self::NotFound { .. } => RpcErrorCode::NotFound,
            Self::SessionBusy { .. } => RpcErrorCode::Busy,
            Self::StorageFull { .. } => RpcErrorCode::StorageFull,
            Self::InvalidArgument(_) => RpcErrorCode::InvalidParams,
            Self::MigrationChecksumMismatch { .. }
            | Self::UnsupportedMigrationVersion { .. }
            | Self::ChannelClosed
            | Self::WriterPanicked(_)
            | Self::Sqlite(_)
            | Self::Io(_)
            | Self::Json(_) => RpcErrorCode::InternalError,
        }
    }

    pub fn code_name(&self) -> &'static str {
        self.rpc_code().name()
    }
}
