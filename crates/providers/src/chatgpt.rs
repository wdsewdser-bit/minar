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
