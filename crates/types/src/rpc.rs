//! JSON-RPC 2.0 over WebSocket: subprotocol name, device scopes, handshake and method names.

use serde::{Deserialize, Serialize};

use crate::ids::ClientInstanceId;

/// WebSocket subprotocol name.
pub const RPC_SUBPROTOCOL: &str = "harness.rpc.v1";

/// Maximum WebSocket frame size (1 MiB).
pub const MAX_WS_FRAME_BYTES: usize = 1024 * 1024;

/// Device authorization scopes (SPEC 1.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceScope {
    Read,
    Send,
    Approve,
    Manage,
    Exec,
}

/// Client metadata in initialize handshake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

/// Client supported minor version range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolVersionRange {
    pub major: u32,
    pub min_minor: u32,
    pub max_minor: u32,
}

/// Parameters for initialize handshake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeParams {
    pub client: ClientInfo,
    pub protocol: ProtocolVersionRange,
    #[serde(default)]
    pub features: Vec<String>,
    pub client_instance_id: ClientInstanceId,
}

macro_rules! rpc_methods {
    ($( $(#[$meta:meta])* $variant:ident => $method:literal, )*) => {
        /// Complete list of SPEC 1.3 RPC methods.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum RpcMethod {
            $( $(#[$meta])* #[serde(rename = $method)] $variant, )*
        }

        impl RpcMethod {
            /// Complete list of RPC methods.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            /// Return the canonical dotted method string.
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $method),* }
            }
        }
    };
}

rpc_methods! {
    Initialize => "initialize",
    EventSubscribe => "event.subscribe",
    SessionList => "session.list",
    SessionCreate => "session.create",
    SessionGet => "session.get",
    SessionSubagents => "session.subagents",
    SessionStopSubagent => "session.subagent_stop",
    SessionEvents => "session.events",
    /// Read large message bodies in bounded chunks.
    MessageContent => "message.content",
    ToolContent => "tool.content",
    SessionUpdate => "session.update",
    SessionRevert => "session.revert",
    SessionRevertPreview => "session.revert.preview",
    SessionCompact => "session.compact",
    SessionArchive => "session.archive",
    SessionDelete => "session.delete",
    TurnSend => "turn.send",
    TurnInterrupt => "turn.interrupt",
    PrefetchSkip => "prefetch.skip",
    InputCancel => "input.cancel",
    PermissionReply => "permission.reply",
    PermissionInbox => "permission.inbox",
    TierList => "tier.list",
    TierSet => "tier.set",
    FeaturesGet => "features.get",
    FeaturesSet => "features.set",
    PinToggle => "pin.toggle",
    DaemonList => "daemon.list",
    DaemonControl => "daemon.control",
    ModelList => "model.list",
    ModelSetEnabled => "model.set_enabled",
    ProviderDelete => "provider.delete",
    ProviderSetContextWindow => "provider.set_context_window",
    DecisionKeyDelete => "decision.key.delete",
    ProviderSave => "provider.save",
    ProviderCheck => "provider.check",
    ProviderList => "provider.list",
    ChatGptStatus => "chatgpt.status",
    ChatGptLogin => "chatgpt.login",
    ChatGptImport => "chatgpt.import",
    ChatGptLogout => "chatgpt.logout",
    ChatGptAdd => "chatgpt.add",
    ChatGptSwitch => "chatgpt.switch",
    ChatGptSetAutoRotate => "chatgpt.set_auto_rotate",
    ChatGptSetFastMode => "chatgpt.set_fast_mode",
    ChatGptDelete => "chatgpt.delete",
    AgyStatus => "agy.status",
    AgyAdd => "agy.add",
    AgyImport => "agy.import",
    AgySubmitCode => "agy.submit_code",
    AgyCancelLogin => "agy.cancel_login",
    AgySwitch => "agy.switch",
    AgyDelete => "agy.delete",
    AgySetAutoRotate => "agy.set_auto_rotate",
    DecisionGet => "decision.get",
    DecisionSet => "decision.set",
    /// Warm the decision pool; no params, returns at once.
    DecisionWarm => "decision.warm",
    ClaudeChannelGet => "claude.channel.get",
    ClaudeChannelSet => "claude.channel.set",
    CacheKeepaliveGet => "cache.keepalive.get",
    CacheKeepaliveSet => "cache.keepalive.set",
    QuotaAutomationGet => "quota.automation.get",
    QuotaAutomationSet => "quota.automation.set",
    AuthLoginStart => "auth.login.start",
    AuthLoginSubmit => "auth.login.submit",
    AuthLoginCancel => "auth.login.cancel",
    AuthStatus => "auth.status",
    ConfigGet => "config.get",
    ConfigSet => "config.set",
    DevicePairCreate => "device.pair.create",
    DeviceList => "device.list",
    DeviceRevoke => "device.revoke",
    JobList => "job.list",
    JobGet => "job.get",
    JobCancel => "job.cancel",
    ArtifactGet => "artifact.get",
    HistorySearch => "history.search",
    LedgerEvidence => "ledger.evidence",
    LedgerGet => "ledger.get",
    LedgerUpdate => "ledger.update",
    WorkspaceRestorePlan => "workspace.restore.plan",
    WorkspaceRestoreApply => "workspace.restore.apply",
    UsageGet => "usage.get",
    UsageReceipt => "usage.receipt",
    McpGet => "mcp.get",
    McpSet => "mcp.set",
    McpReconnect => "mcp.reconnect",
}

/// Three-way revert mode for session.revert.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevertMode {
    ContextOnly,
    FilesOnly,
    Both,
}

/// Compaction mode for session.compact.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactMode {
    RewindSquash,
    SkeletalHandoff,
}
