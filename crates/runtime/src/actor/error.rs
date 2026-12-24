//! Errors of the runtime.

use super::*;

/// 会话 Actor 运行时错误 / Runtime errors returned by `SessionActorHandle`.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum RuntimeError {
    #[error(transparent)]
    RouterInit(#[from] TierRouterError),
    #[error("empty turn input")]
    EmptyTurnInput,
    #[error("session actor is closed")]
    ActorClosed,
    #[error("rejected: {0}")]
    Rejected(#[from] RejectionError),
    #[error("capability downgrade store i/o error: {0}")]
    DowngradeStoreIo(String),
    #[error("automatic job notification is deferred")]
    JobWakeDeferred,
    #[error("pending turn queue full (capacity {capacity})")]
    QueueFull { capacity: usize },
    #[error("effort override conflict on queued turn '{input_id}': request already specifies an override")]
    EffortOverrideConflict { input_id: String },
    #[error("store error: {0}")]
    Store(String),
    #[error("tools error: {0}")]
    Tools(String),
    #[error("i/o error: {0}")]
    Io(String),
    #[error("session actor is busy executing a turn")]
    SessionBusy,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("revision conflict: expected seq {expected_seq}, actual {actual_seq}")]
    RevisionConflict { expected_seq: u64, actual_seq: u64 },
}

impl From<StoreError> for RuntimeError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::RevisionConflict { expected_seq, actual_seq, .. } => {
                Self::RevisionConflict { expected_seq, actual_seq }
            }
            StoreError::NotFound { entity, id } => Self::NotFound(format!("{entity}: {id}")),
            StoreError::InvalidArgument(msg) => Self::InvalidArgument(msg),
            other => Self::Store(other.to_string()),
        }
    }
}

impl From<ToolsError> for RuntimeError {
    fn from(err: ToolsError) -> Self {
        Self::Tools(err.to_string())
    }
}

impl From<std::io::Error> for RuntimeError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}
