//! The files of a login: reading, importing and storing them.

use std::fs;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use super::AgyAccountError;
use crate::private_file;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ImportedAgyCredential {
    pub(super) access_token: String,
    pub(super) refresh_token: String,
    pub(super) token_type: String,
    pub(super) expiry: String,
    pub(super) auth_method: String,
    pub(super) unified: bool,
    pub(super) email: Option<String>,
}

pub(super) fn parse_imported_credentials(raw_json: &str) -> Result<ImportedAgyCredential, AgyAccountError> {
    let trimmed = raw_json.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() {
        return Err(AgyAccountError::InvalidArgument("The credentials JSON is empty".into()));
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| AgyAccountError::InvalidArgument(format!("The credentials are not valid JSON: {e}")))?;
    let Some(obj) = val.as_object() else {
        return Err(AgyAccountError::InvalidArgument("The credentials JSON must be an object".into()));
    };

    // Support both AGY native StoredToken ({ token: { ... }, auth_method, unified, id_token_email })
    // and CPA / flat OAuth exports ({ access_token, refresh_token, expired, email, type: "antigravity" }).
    let tok_obj = obj.get("token").and_then(Value::as_object).unwrap_or(obj);

    let access_token = tok_obj.get("access_token").and_then(Value::as_str).map(str::trim).unwrap_or("").to_owned();
    let refresh_token = tok_obj.get("refresh_token").and_then(Value::as_str).map(str::trim).unwrap_or("").to_owned();
    if refresh_token.is_empty() && access_token.is_empty() {
        return Err(AgyAccountError::InvalidArgument(
            "The credentials JSON has no refresh_token / access_token".into(),
        ));
    }
    let token_type = tok_obj
        .get("token_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Bearer")
        .to_owned();

    let expiry = tok_obj
        .get("expiry")
        .or_else(|| tok_obj.get("expired"))
        .or_else(|| obj.get("expiry"))
        .or_else(|| obj.get("expired"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let ts = obj.get("timestamp").and_then(Value::as_i64)?;
            let expires_in = obj.get("expires_in").and_then(Value::as_i64).unwrap_or(0);
            let exp_ms = ts.saturating_add(expires_in.saturating_mul(1000));
            chrono::DateTime::from_timestamp_millis(exp_ms).map(|dt| dt.to_rfc3339())
        })
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());

    let auth_method = obj
        .get("auth_method")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("consumer")
        .to_owned();

    // Only treat as unified (884354919052 client_id) when explicitly flagged unified: true.
    // CPA Antigravity exports use the standard 1071006060591 client_id -> antigravity-oauth-token.
    let unified = obj.get("unified").and_then(Value::as_bool).unwrap_or(false);

    let email = obj
        .get("id_token_email")
        .or_else(|| obj.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok(ImportedAgyCredential { access_token, refresh_token, token_type, expiry, auth_method, unified, email })
}

pub(super) fn write_imported_credentials_to_cli_dir(
    cli_dir: &Path,
    cred: &ImportedAgyCredential,
) -> Result<(), AgyAccountError> {
    let mut payload = json!({
        "token": {
            "access_token": cred.access_token,
            "token_type": cred.token_type,
            "refresh_token": cred.refresh_token,
            "expiry": cred.expiry,
        },
        "auth_method": cred.auth_method,
    });
    if cred.unified {
        payload["unified"] = json!(true);
    }
    if let Some(email) = cred.email.as_deref() {
        payload["id_token_email"] = json!(email);
    }
    let bytes = serde_json::to_vec(&payload)
        .map_err(|e| AgyAccountError::Storage(format!("serializing imported credential: {e}")))?;

    if cred.unified {
        private_file::write(&cli_dir.join("antigravity-oauth-token-unified"), &bytes)
            .map_err(|e| AgyAccountError::Storage(format!("writing unified token: {e}")))?;
        private_file::write(&cli_dir.join("antigravity-oauth-token-unified-session"), &[])
            .map_err(|e| AgyAccountError::Storage(format!("writing unified session marker: {e}")))?;
    } else {
        private_file::write(&cli_dir.join("antigravity-oauth-token"), &bytes)
            .map_err(|e| AgyAccountError::Storage(format!("writing oauth token: {e}")))?;
    }
    Ok(())
}

pub(super) struct SlotTokenInfo {
    pub(super) email: Option<String>,
}

pub(super) fn read_slot_token_info(dir: &Path) -> Option<SlotTokenInfo> {
    let cli_dir = dir.join("antigravity-cli");
    for name in ["antigravity-oauth-token-unified", "antigravity-oauth-token"] {
        let path = cli_dir.join(name);
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let has_token = val
            .get("token")
            .and_then(|t| {
                t.get("access_token")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| t.get("refresh_token").and_then(Value::as_str).filter(|s| !s.is_empty()))
            })
            .is_some()
            || val.get("access_token").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
            || val.get("refresh_token").and_then(Value::as_str).is_some_and(|s| !s.is_empty());
        if !has_token {
            continue;
        }
        let email = val
            .get("id_token_email")
            .and_then(Value::as_str)
            .or_else(|| val.get("email").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        return Some(SlotTokenInfo { email });
    }
    None
}

/// Puts the login in `staging` in place of the one in `target`. The old one stays until every file of the new one is
/// there.
pub(super) fn copy_credentials_into_slot(staging: &Path, target: &Path) -> Result<(), AgyAccountError> {
    let storage =
        |e: std::io::Error| AgyAccountError::Storage(format!("copying the login into {}: {e}", target.display()));
    let (from, to) = (staging.join("antigravity-cli"), target.join("antigravity-cli"));
    private_file::create_dir_all(&to).map_err(storage)?;
    let mut files = Vec::new();
    for entry in fs::read_dir(&from).map_err(storage)? {
        let entry = entry.map_err(storage)?;
        let name = entry.file_name();
        if entry.path().is_file() && !name.to_string_lossy().ends_with(".log") {
            files.push((entry.path(), to.join(name)));
        }
    }
    let marker = "antigravity-unified-session";
    if staging.join(marker).is_file() {
        files.push((staging.join(marker), target.join(marker)));
    }

    let incoming = |path: &Path| path.with_added_extension("new");
    let placed = files
        .iter()
        .try_for_each(|(from, to)| fs::copy(from, incoming(to)).map(drop))
        .and_then(|()| files.iter().try_for_each(|(_, to)| fs::rename(incoming(to), to)));
    if let Err(e) = placed {
        for (_, to) in &files {
            let _ = fs::remove_file(incoming(to));
        }
        return Err(storage(e));
    }
    // AGY must not find a token of the login before.
    for name in
        ["antigravity-oauth-token-unified", "antigravity-oauth-token-unified-session", "antigravity-oauth-token"]
    {
        let token = to.join(name);
        if !files.iter().any(|(_, to)| *to == token) {
            let _ = fs::remove_file(token);
        }
    }
    Ok(())
}

pub(super) fn move_dir_with_fallback(src: &Path, dst: &Path) -> Result<(), AgyAccountError> {
    for attempt in 0..5 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(_) if attempt < 4 => std::thread::sleep(Duration::from_millis(80)),
            Err(_) => break,
        }
    }
    copy_dir_recursive(src, dst).map_err(|e| AgyAccountError::Storage(format!("copying staging dir: {e}")))?;
    let _ = fs::remove_dir_all(src);
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    private_file::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

pub(super) fn cleanup_stale_staging_dirs(root: &Path, preserve: Option<&Path>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if preserve.is_some_and(|p| p == path) {
            continue;
        }
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("_staging-") {
            let _ = fs::remove_dir_all(path);
        }
    }
}
