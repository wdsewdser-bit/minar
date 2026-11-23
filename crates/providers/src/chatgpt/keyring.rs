//! 令牌只进 OS 密钥库；不回退明文文件或环境变量。
//! Tokens live only in the OS credential store; no plaintext-file or environment fallback.
//!
//! Windows 凭据单条上限 2560 字节，ChatGPT 令牌 JSON 约 2–4 KB，存不下：分段存进多条凭据。
//! 主条目存 "HCHUNK1:<段数>"，第 i 段存在 "<account>#<i>"，每段按 UTF-8 字节写入。
//! A Windows credential blob holds at most 2560 bytes; the token JSON is larger, so it is split
//! across several credentials. The main entry stores "HCHUNK1:<n>", part i lives at "<account>#<i>".
use super::auth::{AuthError, TokenSet};
pub trait TokenKeyring: Send + Sync + 'static {
    fn load(&self) -> Result<Option<TokenSet>, AuthError>;
    fn store(&self, tokens: &TokenSet) -> Result<(), AuthError>;
    fn delete(&self) -> Result<(), AuthError> {
        Err(AuthError::KeyringUnavailable)
    }
}

const SERVICE: &str = "harness.chatgpt.experimental";
const CHUNK_TAG: &str = "HCHUNK1:";
/// 每段字节数，留足余量低于 2560 / Per-part bytes, well under the 2560-byte blob limit.
const CHUNK_BYTES: usize = 2000;
/// 段数上限，防止损坏的头部让读取无限循环 / Upper bound on parts to reject corrupted headers.
const MAX_CHUNKS: usize = 32;

/// 把序列化后的令牌切成段 / Split serialized tokens into parts.
fn split_chunks(text: &str) -> Vec<&[u8]> {
    text.as_bytes().chunks(CHUNK_BYTES).collect()
}

/// 解析主条目里的段数 / Parse the part count stored in the main entry.
fn parse_header(raw: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(raw).ok()?;
    let n: usize = text.strip_prefix(CHUNK_TAG)?.parse().ok()?;
    (1..=MAX_CHUNKS).contains(&n).then_some(n)
}

/// 不支持的平台或未启用实验特性时安全失败。
/// Fail closed on unsupported platforms or when the experimental feature is off.
pub struct OsTokenKeyring {
    #[cfg(all(windows, feature = "chatgpt-experimental"))]
    account: String,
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
                account: account.to_owned(),
                entry: keyring::Entry::new(SERVICE, account).map_err(|_| AuthError::KeyringUnavailable)?,
            })
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            Err(AuthError::Disabled)
        }
    }
    #[cfg(all(windows, feature = "chatgpt-experimental"))]
    fn part(&self, i: usize) -> Result<keyring::Entry, AuthError> {
        keyring::Entry::new(SERVICE, &format!("{}#{i}", self.account)).map_err(|_| AuthError::KeyringUnavailable)
    }
    /// 删掉第 from 段起的旧段（缺失不算错）/ Delete stale parts from index `from` on.
    #[cfg(all(windows, feature = "chatgpt-experimental"))]
    fn delete_parts_from(&self, from: usize) -> Result<(), AuthError> {
        for i in from..MAX_CHUNKS {
            match self.part(i)?.delete_credential() {
                Ok(()) => {}
                Err(keyring::Error::NoEntry) => break,
                Err(_) => return Err(AuthError::KeyringUnavailable),
            }
        }
        Ok(())
    }
}
impl TokenKeyring for OsTokenKeyring {
    fn delete(&self) -> Result<(), AuthError> {
        #[cfg(all(windows, feature = "chatgpt-experimental"))]
        {
            self.delete_parts_from(0)?;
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
            let raw = match self.entry.get_secret() {
                Ok(raw) => raw,
                Err(keyring::Error::NoEntry) => return Ok(None),
                Err(_) => return Err(AuthError::KeyringUnavailable),
            };
            let text = match parse_header(&raw) {
                Some(n) => {
                    let mut bytes = Vec::new();
                    for i in 0..n {
                        bytes.extend(self.part(i)?.get_secret().map_err(|_| AuthError::KeyringUnavailable)?);
                    }
                    String::from_utf8(bytes).map_err(|_| AuthError::KeyringUnavailable)?
                }
                // 旧格式：整段用 set_password（UTF-16）写入 / Legacy single-entry UTF-16 value.
                None => self.entry.get_password().map_err(|_| AuthError::KeyringUnavailable)?,
            };
            serde_json::from_str(&text).map(Some).map_err(|_| AuthError::KeyringUnavailable)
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
            let parts = split_chunks(&text);
            if parts.len() > MAX_CHUNKS {
                return Err(AuthError::KeyringUnavailable);
            }
            // 先写各段，最后写头：中途失败时旧头仍指向完整的旧数据或被下次覆盖。
            for (i, chunk) in parts.iter().enumerate() {
                self.part(i)?.set_secret(chunk).map_err(|_| AuthError::KeyringUnavailable)?;
            }
            self.entry
                .set_secret(format!("{CHUNK_TAG}{}", parts.len()).as_bytes())
                .map_err(|_| AuthError::KeyringUnavailable)?;
            self.delete_parts_from(parts.len())
        }
        #[cfg(not(all(windows, feature = "chatgpt-experimental")))]
        {
            let _ = tokens;
            Err(AuthError::Disabled)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn splits_large_tokens_into_parts_under_blob_limit() {
        let text = "x".repeat(4_100);
        let parts = split_chunks(&text);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.len() <= CHUNK_BYTES && p.len() * 1 < 2560));
        assert_eq!(parts.concat(), text.as_bytes());
    }
    /// 真实写 Windows 凭据库：cargo test -p harness-providers --features chatgpt-experimental -- --ignored real_keyring
    #[cfg(all(windows, feature = "chatgpt-experimental"))]
    #[test]
    #[ignore]
    fn real_keyring_roundtrip_with_large_tokens() {
        let kr = OsTokenKeyring::new("harness-selftest-chunks").unwrap();
        let tokens: TokenSet = serde_json::from_value(serde_json::json!({
            "issuer": "https://auth.openai.com", "account_id": "acct-test",
            "access_token": "a".repeat(3_000), "refresh_token": "r".repeat(400), "expires_at_secs": 1
        })).unwrap();
        kr.store(&tokens).unwrap();
        let back = kr.load().unwrap().expect("stored");
        assert_eq!(back.access_token.len(), 3_000);
        let small: TokenSet = serde_json::from_value(serde_json::json!({
            "issuer": "i", "account_id": "a", "access_token": "t", "refresh_token": "r", "expires_at_secs": 1
        })).unwrap();
        kr.store(&small).unwrap();
        assert_eq!(kr.load().unwrap().unwrap().access_token, "t");
        kr.delete().unwrap();
        assert!(kr.load().unwrap().is_none());
    }
    #[test]
    fn header_parsing_rejects_garbage_and_out_of_range() {
        assert_eq!(parse_header(b"HCHUNK1:3"), Some(3));
        assert_eq!(parse_header(b"HCHUNK1:0"), None);
        assert_eq!(parse_header(b"HCHUNK1:999"), None);
        assert_eq!(parse_header(b"{\"issuer\":1}"), None);
    }
}
