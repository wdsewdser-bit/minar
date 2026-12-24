//! Multi-account management for AGY Gateway (Antigravity CLI isolated `--gemini_dir` slots).
//!
//! Each account owns an isolated directory under `~/.harness/agy-accounts/<slot>/` and
//! authenticates with `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` so OAuth tokens and automatic
//! refreshes stay strictly isolated per account without touching the Windows Credential Manager.

mod credentials;
mod index;
mod login;
mod login_output;
mod rotation;

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use harness_types::ProviderError;
use serde_json::{json, Value};

use crate::private_file;
use credentials::{cleanup_stale_staging_dirs, copy_credentials_into_slot, move_dir_with_fallback};
use index::{all_accounts_unavailable_error, find_next_eligible_index, is_temporary_denial};
use login::{LoginKind, PendingLogin};

pub use index::{account_key_for_email, AgyAccountIndex, AgyAccountRecord, AgyCooldown, SelectedAgyAccount};
pub(crate) use rotation::{account_is_out_of_quota, AfterRefusal, AgyRotation};

const LAST_USED_PERSIST_INTERVAL_MS: i64 = 60_000;

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    let _ = getrandom::getrandom(&mut buf);
    let mut out = String::with_capacity(bytes * 2);
    for b in buf {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// The account folders of this Harness instance. The gateway is started with the same folder.
pub fn default_agy_accounts_root() -> PathBuf {
    accounts_root_in(|name| std::env::var_os(name))
}

fn accounts_root_in(var: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    match var("AGY_GW_ACCOUNTS_ROOT").filter(|root| !root.is_empty()) {
        Some(root) => root.into(),
        None => harness_process::harness_home_in(var).unwrap_or_else(|| ".harness".into()).join("agy-accounts"),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AgyAccountError {
    #[error("AGY account not found")]
    AccountNotFound,
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("no pending manual AGY login")]
    NoPendingManualLogin,
    #[error("AGY login failed: {0}")]
    LoginFailed(String),
    #[error("AGY account storage error: {0}")]
    Storage(String),
}

#[derive(Debug)]
enum AgyRotateOutcome {
    Rotated(SelectedAgyAccount),
    NoAlternate(ProviderError),
}

struct InnerState {
    index: AgyAccountIndex,
    login_state: String,
    pending: Option<PendingLogin>,
    last_persisted_used_ms: i64,
}

impl Default for InnerState {
    fn default() -> Self {
        Self {
            index: AgyAccountIndex::default(),
            login_state: "idle".to_owned(),
            pending: None,
            last_persisted_used_ms: 0,
        }
    }
}

pub struct AgyAccountSession {
    root: PathBuf,
    agy_bin: Option<PathBuf>,
    loaded: AtomicBool,
    next_login_id: AtomicU64,
    state: Mutex<InnerState>,
    /// Held while the index is written.
    saving: Mutex<()>,
}

impl Default for AgyAccountSession {
    fn default() -> Self {
        Self::with_root(default_agy_accounts_root(), None)
    }
}

impl AgyAccountSession {
    pub fn with_root(root: PathBuf, agy_bin: Option<PathBuf>) -> Self {
        Self {
            root,
            agy_bin,
            loaded: AtomicBool::new(false),
            next_login_id: AtomicU64::new(1),
            state: Mutex::new(InnerState::default()),
            saving: Mutex::new(()),
        }
    }

    pub fn accounts_root(&self) -> &Path {
        &self.root
    }

    fn resolve_bin(&self) -> PathBuf {
        crate::agy_bridge::resolve_agy_bin(self.agy_bin.as_deref())
    }

    fn index_path(&self) -> PathBuf {
        self.root.join("index.json")
    }

    fn ensure_loaded(&self) -> Result<(), AgyAccountError> {
        self.ensure_loaded_preserving(None)
    }

    /// Only a missing index means "no accounts". One that is there but cannot be used is an error:
    /// taken as empty, requests would run on the default login of the machine and the next save
    /// would replace the file. Until it loads the index stays empty and nothing may save it; the
    /// next call reads the file again.
    fn ensure_loaded_preserving(&self, preserve: Option<&Path>) -> Result<(), AgyAccountError> {
        if self.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut guard = self.state.lock().unwrap();
        if self.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        let path = self.index_path();
        match fs::read(&path) {
            Ok(raw) => {
                let mut parsed: AgyAccountIndex = serde_json::from_slice(&raw).map_err(|e| {
                    AgyAccountError::Storage(format!(
                        "{} is damaged; logging in again starts a new list and keeps this file: {e}",
                        path.display()
                    ))
                })?;
                // Prune records whose directory was manually deleted outside Minar.
                parsed.accounts.retain(|acc| self.root.join(&acc.slot).try_exists().unwrap_or(true));
                if parsed.active.as_deref().is_none_or(|k| !parsed.accounts.iter().any(|a| a.key == k)) {
                    parsed.active = parsed.accounts.first().map(|a| a.key.clone());
                }
                // Earlier versions asked for a new login after any 403.
                for acc in &mut parsed.accounts {
                    if acc.last_error.as_deref().is_some_and(is_temporary_denial) {
                        acc.needs_login = false;
                    }
                }
                guard.index = parsed;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(AgyAccountError::Storage(format!("reading {}: {e}", path.display())));
            }
        }
        // Best-effort cleanup of abandoned staging directories from previous runs.
        if guard.pending.is_none() {
            cleanup_stale_staging_dirs(&self.root, preserve);
        }
        self.loaded.store(true, Ordering::Release);
        Ok(())
    }

    /// Moves a damaged index aside, so that a login can start a new one. An index that cannot be
    /// read at all may still be fine and stays where it is.
    fn set_damaged_index_aside(&self) -> Result<(), AgyAccountError> {
        let path = self.index_path();
        let damaged = fs::read(&path).is_ok_and(|raw| serde_json::from_slice::<AgyAccountIndex>(&raw).is_err());
        if damaged {
            let kept = self.root.join(format!("index.json.damaged-{}", now_ms()));
            fs::rename(&path, kept).map_err(|e| AgyAccountError::Storage(format!("keeping damaged index: {e}")))?;
        }
        Ok(())
    }

    /// Writes the index as it is once the previous write is done, so that an older one never replaces a newer one.
    fn save(&self) -> Result<(), AgyAccountError> {
        let _saving = self.saving.lock().unwrap();
        private_file::create_dir_all(&self.root)
            .map_err(|e| AgyAccountError::Storage(format!("creating accounts root: {e}")))?;
        let payload = serde_json::to_vec_pretty(&self.state.lock().unwrap().index)
            .map_err(|e| AgyAccountError::Storage(format!("serializing index: {e}")))?;
        let tmp = self.root.join(format!("index.json.tmp.{}.{}", std::process::id(), random_hex(4)));
        private_file::write(&tmp, &payload).map_err(|e| AgyAccountError::Storage(format!("writing index tmp: {e}")))?;
        let dest = self.index_path();
        if let Err(err) = fs::rename(&tmp, &dest) {
            // Windows fallback if rename hits a transient lock.
            if private_file::write(&dest, &payload).is_ok() {
                let _ = fs::remove_file(&tmp);
            } else {
                let _ = fs::remove_file(&tmp);
                return Err(AgyAccountError::Storage(format!("committing index: {err}")));
            }
        }
        Ok(())
    }

    /// Saves what a request found out. The request goes on when that fails.
    fn save_quietly(&self) {
        if let Err(error) = self.save() {
            eprintln!("[agy-accounts] the state of an account is not saved: {error}");
        }
    }

    pub fn has_accounts(&self) -> bool {
        let unknown = self.ensure_loaded().is_err();
        let guard = self.state.lock().unwrap();
        unknown || !guard.index.accounts.is_empty()
    }

    /// The account the next request would use, without switching to it. Its quota is
    /// `AgyBridge::cached_usage_for(Some(&accounts.account_dir(&account.slot)))`. `Ok(None)` means
    /// the default login of the machine, as for `select_account`.
    pub fn current_account(&self) -> Result<Option<SelectedAgyAccount>, AgyAccountError> {
        self.ensure_loaded()?;
        let guard = self.state.lock().unwrap();
        Ok(guard.index.current(now_ms()).map(|current| guard.index.accounts[current].selected()))
    }

    /// Whether another account takes over once the current one runs out.
    pub fn can_rotate_to_another_account(&self) -> bool {
        if self.ensure_loaded().is_err() {
            return false;
        }
        let now = now_ms();
        let index = &self.state.lock().unwrap().index;
        index.auto_rotate
            && index.current(now).is_some_and(|i| find_next_eligible_index(&index.accounts, i, now).is_some())
    }

    /// The isolated login directory of an account.
    pub fn account_dir(&self, slot: &str) -> PathBuf {
        self.root.join(slot)
    }

    pub fn status(&self) -> Value {
        self.status_at(now_ms())
    }

    pub fn status_at(&self, now: i64) -> Value {
        let unusable = self.ensure_loaded().err();
        let guard = self.state.lock().unwrap();
        let active_key = guard.index.active.as_deref();
        let accounts: Vec<Value> = guard
            .index
            .accounts
            .iter()
            .map(|a| {
                let cd = a.active_cooldown(now);
                json!({
                    "key": a.key,
                    "slot": a.slot,
                    "email": a.email,
                    "active": active_key == Some(a.key.as_str()),
                    "added_at_ms": a.added_at_ms,
                    "last_used_at_ms": a.last_used_at_ms,
                    "needs_login": a.needs_login,
                    "cooldown_until": cd.map(|c| c.until),
                    "cooldown_estimated": cd.is_some_and(|c| c.estimated),
                    "last_error": a.last_error,
                })
            })
            .collect();
        let authorization_url = guard.pending.as_ref().and_then(|p| p.authorization_url.clone());
        let browser_opened_by_cli = guard.pending.as_ref().is_some_and(|p| p.kind == LoginKind::Browser);
        let plan_options = guard.pending.as_ref().map(|p| p.plan_options.clone()).unwrap_or_default();
        let plan_max = guard.pending.as_ref().and_then(|p| p.plan_max);
        let login_state = match unusable {
            Some(e) if guard.pending.is_none() => {
                format!("failed: 账号列表读取失败，原文件没有改动：{e}")
            }
            _ => guard.login_state.clone(),
        };
        json!({
            "logged_in": !guard.index.accounts.is_empty(),
            "active": guard.index.active,
            "auto_rotate": guard.index.auto_rotate,
            "login_state": login_state,
            "authorization_url": authorization_url,
            "browser_opened_by_cli": browser_opened_by_cli,
            "plan_options": plan_options,
            "plan_max": plan_max,
            "accounts_root": self.root.to_string_lossy(),
            "accounts": accounts,
        })
    }

    /// Select an eligible account for the next gateway request.
    /// Returns `Ok(None)` when no multi-account slots are configured (legacy global fallback).
    pub fn select_account(&self) -> Result<Option<SelectedAgyAccount>, ProviderError> {
        self.select_account_at(now_ms())
    }

    pub fn select_account_at(&self, now: i64) -> Result<Option<SelectedAgyAccount>, ProviderError> {
        self.ensure_loaded().map_err(|e| ProviderError::Transport { message: e.to_string(), retryable: true })?;
        let (selected, changed) = {
            let index = &mut self.state.lock().unwrap().index;
            let Some(current) = index.current(now) else { return Ok(None) };
            if !index.accounts[current].eligible(now) {
                return Err(index.unavailable(current, now));
            }
            let selected = index.accounts[current].selected();
            let before = index.active.replace(selected.key.clone());
            let changed = before.as_ref() != Some(&selected.key);
            (selected, changed)
        };
        if changed {
            self.save_quietly();
        }
        Ok(Some(selected))
    }

    pub fn record_success(&self, key: &str) {
        self.record_success_at(key, now_ms());
    }

    pub fn record_success_at(&self, key: &str, now: i64) {
        let _ = self.ensure_loaded();
        let should_persist = {
            let mut guard = self.state.lock().unwrap();
            let Some(acc) = guard.index.accounts.iter_mut().find(|a| a.key == key) else {
                return;
            };
            let state_cleared = acc.needs_login || acc.cooldown.is_some() || acc.last_error.is_some();
            acc.needs_login = false;
            acc.cooldown = None;
            acc.last_error = None;
            acc.last_used_at_ms = Some(now);
            let should_persist =
                state_cleared || now.saturating_sub(guard.last_persisted_used_ms) >= LAST_USED_PERSIST_INTERVAL_MS;
            if should_persist {
                guard.last_persisted_used_ms = now;
            }
            should_persist
        };
        if should_persist {
            self.save_quietly();
        }
    }

    fn handle_rate_limit(&self, failed_key: &str, reset_at_ms: Option<i64>, message: &str) -> AgyRotateOutcome {
        self.handle_rate_limit_at(failed_key, reset_at_ms, message, now_ms())
    }

    fn handle_rate_limit_at(
        &self,
        failed_key: &str,
        reset_at_ms: Option<i64>,
        message: &str,
        now: i64,
    ) -> AgyRotateOutcome {
        let _ = self.ensure_loaded();
        let outcome = {
            let index = &mut self.state.lock().unwrap().index;
            let Some(failed) = index.accounts.iter().position(|a| a.key == failed_key) else {
                return AgyRotateOutcome::NoAlternate(ProviderError::RateLimited {
                    message: message.to_owned(),
                    retry_after_ms: reset_at_ms.and_then(|at| at.checked_sub(now)).filter(|d| *d > 0).map(|d| d as u64),
                });
            };
            let account = &mut index.accounts[failed];
            let valid_reset = reset_at_ms.filter(|at| *at > now);
            account.cooldown = Some(AgyCooldown::from_reset(now, valid_reset, account.cooldown.as_ref()));
            account.last_error = Some(truncate_error(message));
            match index.rotate_from(failed, now) {
                Some(next) => AgyRotateOutcome::Rotated(next),
                None => AgyRotateOutcome::NoAlternate(index.unavailable(failed, now)),
            }
        };
        self.save_quietly();
        outcome
    }

    fn handle_auth_failure(&self, failed_key: &str, message: &str) -> AgyRotateOutcome {
        self.handle_auth_failure_at(failed_key, message, now_ms())
    }

    fn handle_auth_failure_at(&self, failed_key: &str, message: &str, now: i64) -> AgyRotateOutcome {
        let _ = self.ensure_loaded();
        let outcome = {
            let index = &mut self.state.lock().unwrap().index;
            let Some(failed) = index.accounts.iter().position(|a| a.key == failed_key) else {
                return AgyRotateOutcome::NoAlternate(ProviderError::AuthRequired { message: message.to_owned() });
            };
            let temporary = is_temporary_denial(message);
            index.accounts[failed].needs_login = !temporary;
            index.accounts[failed].last_error = Some(truncate_error(message));
            match index.rotate_from(failed, now) {
                Some(next) => {
                    if temporary {
                        // Only while another account takes over: with none left, this one still
                        // serves the requests it does have access to.
                        let account = &mut index.accounts[failed];
                        account.cooldown = Some(AgyCooldown::from_reset(now, None, account.cooldown.as_ref()));
                    }
                    AgyRotateOutcome::Rotated(next)
                }
                None if index.auto_rotate && !temporary => {
                    AgyRotateOutcome::NoAlternate(all_accounts_unavailable_error(&index.accounts, now))
                }
                None => AgyRotateOutcome::NoAlternate(ProviderError::AuthRequired { message: message.to_owned() }),
            }
        };
        self.save_quietly();
        outcome
    }

    pub fn switch_account(&self, key: &str) -> Result<Value, AgyAccountError> {
        self.ensure_loaded()?;
        {
            let mut guard = self.state.lock().unwrap();
            let Some(acc) = guard.index.accounts.iter_mut().find(|a| a.key == key) else {
                return Err(AgyAccountError::AccountNotFound);
            };
            // Manual switch clears cooldown and login mark so the user can explicitly retry this
            // account. A login that is really gone is marked again by that request.
            acc.needs_login = false;
            acc.cooldown = None;
            acc.last_error = None;
            guard.index.active = Some(key.to_owned());
        }
        self.save()?;
        Ok(self.status())
    }

    pub fn delete_account(&self, key: &str) -> Result<Value, AgyAccountError> {
        self.ensure_loaded()?;
        let slot_dir = {
            let mut guard = self.state.lock().unwrap();
            let Some(pos) = guard.index.accounts.iter().position(|a| a.key == key) else {
                return Err(AgyAccountError::AccountNotFound);
            };
            let removed = guard.index.accounts.remove(pos);
            if guard.index.active.as_deref() == Some(key) {
                guard.index.active = guard.index.accounts.first().map(|a| a.key.clone());
            }
            self.root.join(&removed.slot)
        };
        self.save()?;
        let _ = fs::remove_dir_all(&slot_dir);
        Ok(self.status())
    }

    pub fn set_auto_rotate(&self, enabled: bool) -> Result<Value, AgyAccountError> {
        self.ensure_loaded()?;
        self.state.lock().unwrap().index.auto_rotate = enabled;
        self.save()?;
        Ok(self.status())
    }

    /// Commit a populated staging directory into the persistent account index (deduplicating by email).
    pub(crate) fn commit_staging_dir(
        &self,
        login_id: Option<u64>,
        staging_dir: &Path,
        email: Option<String>,
        now: i64,
    ) -> Result<(), AgyAccountError> {
        if self.ensure_loaded_preserving(Some(staging_dir)).is_err() {
            self.set_damaged_index_aside()?;
            self.ensure_loaded_preserving(Some(staging_dir))?;
        }
        let normalized_email = email.map(|e| e.trim().to_owned()).filter(|e| !e.is_empty());

        let existing_slot = {
            let guard = self.state.lock().unwrap();
            if let Some(id) = login_id {
                if !guard.pending.as_ref().is_some_and(|p| p.id == id) {
                    let _ = fs::remove_dir_all(staging_dir);
                    return Ok(());
                }
            }
            normalized_email.as_deref().and_then(|em| {
                let target_key = account_key_for_email(em);
                guard
                    .index
                    .accounts
                    .iter()
                    .find(|a| a.key == target_key || a.email.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(em)))
                    .map(|a| (a.key.clone(), a.slot.clone()))
            })
        };

        let (key, slot) = if let Some((existing_key, existing_slot)) = existing_slot {
            let target_dir = self.root.join(&existing_slot);
            copy_credentials_into_slot(staging_dir, &target_dir)?;
            let _ = fs::remove_dir_all(staging_dir);
            (existing_key, existing_slot)
        } else {
            let slot = format!("acc-{}", random_hex(8));
            let target_dir = self.root.join(&slot);
            move_dir_with_fallback(staging_dir, &target_dir)?;
            let key = normalized_email.as_deref().map(account_key_for_email).unwrap_or_else(|| slot.clone());
            (key, slot)
        };

        {
            let mut guard = self.state.lock().unwrap();
            if let Some(existing) = guard.index.accounts.iter_mut().find(|a| a.key == key) {
                if normalized_email.is_some() {
                    existing.email = normalized_email;
                }
                existing.needs_login = false;
                existing.cooldown = None;
                existing.last_error = None;
            } else {
                guard.index.accounts.push(AgyAccountRecord {
                    key: key.clone(),
                    slot,
                    email: normalized_email,
                    added_at_ms: Some(now),
                    last_used_at_ms: None,
                    needs_login: false,
                    cooldown: None,
                    last_error: None,
                });
            }
            guard.index.active = Some(key);
            if let Some(id) = login_id {
                if guard.pending.as_ref().is_some_and(|p| p.id == id) {
                    guard.pending = None;
                }
            }
            guard.login_state = "complete".to_owned();
        }
        self.save()
    }
}

fn truncate_error(msg: &str) -> String {
    let trimmed = msg.trim();
    if trimmed.chars().count() <= 240 {
        trimmed.to_owned()
    } else {
        let head: String = trimmed.chars().take(240).collect();
        format!("{head}…")
    }
}

#[cfg(test)]
pub(crate) mod tests;
