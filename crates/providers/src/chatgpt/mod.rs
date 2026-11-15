//! 实验性 ChatGPT Adapter，默认关闭；不内置逆向端点或官方身份伪装。
//! Experimental ChatGPT adapter, disabled by default; no reverse-engineered endpoints or client impersonation.
//! SPEC 未定义 OAuth 注册参数；调用方须显式提供已获准的注册与传输。
//! SPEC omits OAuth registration parameters; callers must supply approved registration and transport.
pub mod adapter;
pub mod auth;
pub mod keyring;
pub mod oauth;
pub use adapter::{ChatGptConfig, ChatGptProvider};
pub use auth::{AuthError, AuthManager, OAuthTransport, TokenSet};
pub use keyring::{OsTokenKeyring, TokenKeyring};
pub use oauth::{AuthorizationAttempt, CodeExchange, OAuthConfig};
