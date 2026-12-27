//! Direct experimental ChatGPT subscription adapter, enabled by the server.
//! Audited Codex/OpenCode protocol parameters are pinned in native.rs.
//! Harness identifies itself honestly; no CLI bridge, proxy, or plaintext token fallback.
pub mod adapter;
pub mod auth;
pub mod keyring;
pub mod native;
pub mod oauth;
pub mod persistent;
pub mod quota;
pub mod session;
mod socket;
pub use adapter::{ChatGptConfig, ChatGptProvider};
pub use auth::{AuthError, AuthManager, OAuthTransport, TokenSet};
pub use keyring::{OsTokenKeyring, TokenKeyring};
pub use oauth::{AuthorizationAttempt, CodeExchange, OAuthConfig};

use harness_types::{PreparedRequest, ThinkingLevel};

/// Whether the model writes its programs as text in this request. Such a program is the only tool call of its answer.
pub fn writes_programs_as_text(request: &PreparedRequest) -> bool {
    request.provider_id.as_str() == "chatgpt" && request.thinking != ThinkingLevel::Persistent
}
