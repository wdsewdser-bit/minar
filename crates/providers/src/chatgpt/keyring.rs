//! 令牌只进 OS 密钥库；不回退明文文件或环境变量。
//! Tokens live only in the OS credential store; no plaintext-file or environment fallback.
use super::auth::{AuthError, TokenSet};
pub trait TokenKeyring: Send + Sync + 'static {
    fn load(&self) -> Result<Option<TokenSet>, AuthError>;
    fn store(&self, tokens: &TokenSet) -> Result<(), AuthError>;
    fn delete(&self) -> Result<(), AuthError> {
        Err(AuthError::KeyringUnavailable)
    }
}
/// 不支持的平台或未启用实验特性时安全失败。
/// Fail closed on unsupported platforms or when the experimental feature is off.
pub struct OsTokenKeyring {
    #[cfg(all(windows, feature = "chatgpt-experimental"))]
    entry: keyring::Entry,
}
impl OsTokenKeyring {
    pub fn new(account: &str) -> Result<Self, AuthError> {
        if account.is_empty() {
            return Err(AuthError::InvalidConfig);
        }
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            Ok(Self {
                entry: keyring::Entry::new("harness.chatgpt.experimental", account)
                    .map_err(|_| AuthError::KeyringUnavailable)?,
            })
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            Err(AuthError::Disabled)
        }
    }
}
impl TokenKeyring for OsTokenKeyring {
    fn delete(&self) -> Result<(), AuthError> {
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            match self.entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(_) => Err(AuthError::KeyringUnavailable),
            }
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            Err(AuthError::Disabled)
        }
    }
    fn load(&self) -> Result<Option<TokenSet>, AuthError> {
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            match self.entry.get_password() {
                Ok(s) => serde_json::from_str(&s)
                    .map(Some)
                    .map_err(|_| AuthError::KeyringUnavailable),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(_) => Err(AuthError::KeyringUnavailable),
            }
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            Err(AuthError::Disabled)
        }
    }
    fn store(&self, tokens: &TokenSet) -> Result<(), AuthError> {
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            let text = serde_json::to_string(tokens).map_err(|_| AuthError::KeyringUnavailable)?;
            self.entry
                .set_password(&text)
                .map_err(|_| AuthError::KeyringUnavailable)
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            let _ = tokens;
            Err(AuthError::Disabled)
        }
    }
}
