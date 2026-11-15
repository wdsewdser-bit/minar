//! 强类型拥有所有权的 Newtype ID（零生命周期参数 'a）。
//! Strongly-typed owned Newtype IDs (zero lifetime parameters 'a).

use std::fmt;
use serde::{Deserialize, Serialize};

macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// 从任意字符串构造 ID / Construct an ID from string-like input.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// 返回内部字符串切片 / Borrow inner string slice.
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
    /// 会话 ID / Session identifier.
    SessionId
);
define_id!(
    /// 运行 ID / Run identifier.
    RunId
);
define_id!(
    /// 消息 ID / Message identifier.
    MessageId
);
define_id!(
    /// 工具调用 ID / Tool call identifier.
    CallId
);
define_id!(
    /// 网关门禁 ID / Tool gate identifier.
    GateId
);
define_id!(
    /// 检查点 ID / Checkpoint identifier.
    CheckpointId
);
define_id!(
    /// 配额桶 ID，例如 "agy:hydrogen" / Quota bucket identifier, e.g. "agy:hydrogen".
    QuotaBucketId
);
define_id!(
    /// 工作区 ID / Workspace identifier.
    WorkspaceId
);
define_id!(
    /// 输入 ID / Queued or steered user input identifier.
    InputId
);
define_id!(
    /// 设备 ID / Authenticated device identifier.
    DeviceId
);
define_id!(
    /// 执行步 ID / Execution step identifier.
    StepId
);
define_id!(
    /// 持久事件 ID / Persistent event identifier.
    EventId
);
define_id!(
    /// 事件流 ID / Event stream identifier.
    StreamId
);
define_id!(
    /// 上下文窗口纪元 ID / Context window epoch identifier.
    EpochId
);
define_id!(
    /// 异步操作 ID / Asynchronous operation identifier.
    OperationId
);
define_id!(
    /// 权限请求 ID / Permission request identifier.
    PermissionId
);
define_id!(
    /// 账本笔记 ID / Ledger note identifier.
    NoteId
);
define_id!(
    /// 历史章节卡 ID / History chapter card identifier.
    ChapterId
);
define_id!(
    /// 工件 ID / Artifact identifier.
    ArtifactId
);
define_id!(
    /// 后台作业 ID / Background job identifier.
    JobId
);
define_id!(
    /// 守护进程 ID / Managed workspace daemon identifier.
    DaemonId
);
define_id!(
    /// 供应商 ID / Provider identifier.
    ProviderId
);
define_id!(
    /// 权限策略 ID / Policy identifier.
    PolicyId
);
define_id!(
    /// 客户端幂等命令 ID / Client idempotency command identifier.
    CommandId
);
define_id!(
    /// 文件变更记录 ID / File change journal entry identifier.
    ChangeId
);
define_id!(
    /// 用量记录 ID / Usage record identifier.
    UsageId
);
define_id!(
    /// 认证流程操作 ID / Auth login operation identifier.
    AuthOperationId
);
define_id!(
    /// 恢复计划 ID / Workspace restore plan identifier.
    PlanId
);
define_id!(
    /// 权限规则 ID / Permission rule identifier.
    RuleId
);
define_id!(
    /// 客户端实例 ID / Client instance identifier.
    ClientInstanceId
);
define_id!(
    /// 服务端实例 ID / Server instance identifier.
    ServerInstanceId
);
