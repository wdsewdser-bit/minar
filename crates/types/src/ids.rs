//! Strongly-typed owned Newtype IDs (zero lifetime parameters 'a).

use serde::{Deserialize, Serialize};
use std::fmt;

macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// Construct an ID from string-like input.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// Borrow inner string slice.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

define_id!(
    /// Session identifier.
    SessionId
);
define_id!(
    /// Run identifier.
    RunId
);
define_id!(
    /// Message identifier.
    MessageId
);
define_id!(
    /// Tool call identifier.
    CallId
);
define_id!(
    /// Checkpoint identifier.
    CheckpointId
);
define_id!(
    /// Quota bucket identifier, e.g. "agy:hydrogen".
    QuotaBucketId
);
define_id!(
    /// Workspace identifier.
    WorkspaceId
);
define_id!(
    /// Queued or steered user input identifier.
    InputId
);
define_id!(
    /// Authenticated device identifier.
    DeviceId
);
define_id!(
    /// Execution step identifier.
    StepId
);
define_id!(
    /// Persistent event identifier.
    EventId
);
define_id!(
    /// Event stream identifier.
    StreamId
);
define_id!(
    /// Context window epoch identifier.
    EpochId
);
define_id!(
    /// Asynchronous operation identifier.
    OperationId
);
define_id!(
    /// Permission request identifier.
    PermissionId
);
define_id!(
    /// Ledger note identifier.
    NoteId
);
define_id!(
    /// History chapter card identifier.
    ChapterId
);
define_id!(
    /// Background job identifier.
    JobId
);
define_id!(
    /// Managed workspace daemon identifier.
    DaemonId
);
define_id!(
    /// Provider identifier.
    ProviderId
);
define_id!(
    /// Policy identifier.
    PolicyId
);
define_id!(
    /// Client idempotency command identifier.
    CommandId
);
define_id!(
    /// File change journal entry identifier.
    ChangeId
);
define_id!(
    /// Usage record identifier.
    UsageId
);
define_id!(
    /// Permission rule identifier.
    RuleId
);
define_id!(
    /// Client instance identifier.
    ClientInstanceId
);
