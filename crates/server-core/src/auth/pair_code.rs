//! Pairing codes: the short code a person types, and the hash that is stored.

use super::digest;
use crate::{Error, Result};

const PAIR_DOMAIN: &[u8] = b"harness.pair-code.v1\0";

/// 短配对码字母表：Crockford base32，去掉易混的 I/L/O/U，32 个符号 / Crockford base32 without the confusable I/L/O/U.
pub const PAIR_CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// 手输短码：8 位、40 bit 熵、一次性、短期 / Typed short code: 8 chars, 40 bits, one-shot, short-lived.
pub fn random_pair_code() -> Result<String> {
    let mut raw = [0u8; 8];
    getrandom::getrandom(&mut raw).map_err(|_| Error::internal())?;
    Ok(raw.iter().map(|b| PAIR_CODE_ALPHABET[(b & 31) as usize] as char).collect())
}
/// 规范化手输短码：忽略分隔符与大小写，O 视作 0、I/L 视作 1 / Normalize a typed short code, ignoring dashes and case; O reads as 0, I/L as 1.
pub fn canonical_pair_code(input: &str) -> Option<String> {
    let mut out = String::with_capacity(8);
    for ch in input.chars() {
        if ch == '-' || ch == ' ' {
            continue;
        }
        if !ch.is_ascii() {
            return None;
        }
        let up = match ch.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            up => up,
        };
        if !PAIR_CODE_ALPHABET.contains(&(up as u8)) {
            return None;
        }
        out.push(up);
    }
    if out.len() == 8 {
        Some(out)
    } else {
        None
    }
}
/// 展示形式 XXXX-XXXX / Display form XXXX-XXXX.
pub fn format_pair_code(code: &str) -> String {
    match canonical_pair_code(code) {
        Some(c) => format!("{}-{}", &c[..4], &c[4..]),
        None => code.to_owned(),
    }
}
/// 短码按规范化形式哈希，长短码共用 pair_code 表 / Short codes hash over their canonical form.
pub(super) fn pair_hash(code: &str) -> String {
    canonical_pair_code(code).map_or_else(|| digest(PAIR_DOMAIN, code), |c| digest(PAIR_DOMAIN, &c))
}
