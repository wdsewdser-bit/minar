//! Multi-account management for AGY Gateway (Antigravity CLI isolated `--gemini_dir` slots).
//!
//! Each account owns an isolated directory under `~/.harness/agy-accounts/<slot>/` and
//! authenticates with `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` so OAuth tokens and automatic
//! refreshes stay strictly isolated per account without touching the Windows Credential Manager.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use harness_types::ProviderError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const BROWSER_URL_WAIT: Duration = Duration::from_millis(1800);
const MANUAL_URL_WAIT: Duration = Duration::from_secs(6);
const LAST_USED_PERSIST_INTERVAL_MS: i64 = 60_000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn default_true() -> bool {
    true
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

pub fn default_agy_accounts_root() -> PathBuf {
    std::env::var_os("AGY_GW_ACCOUNTS_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(|home| PathBuf::from(home).join(".harness").join("agy-accounts"))
        })
        .unwrap_or_else(|| PathBuf::from(".harness").join("agy-accounts"))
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyCooldown {
    pub until: i64,
    pub estimated: bool,
    pub attempts: u8,
}

impl AgyCooldown {
    pub fn from_reset(now: i64, reset: Option<i64>, previous: Option<&Self>) -> Self {
        // Requests that were already running when the account hit its limit report it once more.
        // That is still the same round: keep the cooldown, or the reset time, that it started with.
        if let (None, Some(current)) = (reset, previous.filter(|c| c.until > now)) {
            return current.clone();
        }
        let attempts = if reset.is_some() {
            0
        } else {
            previous
                .filter(|c| c.estimated)
                .map_or(1, |c| c.attempts.saturating_add(1))
        };
        Self {
            until: reset.unwrap_or_else(|| now.saturating_add(crate::quota_backoff_ms(attempts))),
            estimated: reset.is_none(),
            attempts,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyAccountRecord {
    pub key: String,
    pub slot: String,
    pub email: Option<String>,
    #[serde(default)]
    pub added_at_ms: Option<i64>,
    #[serde(default)]
    pub last_used_at_ms: Option<i64>,
    #[serde(default)]
    pub needs_login: bool,
    #[serde(default)]
    pub cooldown: Option<AgyCooldown>,
    #[serde(default)]
    pub last_error: Option<String>,
}

impl AgyAccountRecord {
    pub fn active_cooldown(&self, now: i64) -> Option<&AgyCooldown> {
        self.cooldown.as_ref().filter(|c| c.until > now)
    }

    pub fn eligible(&self, now: i64) -> bool {
        !self.needs_login && self.active_cooldown(now).is_none()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgyAccountIndex {
    #[serde(default)]
    pub accounts: Vec<AgyAccountRecord>,
    #[serde(default)]
    pub active: Option<String>,
    #[serde(default = "default_true")]
    pub auto_rotate: bool,
}

impl Default for AgyAccountIndex {
    fn default() -> Self {
        Self {
            accounts: Vec::new(),
            active: None,
            auto_rotate: true,
        }
    }
}

impl AgyAccountIndex {
    /// Position of the account the next request would use. If none can serve it, the active one.
    fn current(&self, now: i64) -> Option<usize> {
        if self.accounts.is_empty() {
            return None;
        }
        let active = self
            .active
            .as_deref()
            .and_then(|k| self.accounts.iter().position(|a| a.key == k))
            .unwrap_or(0);
        if self.accounts[active].eligible(now) || !self.auto_rotate {
            return Some(active);
        }
        Some(find_next_eligible_index(&self.accounts, active, now).unwrap_or(active))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedAgyAccount {
    pub key: String,
    pub slot: String,
    pub email: Option<String>,
}

#[derive(Debug)]
pub enum AgyRotateOutcome {
    Rotated(SelectedAgyAccount),
    NoAlternate(ProviderError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoginKind {
    Browser,
    Manual,
}

struct PendingLogin {
    id: u64,
    kind: LoginKind,
    staging_dir: PathBuf,
    authorization_url: Option<String>,
    plan_options: Vec<String>,
    plan_max: Option<u32>,
    cancel: CancellationToken,
    stdin_tx: Option<mpsc::Sender<String>>,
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
                parsed
                    .accounts
                    .retain(|acc| self.root.join(&acc.slot).try_exists().unwrap_or(true));
                if parsed
                    .active
                    .as_deref()
                    .is_none_or(|k| !parsed.accounts.iter().any(|a| a.key == k))
                {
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
                return Err(AgyAccountError::Storage(format!(
                    "reading {}: {e}",
                    path.display()
                )));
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
        let damaged = fs::read(&path)
            .is_ok_and(|raw| serde_json::from_slice::<AgyAccountIndex>(&raw).is_err());
        if damaged {
            let kept = self.root.join(format!("index.json.damaged-{}", now_ms()));
            fs::rename(&path, kept)
                .map_err(|e| AgyAccountError::Storage(format!("keeping damaged index: {e}")))?;
        }
        Ok(())
    }

    fn save_index(&self, index: &AgyAccountIndex) -> Result<(), AgyAccountError> {
        fs::create_dir_all(&self.root)
            .map_err(|e| AgyAccountError::Storage(format!("creating accounts root: {e}")))?;
        let payload = serde_json::to_vec_pretty(index)
            .map_err(|e| AgyAccountError::Storage(format!("serializing index: {e}")))?;
        let tmp = self.root.join(format!(
            "index.json.tmp.{}.{}",
            std::process::id(),
            random_hex(4)
        ));
        fs::write(&tmp, &payload)
            .map_err(|e| AgyAccountError::Storage(format!("writing index tmp: {e}")))?;
        let dest = self.index_path();
        if let Err(err) = fs::rename(&tmp, &dest) {
            // Windows fallback if rename hits a transient lock.
            if fs::write(&dest, &payload).is_ok() {
                let _ = fs::remove_file(&tmp);
            } else {
                let _ = fs::remove_file(&tmp);
                return Err(AgyAccountError::Storage(format!("committing index: {err}")));
            }
        }
        Ok(())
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
        Ok(guard.index.current(now_ms()).map(|i| {
            let acc = &guard.index.accounts[i];
            SelectedAgyAccount {
                key: acc.key.clone(),
                slot: acc.slot.clone(),
                email: acc.email.clone(),
            }
        }))
    }

    /// Whether another account takes over once the current one runs out.
    pub fn can_rotate_to_another_account(&self) -> bool {
        if self.ensure_loaded().is_err() {
            return false;
        }
        let now = now_ms();
        let index = &self.state.lock().unwrap().index;
        index.auto_rotate
            && index
                .current(now)
                .is_some_and(|i| find_next_eligible_index(&index.accounts, i, now).is_some())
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
        let authorization_url = guard
            .pending
            .as_ref()
            .and_then(|p| p.authorization_url.clone());
        let browser_opened_by_cli = guard
            .pending
            .as_ref()
            .is_some_and(|p| p.kind == LoginKind::Browser);
        let plan_options = guard
            .pending
            .as_ref()
            .map(|p| p.plan_options.clone())
            .unwrap_or_default();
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
        self.ensure_loaded().map_err(|e| ProviderError::Transport {
            message: e.to_string(),
            retryable: true,
        })?;
        let (result, to_save) = {
            let mut guard = self.state.lock().unwrap();
            if guard.index.accounts.is_empty() {
                return Ok(None);
            }
            let active_idx = guard
                .index
                .active
                .as_deref()
                .and_then(|k| guard.index.accounts.iter().position(|a| a.key == k))
                .unwrap_or(0);

            if guard.index.accounts[active_idx].eligible(now) {
                let selected = {
                    let acc = &guard.index.accounts[active_idx];
                    SelectedAgyAccount {
                        key: acc.key.clone(),
                        slot: acc.slot.clone(),
                        email: acc.email.clone(),
                    }
                };
                let changed = guard.index.active.as_deref() != Some(selected.key.as_str());
                if changed {
                    guard.index.active = Some(selected.key.clone());
                }
                (
                    Ok(Some(selected)),
                    changed.then(|| guard.index.clone()),
                )
            } else if !guard.index.auto_rotate {
                let acc = &guard.index.accounts[active_idx];
                (Err(single_account_unavailable_error(acc, now)), None)
            } else if let Some(next_idx) = find_next_eligible_index(&guard.index.accounts, active_idx, now) {
                let selected = {
                    let acc = &guard.index.accounts[next_idx];
                    SelectedAgyAccount {
                        key: acc.key.clone(),
                        slot: acc.slot.clone(),
                        email: acc.email.clone(),
                    }
                };
                guard.index.active = Some(selected.key.clone());
                (Ok(Some(selected)), Some(guard.index.clone()))
            } else {
                (Err(all_accounts_unavailable_error(&guard.index.accounts, now)), None)
            }
        };
        if let Some(index) = to_save {
            let _ = self.save_index(&index);
        }
        result
    }

    pub fn record_success(&self, key: &str) {
        self.record_success_at(key, now_ms());
    }

    pub fn record_success_at(&self, key: &str, now: i64) {
        let _ = self.ensure_loaded();
        let to_save = {
            let mut guard = self.state.lock().unwrap();
            let Some(acc) = guard.index.accounts.iter_mut().find(|a| a.key == key) else {
                return;
            };
            let state_cleared = acc.needs_login || acc.cooldown.is_some() || acc.last_error.is_some();
            acc.needs_login = false;
            acc.cooldown = None;
            acc.last_error = None;
            acc.last_used_at_ms = Some(now);
            let should_persist = state_cleared
                || now.saturating_sub(guard.last_persisted_used_ms) >= LAST_USED_PERSIST_INTERVAL_MS;
            if should_persist {
                guard.last_persisted_used_ms = now;
                Some(guard.index.clone())
            } else {
                None
            }
        };
        if let Some(index) = to_save {
            let _ = self.save_index(&index);
        }
    }

    pub fn handle_rate_limit(
        &self,
        failed_key: &str,
        reset_at_ms: Option<i64>,
        message: &str,
    ) -> AgyRotateOutcome {
        self.handle_rate_limit_at(failed_key, reset_at_ms, message, now_ms())
    }

    pub fn handle_rate_limit_at(
        &self,
        failed_key: &str,
        reset_at_ms: Option<i64>,
        message: &str,
        now: i64,
    ) -> AgyRotateOutcome {
        let _ = self.ensure_loaded();
        let (outcome, to_save) = {
            let mut guard = self.state.lock().unwrap();
            let Some(idx) = guard.index.accounts.iter().position(|a| a.key == failed_key) else {
                return AgyRotateOutcome::NoAlternate(ProviderError::RateLimited {
                    message: message.to_owned(),
                    retry_after_ms: reset_at_ms.and_then(|at| at.checked_sub(now)).filter(|d| *d > 0).map(|d| d as u64),
                });
            };
            let valid_reset = reset_at_ms.filter(|at| *at > now);
            let cd = AgyCooldown::from_reset(now, valid_reset, guard.index.accounts[idx].cooldown.as_ref());
            guard.index.accounts[idx].cooldown = Some(cd.clone());
            guard.index.accounts[idx].last_error = Some(truncate_error(message));

            if guard.index.auto_rotate {
                if let Some(next_idx) = find_next_eligible_index(&guard.index.accounts, idx, now) {
                    let selected = {
                        let next = &guard.index.accounts[next_idx];
                        SelectedAgyAccount {
                            key: next.key.clone(),
                            slot: next.slot.clone(),
                            email: next.email.clone(),
                        }
                    };
                    guard.index.active = Some(selected.key.clone());
                    (AgyRotateOutcome::Rotated(selected), Some(guard.index.clone()))
                } else {
                    (
                        AgyRotateOutcome::NoAlternate(all_accounts_unavailable_error(&guard.index.accounts, now)),
                        Some(guard.index.clone()),
                    )
                }
            } else {
                let err = single_account_unavailable_error(&guard.index.accounts[idx], now);
                (AgyRotateOutcome::NoAlternate(err), Some(guard.index.clone()))
            }
        };
        if let Some(index) = to_save {
            let _ = self.save_index(&index);
        }
        outcome
    }

    pub fn handle_auth_failure(&self, failed_key: &str, message: &str) -> AgyRotateOutcome {
        self.handle_auth_failure_at(failed_key, message, now_ms())
    }

    pub fn handle_auth_failure_at(
        &self,
        failed_key: &str,
        message: &str,
        now: i64,
    ) -> AgyRotateOutcome {
        let _ = self.ensure_loaded();
        let (outcome, to_save) = {
            let mut guard = self.state.lock().unwrap();
            let Some(idx) = guard.index.accounts.iter().position(|a| a.key == failed_key) else {
                return AgyRotateOutcome::NoAlternate(ProviderError::AuthRequired {
                    message: message.to_owned(),
                });
            };
            let temporary = is_temporary_denial(message);
            guard.index.accounts[idx].needs_login = !temporary;
            guard.index.accounts[idx].last_error = Some(truncate_error(message));

            if guard.index.auto_rotate {
                if let Some(next_idx) = find_next_eligible_index(&guard.index.accounts, idx, now) {
                    if temporary {
                        // Only while another account takes over: with none left, this one still
                        // serves the requests it does have access to.
                        let previous = guard.index.accounts[idx].cooldown.as_ref();
                        let cooldown = AgyCooldown::from_reset(now, None, previous);
                        guard.index.accounts[idx].cooldown = Some(cooldown);
                    }
                    let selected = {
                        let next = &guard.index.accounts[next_idx];
                        SelectedAgyAccount {
                            key: next.key.clone(),
                            slot: next.slot.clone(),
                            email: next.email.clone(),
                        }
                    };
                    guard.index.active = Some(selected.key.clone());
                    (AgyRotateOutcome::Rotated(selected), Some(guard.index.clone()))
                } else if temporary {
                    (
                        AgyRotateOutcome::NoAlternate(ProviderError::AuthRequired {
                            message: message.to_owned(),
                        }),
                        Some(guard.index.clone()),
                    )
                } else {
                    (
                        AgyRotateOutcome::NoAlternate(all_accounts_unavailable_error(&guard.index.accounts, now)),
                        Some(guard.index.clone()),
                    )
                }
            } else {
                (
                    AgyRotateOutcome::NoAlternate(ProviderError::AuthRequired {
                        message: message.to_owned(),
                    }),
                    Some(guard.index.clone()),
                )
            }
        };
        if let Some(index) = to_save {
            let _ = self.save_index(&index);
        }
        outcome
    }

    pub fn switch_account(&self, key: &str) -> Result<Value, AgyAccountError> {
        self.ensure_loaded()?;
        let index = {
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
            guard.index.clone()
        };
        self.save_index(&index)?;
        Ok(self.status())
    }

    pub fn delete_account(&self, key: &str) -> Result<Value, AgyAccountError> {
        self.ensure_loaded()?;
        let (slot_dir, index) = {
            let mut guard = self.state.lock().unwrap();
            let Some(pos) = guard.index.accounts.iter().position(|a| a.key == key) else {
                return Err(AgyAccountError::AccountNotFound);
            };
            let removed = guard.index.accounts.remove(pos);
            if guard.index.active.as_deref() == Some(key) {
                guard.index.active = guard.index.accounts.first().map(|a| a.key.clone());
            }
            (self.root.join(&removed.slot), guard.index.clone())
        };
        self.save_index(&index)?;
        let _ = fs::remove_dir_all(&slot_dir);
        Ok(self.status())
    }

    pub fn set_auto_rotate(&self, enabled: bool) -> Result<Value, AgyAccountError> {
        self.ensure_loaded()?;
        let index = {
            let mut guard = self.state.lock().unwrap();
            guard.index.auto_rotate = enabled;
            guard.index.clone()
        };
        self.save_index(&index)?;
        Ok(self.status())
    }

    pub fn cancel_login(&self) -> Value {
        let _ = self.ensure_loaded();
        let old = {
            let mut guard = self.state.lock().unwrap();
            guard.login_state = "idle".to_owned();
            guard.pending.take()
        };
        if let Some(pending) = old {
            pending.cancel.cancel();
            let _ = fs::remove_dir_all(&pending.staging_dir);
        }
        self.status()
    }

    pub async fn browser_begin(self: &Arc<Self>) -> Result<Value, AgyAccountError> {
        self.begin_login(LoginKind::Browser).await
    }

    pub async fn manual_begin(self: &Arc<Self>) -> Result<Value, AgyAccountError> {
        self.begin_login(LoginKind::Manual).await
    }

    /// Import an exported CPA or AGY OAuth credential JSON into an isolated slot after validating it with `agy login --status`.
    pub async fn import_credentials(
        self: &Arc<Self>,
        raw_json: &str,
    ) -> Result<Value, AgyAccountError> {
        // An unusable index is dealt with once there are credentials to store.
        let _ = self.ensure_loaded();
        let parsed = parse_imported_credentials(raw_json)?;

        fs::create_dir_all(&self.root)
            .map_err(|e| AgyAccountError::Storage(format!("creating accounts root: {e}")))?;
        let staging_dir = self.root.join(format!("_staging-{}", random_hex(8)));
        let cli_dir = staging_dir.join("antigravity-cli");
        fs::create_dir_all(&cli_dir)
            .map_err(|e| AgyAccountError::Storage(format!("creating staging cli dir: {e}")))?;

        let write_res = write_imported_credentials_to_cli_dir(&cli_dir, &parsed);
        if let Err(err) = write_res {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }

        let probe_res = self.verify_slot_credentials(&staging_dir).await;
        let verified_email = match probe_res {
            Ok(email) => email.or(parsed.email),
            Err(err) => {
                let _ = fs::remove_dir_all(&staging_dir);
                return Err(err);
            }
        };

        if let Err(err) = self.commit_staging_dir(None, &staging_dir, verified_email, now_ms()) {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err);
        }
        Ok(self.status())
    }

    async fn verify_slot_credentials(
        &self,
        dir: &Path,
    ) -> Result<Option<String>, AgyAccountError> {
        let agy_bin = self.resolve_bin();
        let mut std_cmd = harness_process::command(&agy_bin);
        std_cmd
            .arg(format!("--gemini_dir={}", dir.display()))
            .arg("login")
            .arg("--status")
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = tokio::time::timeout(
            Duration::from_secs(20),
            tokio::process::Command::from(std_cmd).output(),
        )
        .await
        .map_err(|_| AgyAccountError::LoginFailed("校验 AGY 凭证超时（20 秒）".into()))?
        .map_err(|e| {
            AgyAccountError::LoginFailed(format!("无法启动 agy 校验凭证 ({}): {e}", agy_bin.display()))
        })?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{stdout}
{stderr}");
        if !output.status.success() {
            let detail = combined
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("凭证无效或已过期");
            return Err(AgyAccountError::LoginFailed(format!(
                "AGY 凭证校验失败: {}",
                truncate_error(detail)
            )));
        }
        Ok(combined.lines().find_map(extract_logged_in_email))
    }

    pub async fn submit_code(&self, code: &str) -> Result<Value, AgyAccountError> {
        let _ = self.ensure_loaded();
        let trimmed = code.trim();
        if trimmed.is_empty() {
            return Err(AgyAccountError::InvalidArgument(
                "authorization code is empty".into(),
            ));
        }
        let tx = {
            let mut guard = self.state.lock().unwrap();
            let waiting_plan = guard.login_state == "pending_plan";
            let tx = guard
                .pending
                .as_ref()
                .filter(|p| waiting_plan || p.kind == LoginKind::Manual)
                .and_then(|p| p.stdin_tx.clone());
            if waiting_plan && tx.is_some() {
                if let Some(p) = guard.pending.as_mut() {
                    p.plan_options.clear();
                    p.plan_max = None;
                    guard.login_state = match p.kind {
                        LoginKind::Browser => "pending_browser".to_owned(),
                        LoginKind::Manual => "pending_manual".to_owned(),
                    };
                }
            }
            tx
        }
        .ok_or(AgyAccountError::NoPendingManualLogin)?;

        tx.send(trimmed.to_owned())
            .await
            .map_err(|_| AgyAccountError::NoPendingManualLogin)?;
        Ok(self.status())
    }

    async fn begin_login(self: &Arc<Self>, kind: LoginKind) -> Result<Value, AgyAccountError> {
        let _ = self.ensure_loaded();
        fs::create_dir_all(&self.root)
            .map_err(|e| AgyAccountError::Storage(format!("creating accounts root: {e}")))?;

        // Cancel any previous in-flight login first.
        if let Some(prev) = self.state.lock().unwrap().pending.take() {
            prev.cancel.cancel();
            let _ = fs::remove_dir_all(&prev.staging_dir);
        }

        let login_id = self.next_login_id.fetch_add(1, Ordering::Relaxed);
        let staging_dir = self.root.join(format!("_staging-{}", random_hex(8)));
        fs::create_dir_all(&staging_dir)
            .map_err(|e| AgyAccountError::Storage(format!("creating staging dir: {e}")))?;

        let agy_bin = self.resolve_bin();
        let mut std_cmd = harness_process::command(&agy_bin);
        std_cmd.arg(format!("--gemini_dir={}", staging_dir.display()));
        std_cmd.arg("login");
        if kind == LoginKind::Manual {
            std_cmd.arg("--no-browser");
        }
        std_cmd.env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1");
        std_cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = tokio::process::Command::from(std_cmd).spawn().map_err(|e| {
            let _ = fs::remove_dir_all(&staging_dir);
            AgyAccountError::LoginFailed(format!(
                "failed to spawn agy ({}): {e}",
                agy_bin.display()
            ))
        })?;

        let cancel = CancellationToken::new();
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(4);

        if let Some(mut child_stdin) = child.stdin.take() {
            tokio::spawn(async move {
                while let Some(code) = stdin_rx.recv().await {
                    let line = format!("{code}\n");
                    if child_stdin.write_all(line.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = child_stdin.flush().await;
                }
            });
        }

        let state_label = match kind {
            LoginKind::Browser => "pending_browser",
            LoginKind::Manual => "pending_manual",
        };
        {
            let mut guard = self.state.lock().unwrap();
            guard.login_state = state_label.to_owned();
            guard.pending = Some(PendingLogin {
                id: login_id,
                kind,
                staging_dir: staging_dir.clone(),
                authorization_url: None,
                plan_options: Vec::new(),
                plan_max: None,
                cancel: cancel.clone(),
                stdin_tx: Some(stdin_tx.clone()),
            });
        }

        let (url_tx, url_rx) = oneshot::channel::<String>();
        let url_tx = Arc::new(Mutex::new(Some(url_tx)));
        let parsed_email = Arc::new(Mutex::new(None::<String>));
        let output_tail = Arc::new(Mutex::new(String::new()));
        let seen_plan_options = Arc::new(Mutex::new(Vec::<String>::new()));

        let spawn_reader = |mut reader: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
                            session: Arc<AgyAccountSession>,
                            url_tx: Arc<Mutex<Option<oneshot::Sender<String>>>>,
                            parsed_email: Arc<Mutex<Option<String>>>,
                            output_tail: Arc<Mutex<String>>,
                            seen_plan_options: Arc<Mutex<Vec<String>>>,
                            stdin_tx: mpsc::Sender<String>| {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let mut pending = String::new();
                let handle_line = |line: &str| {
                    {
                        let mut tail = output_tail.lock().unwrap();
                        if tail.len() < 4096 {
                            if !tail.is_empty() {
                                tail.push('\n');
                            }
                            tail.push_str(line);
                        }
                    }
                    if let Some(url) = extract_oauth_url(line) {
                        {
                            let mut guard = session.state.lock().unwrap();
                            if let Some(p) = guard.pending.as_mut().filter(|p| p.id == login_id) {
                                if p.authorization_url.is_none() {
                                    p.authorization_url = Some(url.clone());
                                }
                            }
                        }
                        if let Some(tx) = url_tx.lock().unwrap().take() {
                            let _ = tx.send(url);
                        }
                    }
                    if let Some(email) = extract_logged_in_email(line) {
                        let mut slot = parsed_email.lock().unwrap();
                        if slot.is_none() {
                            *slot = Some(email);
                        }
                    }
                    if let Some(opt) = parse_plan_option_line(line) {
                        let mut opts = seen_plan_options.lock().unwrap();
                        if !opts.contains(&opt) {
                            opts.push(opt);
                        }
                    }
                };
                loop {
                    match reader.read(&mut buf).await {
                        Ok(0) => {
                            let rem = pending.trim_end_matches('\r');
                            if !rem.is_empty() {
                                handle_line(rem);
                            }
                            break;
                        }
                        Ok(n) => {
                            pending.push_str(&String::from_utf8_lossy(&buf[..n]));
                            while let Some(nl) = pending.find('\n') {
                                let line = pending[..nl].trim_end_matches('\r').to_owned();
                                pending.drain(..=nl);
                                handle_line(&line);
                                if let Some(max_plans) = parse_plan_number_prompt(&line) {
                                    if max_plans == 1 {
                                        let _ = stdin_tx.try_send("1".to_owned());
                                    } else if max_plans > 1 {
                                        let opts = seen_plan_options.lock().unwrap().clone();
                                        let mut guard = session.state.lock().unwrap();
                                        if let Some(p) =
                                            guard.pending.as_mut().filter(|p| p.id == login_id)
                                        {
                                            p.plan_options = opts;
                                            p.plan_max = Some(max_plans);
                                            guard.login_state = "pending_plan".to_owned();
                                        }
                                    }
                                }
                            }
                            // Handle interactive prompts printed without a trailing newline
                            // (e.g. "Enter plan number (1-1, or q to cancel): ").
                            if let Some(max_plans) = parse_plan_number_prompt(&pending) {
                                let prompt_text = pending.trim_end_matches('\r').to_owned();
                                pending.clear();
                                handle_line(&prompt_text);
                                if max_plans == 1 {
                                    let _ = stdin_tx.try_send("1".to_owned());
                                } else if max_plans > 1 {
                                    let opts = seen_plan_options.lock().unwrap().clone();
                                    let mut guard = session.state.lock().unwrap();
                                    if let Some(p) =
                                        guard.pending.as_mut().filter(|p| p.id == login_id)
                                    {
                                        p.plan_options = opts;
                                        p.plan_max = Some(max_plans);
                                        guard.login_state = "pending_plan".to_owned();
                                    }
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let mut reader_tasks = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            reader_tasks.push(spawn_reader(
                Box::new(stdout),
                Arc::clone(self),
                Arc::clone(&url_tx),
                Arc::clone(&parsed_email),
                Arc::clone(&output_tail),
                Arc::clone(&seen_plan_options),
                stdin_tx.clone(),
            ));
        }
        if let Some(stderr) = child.stderr.take() {
            reader_tasks.push(spawn_reader(
                Box::new(stderr),
                Arc::clone(self),
                Arc::clone(&url_tx),
                Arc::clone(&parsed_email),
                Arc::clone(&output_tail),
                Arc::clone(&seen_plan_options),
                stdin_tx.clone(),
            ));
        }
        drop(stdin_tx);

        let session_bg = Arc::clone(self);
        let staging_bg = staging_dir.clone();
        let cancel_bg = cancel.clone();
        let email_bg = Arc::clone(&parsed_email);
        let tail_bg = Arc::clone(&output_tail);
        tokio::spawn(async move {
            let pid = child.id();
            let wait_res = tokio::select! {
                biased;
                _ = cancel_bg.cancelled() => {
                    terminate_child(&mut child, pid).await;
                    Err("cancelled".to_owned())
                }
                _ = tokio::time::sleep(LOGIN_TIMEOUT) => {
                    terminate_child(&mut child, pid).await;
                    Err("登录超时（5 分钟）".to_owned())
                }
                status = child.wait() => {
                    match status {
                        Ok(s) if s.success() => Ok(()),
                        Ok(s) => {
                            let tail = tail_bg.lock().unwrap().clone();
                            let detail = tail.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
                            Err(if detail.is_empty() {
                                format!("agy login 退出异常 ({s})")
                            } else {
                                format!("agy login 失败: {detail}")
                            })
                        }
                        Err(e) => Err(format!("等待 agy login 失败: {e}")),
                    }
                }
            };

            for t in reader_tasks {
                let _ = tokio::time::timeout(Duration::from_millis(500), t).await;
            }

            match wait_res {
                Ok(()) => {
                    let hint_email = email_bg.lock().unwrap().clone();
                    match session_bg.finalize_staging_login(login_id, &staging_bg, hint_email).await {
                        Ok(()) => {}
                        Err(err) => {
                            let _ = fs::remove_dir_all(&staging_bg);
                            session_bg.finish_login_error(login_id, format!("failed: {err}"));
                        }
                    }
                }
                Err(reason) => {
                    let _ = fs::remove_dir_all(&staging_bg);
                    if reason == "cancelled" {
                        let mut guard = session_bg.state.lock().unwrap();
                        if guard.pending.as_ref().is_some_and(|p| p.id == login_id) {
                            guard.pending = None;
                            guard.login_state = "idle".to_owned();
                        }
                    } else {
                        session_bg.finish_login_error(login_id, format!("failed: {reason}"));
                    }
                }
            }
        });

        let wait_limit = match kind {
            LoginKind::Browser => BROWSER_URL_WAIT,
            LoginKind::Manual => MANUAL_URL_WAIT,
        };
        let captured_url = tokio::time::timeout(wait_limit, url_rx).await.ok().and_then(|r| r.ok());

        let (current_state, fallback_url) = {
            let guard = self.state.lock().unwrap();
            let url = guard
                .pending
                .as_ref()
                .filter(|p| p.id == login_id)
                .and_then(|p| p.authorization_url.clone());
            (guard.login_state.clone(), url)
        };
        let auth_url = captured_url.or(fallback_url);

        if kind == LoginKind::Manual && auth_url.is_none() && current_state.starts_with("failed:") {
            return Err(AgyAccountError::LoginFailed(current_state));
        }

        Ok(json!({
            "method": if kind == LoginKind::Browser { "browser" } else { "manual" },
            "login_state": current_state,
            "authorization_url": auth_url,
            "browser_opened_by_cli": kind == LoginKind::Browser,
        }))
    }

    fn finish_login_error(&self, login_id: u64, state_msg: String) {
        let mut guard = self.state.lock().unwrap();
        if guard.pending.as_ref().is_some_and(|p| p.id == login_id) {
            guard.pending = None;
            guard.login_state = state_msg;
        }
    }

    async fn finalize_staging_login(
        &self,
        login_id: u64,
        staging_dir: &Path,
        hint_email: Option<String>,
    ) -> Result<(), AgyAccountError> {
        let token_info = read_slot_token_info(staging_dir).ok_or_else(|| {
            AgyAccountError::LoginFailed(
                "未在隔离目录中找到 AGY OAuth 凭据文件（antigravity-oauth-token）".into(),
            )
        })?;
        let mut email = token_info.email.or(hint_email);
        if email.is_none() {
            email = self.probe_login_status_email(staging_dir).await;
        }
        self.commit_staging_dir(Some(login_id), staging_dir, email, now_ms())
    }

    async fn probe_login_status_email(&self, dir: &Path) -> Option<String> {
        let agy_bin = self.resolve_bin();
        let mut std_cmd = harness_process::command(&agy_bin);
        std_cmd
            .arg(format!("--gemini_dir={}", dir.display()))
            .arg("login")
            .arg("--status")
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::process::Command::from(std_cmd).output(),
        )
        .await
        .ok()?
        .ok()?;
        let combined = format!(
            "{}
{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        combined.lines().find_map(extract_logged_in_email)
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
        let normalized_email = email
            .map(|e| e.trim().to_owned())
            .filter(|e| !e.is_empty());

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
                    .find(|a| {
                        a.key == target_key
                            || a.email
                                .as_deref()
                                .is_some_and(|e| e.eq_ignore_ascii_case(em))
                    })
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
            let key = normalized_email
                .as_deref()
                .map(account_key_for_email)
                .unwrap_or_else(|| slot.clone());
            (key, slot)
        };

        let index = {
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
            guard.index.clone()
        };

        self.save_index(&index)?;
        Ok(())
    }
}

pub fn account_key_for_email(email: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"agy-account:");
    hasher.update(email.trim().to_ascii_lowercase().as_bytes());
    hasher.finalize().to_hex()[..32].to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ImportedAgyCredential {
    access_token: String,
    refresh_token: String,
    token_type: String,
    expiry: String,
    auth_method: String,
    unified: bool,
    email: Option<String>,
}

fn parse_imported_credentials(raw_json: &str) -> Result<ImportedAgyCredential, AgyAccountError> {
    let trimmed = raw_json.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() {
        return Err(AgyAccountError::InvalidArgument(
            "凭证 JSON 为空".into(),
        ));
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| AgyAccountError::InvalidArgument(format!("凭证 JSON 格式错误: {e}")))?;
    let Some(obj) = val.as_object() else {
        return Err(AgyAccountError::InvalidArgument(
            "凭证 JSON 顶层必须是对象".into(),
        ));
    };

    // Support both AGY native StoredToken ({ token: { ... }, auth_method, unified, id_token_email })
    // and CPA / flat OAuth exports ({ access_token, refresh_token, expired, email, type: "antigravity" }).
    let tok_obj = obj
        .get("token")
        .and_then(Value::as_object)
        .unwrap_or(obj);

    let access_token = tok_obj
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let refresh_token = tok_obj
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if refresh_token.is_empty() && access_token.is_empty() {
        return Err(AgyAccountError::InvalidArgument(
            "凭证 JSON 缺少 refresh_token / access_token".into(),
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

    Ok(ImportedAgyCredential {
        access_token,
        refresh_token,
        token_type,
        expiry,
        auth_method,
        unified,
        email,
    })
}

fn write_imported_credentials_to_cli_dir(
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
        fs::write(cli_dir.join("antigravity-oauth-token-unified"), bytes)
            .map_err(|e| AgyAccountError::Storage(format!("writing unified token: {e}")))?;
        fs::write(cli_dir.join("antigravity-oauth-token-unified-session"), [])
            .map_err(|e| AgyAccountError::Storage(format!("writing unified session marker: {e}")))?;
    } else {
        fs::write(cli_dir.join("antigravity-oauth-token"), bytes)
            .map_err(|e| AgyAccountError::Storage(format!("writing oauth token: {e}")))?;
    }
    Ok(())
}

struct SlotTokenInfo {
    email: Option<String>,
}

fn read_slot_token_info(dir: &Path) -> Option<SlotTokenInfo> {
    let cli_dir = dir.join("antigravity-cli");
    for name in [
        "antigravity-oauth-token-unified",
        "antigravity-oauth-token",
    ] {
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
                    .or_else(|| {
                        t.get("refresh_token")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
            })
            .is_some()
            || val
                .get("access_token")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            || val
                .get("refresh_token")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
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

fn copy_credentials_into_slot(staging: &Path, target: &Path) -> Result<(), AgyAccountError> {
    let target_cli = target.join("antigravity-cli");
    fs::create_dir_all(&target_cli)
        .map_err(|e| AgyAccountError::Storage(format!("creating slot cli dir: {e}")))?;
    // Remove stale token files so only the newly minted credentials remain.
    for old_name in [
        "antigravity-oauth-token-unified",
        "antigravity-oauth-token-unified-session",
        "antigravity-oauth-token",
    ] {
        let _ = fs::remove_file(target_cli.join(old_name));
    }
    let marker = staging.join("antigravity-unified-session");
    if marker.is_file() {
        let _ = fs::copy(&marker, target.join("antigravity-unified-session"));
    }
    let src_cli = staging.join("antigravity-cli");
    if let Ok(entries) = fs::read_dir(&src_cli) {
        for entry in entries.flatten() {
            let src = entry.path();
            if !src.is_file() {
                continue;
            }
            let name = entry.file_name();
            if name.to_string_lossy().ends_with(".log") {
                continue;
            }
            fs::copy(&src, target_cli.join(&name)).map_err(|e| {
                AgyAccountError::Storage(format!(
                    "copying credential file {}: {e}",
                    name.to_string_lossy()
                ))
            })?;
        }
    }
    Ok(())
}

fn move_dir_with_fallback(src: &Path, dst: &Path) -> Result<(), AgyAccountError> {
    for attempt in 0..5 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(_) if attempt < 4 => std::thread::sleep(Duration::from_millis(80)),
            Err(_) => break,
        }
    }
    copy_dir_recursive(src, dst)
        .map_err(|e| AgyAccountError::Storage(format!("copying staging dir: {e}")))?;
    let _ = fs::remove_dir_all(src);
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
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

fn cleanup_stale_staging_dirs(root: &Path, preserve: Option<&Path>) {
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

async fn terminate_child(child: &mut tokio::process::Child, pid: Option<u32>) {
    if let Some(pid) = pid {
        let _ = tokio::task::spawn_blocking(move || harness_process::kill_process_tree(pid)).await;
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

fn find_next_eligible_index(accounts: &[AgyAccountRecord], start_idx: usize, now: i64) -> Option<usize> {
    let len = accounts.len();
    if len <= 1 {
        return None;
    }
    for step in 1..len {
        let idx = (start_idx + step) % len;
        if accounts[idx].eligible(now) {
            return Some(idx);
        }
    }
    None
}

/// Whether a rejected request may work again without the user doing anything: a 403 can be about one
/// model or a passing policy decision. A dead login (401) and the reasons listed here are not.
fn is_temporary_denial(message: &str) -> bool {
    let denied = ["HTTP 403", "code 403", "PERMISSION_DENIED"];
    let lasting = [
        "UNAUTHENTICATED",
        "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
        "ACCOUNT_STATE_INVALID",
        "USER_BLOCKED_BY_ADMIN",
        "CONSUMER_SUSPENDED",
    ];
    denied.iter().any(|s| message.contains(s)) && !lasting.iter().any(|s| message.contains(s))
}

fn single_account_unavailable_error(acc: &AgyAccountRecord, now: i64) -> ProviderError {
    let who = acc.email.as_deref().unwrap_or(acc.slot.as_str());
    if acc.needs_login {
        return ProviderError::AuthRequired {
            message: format!("AGY account {who} requires re-login"),
        };
    }
    if let Some(cd) = acc.active_cooldown(now) {
        let at = chrono::DateTime::from_timestamp_millis(cd.until)
            .map(|t| t.to_rfc3339())
            .unwrap_or_else(|| cd.until.to_string());
        return ProviderError::RateLimited {
            message: format!(
                "AGY account {who} is cooling down until {at}{}",
                if cd.estimated { " (local estimate)" } else { "" }
            ),
            retry_after_ms: Some((cd.until - now).max(0) as u64),
        };
    }
    ProviderError::AuthRequired {
        message: format!("AGY account {who} is unavailable"),
    }
}

fn all_accounts_unavailable_error(accounts: &[AgyAccountRecord], now: i64) -> ProviderError {
    let earliest = accounts
        .iter()
        .filter(|a| !a.needs_login)
        .filter_map(|a| a.active_cooldown(now))
        .min_by_key(|c| c.until);
    if let Some(recovery) = earliest {
        let at = chrono::DateTime::from_timestamp_millis(recovery.until)
            .map(|t| t.to_rfc3339())
            .unwrap_or_else(|| recovery.until.to_string());
        ProviderError::RateLimited {
            message: format!(
                "All AGY accounts are cooling down; earliest recovery {at}{}",
                if recovery.estimated { " (local estimate)" } else { "" }
            ),
            retry_after_ms: Some((recovery.until - now).max(0) as u64),
        }
    } else {
        ProviderError::AuthRequired {
            message: "All AGY accounts require re-login".to_owned(),
        }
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

pub(crate) fn extract_oauth_url(line: &str) -> Option<String> {
    let start = line.find("https://accounts.google.com/")?;
    let tail = &line[start..];
    let end = tail
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')'))
        .unwrap_or(tail.len());
    let candidate = tail[..end].trim_end_matches(['.', ',', ';']);
    if candidate.len() > "https://accounts.google.com/".len() {
        Some(candidate.to_owned())
    } else {
        None
    }
}

pub(crate) fn extract_logged_in_email(line: &str) -> Option<String> {
    for prefix in [
        "Logged in as ",
        "authenticated successfully as ",
        "Authenticated as ",
        "Signed in as ",
        "Signed in (",
        "Select a plan for ",
    ] {
        if let Some(pos) = line.find(prefix) {
            let rest = line[pos + prefix.len()..].trim();
            let token = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c| matches!(c, '.' | ',' | ';' | ':' | '"' | '\'' | ')' | '('));
            if token.contains('@') && token.len() >= 3 {
                return Some(token.to_owned());
            }
        }
    }
    None
}

pub(crate) fn parse_plan_number_prompt(text: &str) -> Option<u32> {
    let marker = "Enter plan number (1-";
    let pos = text.find(marker)?;
    let rest = &text[pos + marker.len()..];
    let digits_end = rest.find(|c: char| !c.is_ascii_digit())?;
    if digits_end == 0 {
        return None;
    }
    let max_num = rest[..digits_end].parse::<u32>().ok()?;
    if rest[digits_end..].contains(':') {
        Some(max_num)
    } else {
        None
    }
}

fn parse_plan_option_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let digits_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 || digits_len > 2 {
        return None;
    }
    let rest = &trimmed[digits_len..];
    if rest.starts_with(". ") || rest.starts_with(") ") {
        let label = rest[2..].trim();
        if !label.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "minar-agy-acc-test-{tag}-{}-{}",
            std::process::id(),
            random_hex(4)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_staging(root: &Path, email: &str, token: &str) -> PathBuf {
        let staging = root.join(format!("_staging-{}", random_hex(4)));
        let cli = staging.join("antigravity-cli");
        fs::create_dir_all(&cli).unwrap();
        fs::write(staging.join("antigravity-unified-session"), "").unwrap();
        fs::write(
            cli.join("antigravity-oauth-token-unified"),
            serde_json::to_string(&json!({
                "token": {
                    "access_token": token,
                    "refresh_token": format!("rt-{token}"),
                    "token_type": "Bearer",
                    "expiry": "2027-01-01T00:00:00Z"
                },
                "auth_method": "oauth-personal",
                "unified": true,
                "id_token_email": email
            }))
            .unwrap(),
        )
        .unwrap();
        staging
    }

    #[test]
    fn empty_session_returns_none_for_legacy_passthrough() {
        let root = temp_root("empty");
        let session = AgyAccountSession::with_root(root.clone(), None);
        assert!(session.select_account_at(1_000).unwrap().is_none());
        let st = session.status_at(1_000);
        assert_eq!(st["logged_in"], false);
        assert_eq!(st["auto_rotate"], true);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn three_account_rotation_cooldown_backoff_and_switch() {
        let root = temp_root("rotate3");
        let session = AgyAccountSession::with_root(root.clone(), None);
        for (em, tok) in [
            ("a@team.com", "tok-a"),
            ("b@team.com", "tok-b"),
            ("c@team.com", "tok-c"),
        ] {
            let stg = seed_staging(&root, em, tok);
            session
                .commit_staging_dir(None, &stg, Some(em.into()), 10_000)
                .unwrap();
        }
        // Switch explicitly to A first
        let key_a = account_key_for_email("a@team.com");
        let key_b = account_key_for_email("b@team.com");
        let key_c = account_key_for_email("c@team.com");
        session.switch_account(&key_a).unwrap();

        let sel1 = session.select_account_at(20_000).unwrap().unwrap();
        assert_eq!(sel1.key, key_a);

        // Rate limit A with explicit reset -> rotates to B
        let out1 = session.handle_rate_limit_at(&key_a, Some(120_000), "HTTP 429", 20_000);
        match out1 {
            AgyRotateOutcome::Rotated(next) => assert_eq!(next.key, key_b),
            _ => panic!("expected rotation to B"),
        }

        // Rate limit B with unknown reset -> estimated 5m backoff, rotates to C
        let out2 = session.handle_rate_limit_at(&key_b, None, "HTTP 429", 20_000);
        match out2 {
            AgyRotateOutcome::Rotated(next) => assert_eq!(next.key, key_c),
            _ => panic!("expected rotation to C"),
        }

        // Auth failure on C -> all unavailable, earliest recovery is A at 120_000
        let out3 = session.handle_auth_failure_at(&key_c, "401 UNAUTHENTICATED", 20_000);
        match out3 {
            AgyRotateOutcome::NoAlternate(ProviderError::RateLimited { retry_after_ms, .. }) => {
                assert_eq!(retry_after_ms, Some(100_000));
            }
            other => panic!("expected RateLimited with A recovery, got {other:?}"),
        }

        // After A's cooldown expires at 125_000, select_account picks A again
        let sel_recovered = session.select_account_at(125_000).unwrap().unwrap();
        assert_eq!(sel_recovered.key, key_a);

        // Re-login C deduplicates by email and clears needs_login
        let stg_c2 = seed_staging(&root, "C@team.com", "tok-c-fresh");
        session
            .commit_staging_dir(None, &stg_c2, Some("C@team.com".into()), 130_000)
            .unwrap();
        let st = session.status_at(130_000);
        assert_eq!(st["accounts"].as_array().unwrap().len(), 3);
        let c_entry = st["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["key"] == key_c)
            .unwrap();
        assert_eq!(c_entry["needs_login"], false);
        assert_eq!(c_entry["active"], true);

        // Reloading from disk preserves all 3 accounts
        let reloaded = AgyAccountSession::with_root(root.clone(), None);
        assert_eq!(
            reloaded.status_at(130_000)["accounts"].as_array().unwrap().len(),
            3
        );

        // Deleting C removes its slot directory and moves active to another account
        let c_slot = c_entry["slot"].as_str().unwrap().to_owned();
        assert!(root.join(&c_slot).is_dir());
        reloaded.delete_account(&key_c).unwrap();
        assert!(!root.join(&c_slot).exists());
        assert_eq!(
            reloaded.status_at(130_000)["accounts"].as_array().unwrap().len(),
            2
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Two logged-in accounts with A active: (root, session, key of A, key of B).
    fn two_accounts(tag: &str) -> (PathBuf, AgyAccountSession, String, String) {
        let root = temp_root(tag);
        let session = AgyAccountSession::with_root(root.clone(), None);
        for (em, tok) in [("a@team.com", "tok-a"), ("b@team.com", "tok-b")] {
            let stg = seed_staging(&root, em, tok);
            session
                .commit_staging_dir(None, &stg, Some(em.into()), 10_000)
                .unwrap();
        }
        let key_a = account_key_for_email("a@team.com");
        session.switch_account(&key_a).unwrap();
        (root, session, key_a, account_key_for_email("b@team.com"))
    }

    fn account(status: &Value, key: &str) -> Value {
        let accounts = status["accounts"].as_array().unwrap();
        accounts.iter().find(|a| a["key"] == key).unwrap().clone()
    }

    #[test]
    fn the_current_account_is_the_one_the_next_request_uses() {
        let (root, session, key_a, key_b) = two_accounts("current");
        let current = || session.current_account().unwrap().unwrap();
        let limit = |key: &str| {
            session.handle_rate_limit(key, Some(now_ms() + 3_600_000), "HTTP 429");
        };
        assert_eq!(current().key, key_a);
        assert!(session.account_dir(&current().slot).is_dir());
        assert!(session.can_rotate_to_another_account());

        // Without rotation nobody takes over from A.
        session.set_auto_rotate(false).unwrap();
        limit(&key_a);
        assert_eq!(current().key, key_a);
        assert!(!session.can_rotate_to_another_account());

        // With it B is next. Asking does not switch, the next request does.
        session.set_auto_rotate(true).unwrap();
        assert_eq!(current().key, key_b);
        assert!(!session.can_rotate_to_another_account());
        assert_eq!(session.status()["active"], key_a);
        assert_eq!(session.select_account().unwrap(), Some(current()));

        // Nobody left: the quota of the active account is the one that explains the failure.
        limit(&key_b);
        assert_eq!(current().key, key_b);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unusable_index_is_an_error_and_is_never_replaced_by_an_empty_one() {
        let (root, _, key_a, _) = two_accounts("unusable");
        let index = root.join("index.json");
        let intact = fs::read(&index).unwrap();
        let assert_refused = |session: &AgyAccountSession| {
            // Ok(None) would send the request to the default login of the machine.
            assert!(session.select_account_at(20_000).is_err());
            assert!(session.current_account().is_err());
            let status = session.status_at(20_000);
            let state = status["login_state"].as_str().unwrap();
            assert!(state.starts_with("failed:"), "{state}");
            assert!(session.set_auto_rotate(false).is_err());
            session.record_success_at(&key_a, 20_000);
            session.handle_rate_limit_at(&key_a, None, "HTTP 429", 20_000);
        };

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let locked = AgyAccountSession::with_root(root.clone(), None);
            let mut exclusive = fs::OpenOptions::new();
            let held = exclusive.read(true).share_mode(0).open(&index).unwrap();
            assert_refused(&locked);
            drop(held);
            assert_eq!(fs::read(&index).unwrap(), intact);
            // Readable again: the same session continues with every account.
            assert_eq!(
                locked.select_account_at(20_000).unwrap().unwrap().key,
                key_a
            );
            assert_eq!(
                locked.status_at(20_000)["accounts"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
        }

        let damaged = &intact[..intact.len() / 2];
        fs::write(&index, damaged).unwrap();
        let session = AgyAccountSession::with_root(root.clone(), None);
        assert_refused(&session);
        assert_eq!(fs::read(&index).unwrap(), damaged);

        // A new login is the way out. It starts a new list next to the damaged one.
        let stg = seed_staging(&root, "c@team.com", "tok-c");
        session
            .commit_staging_dir(None, &stg, Some("c@team.com".into()), 30_000)
            .unwrap();
        assert_eq!(
            session.status_at(30_000)["accounts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let kept = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .find(|f| {
                f.file_name()
                    .to_string_lossy()
                    .starts_with("index.json.damaged-")
            })
            .expect("the damaged index is kept");
        assert_eq!(fs::read(kept.path()).unwrap(), damaged);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_rate_limits_of_one_account_count_as_one_round() {
        let (root, session, key_a, _) = two_accounts("concurrent");
        let until = |now| account(&session.status_at(now), &key_a)["cooldown_until"].clone();
        // Three requests were already running when the account hit its limit.
        for now in [20_000, 20_100, 21_000] {
            session.handle_rate_limit_at(&key_a, None, "HTTP 429", now);
        }
        assert_eq!(until(21_000), 20_000 + 300_000);
        // Limited again after the cooldown: that is the second round.
        session.handle_rate_limit_at(&key_a, None, "HTTP 429", 400_000);
        assert_eq!(until(400_000), 400_000 + 600_000);
        // A reset time from the upstream wins, and a late reply without one does not shorten it.
        session.handle_rate_limit_at(&key_a, Some(9_000_000), "HTTP 429", 400_500);
        session.handle_rate_limit_at(&key_a, None, "HTTP 429", 401_000);
        assert_eq!(until(401_000), 9_000_000);
        let _ = fs::remove_dir_all(&root);
    }

    /// What the provider hands over after an upstream rejection with this status and reason.
    fn rejection(status: u16, google_status: &str, reason: &str) -> String {
        let body = json!({"error": {"code": status, "status": google_status, "message": "no access",
            "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": reason}]}});
        let failure = crate::stream::HttpStatusFailure {
            status,
            retry_after_ms: None,
            body: body.to_string(),
        };
        match crate::gemini_native::classify_gemini_http_failure(failure).0 {
            ProviderError::AuthRequired { message } => message,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_forbidden_account_comes_back_and_a_manual_switch_is_immediate() {
        let (root, session, key_a, key_b) = two_accounts("forbidden");
        let forbidden = rejection(403, "PERMISSION_DENIED", "MODEL_NOT_ALLOWED");
        match session.handle_auth_failure_at(&key_a, &forbidden, 20_000) {
            AgyRotateOutcome::Rotated(next) => assert_eq!(next.key, key_b),
            other => panic!("{other:?}"),
        }
        let a = account(&session.status_at(20_000), &key_a);
        assert_eq!(
            (&a["needs_login"], &a["cooldown_until"]),
            (&json!(false), &json!(320_000))
        );

        // Nobody can take over from B, so it stays usable for requests it does have access to.
        match session.handle_auth_failure_at(&key_b, &forbidden, 20_000) {
            AgyRotateOutcome::NoAlternate(ProviderError::AuthRequired { message }) => {
                assert_eq!(message, forbidden)
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            session.select_account_at(20_000).unwrap().unwrap().key,
            key_b
        );

        // Once its cooldown is over, A is used again without anyone touching it.
        match session.handle_auth_failure_at(&key_b, &forbidden, 330_000) {
            AgyRotateOutcome::Rotated(next) => assert_eq!(next.key, key_a),
            other => panic!("{other:?}"),
        }

        // A dead login or a blocked account waits for the user, who can also just switch back to it.
        for dead in [
            rejection(401, "UNAUTHENTICATED", "ACCESS_TOKEN_EXPIRED"),
            rejection(403, "PERMISSION_DENIED", "ACCOUNT_STATE_INVALID"),
        ] {
            session.switch_account(&key_a).unwrap();
            session.handle_auth_failure_at(&key_a, &dead, 340_000);
            let a = account(&session.status_at(9_000_000), &key_a);
            assert_eq!(a["needs_login"], true, "{dead}");
            session.switch_account(&key_a).unwrap();
            assert_eq!(
                session.select_account_at(340_000).unwrap().unwrap().key,
                key_a
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn accounts_an_earlier_version_locked_out_after_a_forbidden_reply_are_usable_again() {
        let (root, _, key_a, key_b) = two_accounts("lockout");
        let index = root.join("index.json");
        let mut saved: Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
        for (account, status, name) in [(0, 403, "PERMISSION_DENIED"), (1, 401, "UNAUTHENTICATED")]
        {
            saved["accounts"][account]["needs_login"] = json!(true);
            saved["accounts"][account]["last_error"] = json!(rejection(status, name, "X"));
        }
        fs::write(&index, saved.to_string()).unwrap();
        let status = AgyAccountSession::with_root(root.clone(), None).status_at(20_000);
        assert_eq!(account(&status, &key_a)["needs_login"], false);
        assert_eq!(account(&status, &key_b)["needs_login"], true);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_oauth_url_and_logged_in_email() {
        assert_eq!(
            extract_oauth_url("Opening browser for Google sign-in: https://accounts.google.com/o/oauth2/auth?client_id=123&state=abc"),
            Some("https://accounts.google.com/o/oauth2/auth?client_id=123&state=abc".into())
        );
        assert_eq!(
            extract_oauth_url("  https://accounts.google.com/o/oauth2/auth?a=1  "),
            Some("https://accounts.google.com/o/oauth2/auth?a=1".into())
        );
        assert_eq!(
            extract_logged_in_email("Logged in as alice@example.com."),
            Some("alice@example.com".into())
        );
        assert_eq!(
            extract_logged_in_email("OAuth: authenticated successfully as bob@team.io"),
            Some("bob@team.io".into())
        );
        assert_eq!(
            extract_logged_in_email("Select a plan for team@example.com:"),
            Some("team@example.com".into())
        );
        assert_eq!(
            extract_logged_in_email("Signed in (carol@example.com)."),
            Some("carol@example.com".into())
        );
        assert_eq!(
            parse_plan_number_prompt("Enter plan number (1-1, or q to cancel): "),
            Some(1)
        );
        assert_eq!(
            parse_plan_number_prompt("Enter plan number (1-3, or q to cancel):"),
            Some(3)
        );
        assert_eq!(parse_plan_number_prompt("Enter plan number (1-"), None);
    }

    #[cfg(windows)]
    fn write_fake_agy_login_cmd(root: &Path, name: &str, js_body: &str) -> PathBuf {
        let js_path = root.join(format!("{name}.cjs"));
        fs::write(&js_path, js_body).unwrap();
        let cmd_path = root.join(format!("{name}.cmd"));
        fs::write(
            &cmd_path,
            format!("@echo off\r\nnode \"{}\" %*\r\n", js_path.display()),
        )
        .unwrap();
        cmd_path
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn browser_login_auto_selects_single_plan_prompt_without_newline() {
        let root = temp_root("auto-plan");
        let fake_agy = write_fake_agy_login_cmd(
            &root,
            "fake-agy-single",
            r#"
const fs = require('fs');
const path = require('path');
const gdArg = process.argv.find(a => a.startsWith('--gemini_dir='));
const gd = gdArg.slice('--gemini_dir='.length);
process.stdout.write('Opening browser for Google sign-in: https://accounts.google.com/o/oauth2/v2/auth?test=1\n');
process.stdout.write('Select a plan for team1@example.com:\n');
process.stdout.write('  1. Antigravity Team\n');
process.stdout.write('Enter plan number (1-1, or q to cancel): ');
process.stdin.setEncoding('utf8');
let buf = '';
process.stdin.on('data', chunk => {
  buf += chunk;
  if (buf.includes('\n')) {
    const pick = buf.trim();
    if (pick !== '1') { process.exit(2); }
    fs.mkdirSync(path.join(gd, 'antigravity-cli'), { recursive: true });
    fs.writeFileSync(path.join(gd, 'antigravity-unified-session'), '');
    fs.writeFileSync(path.join(gd, 'antigravity-cli', 'antigravity-oauth-token'), JSON.stringify({
      token: { access_token: 'tok-1', refresh_token: 'ref-1' },
      id_token_email: 'team1@example.com'
    }));
    process.stdout.write('Signed in (team1@example.com).\n');
    process.exit(0);
  }
});
"#,
        );

        let session = Arc::new(AgyAccountSession::with_root(root.clone(), Some(fake_agy)));
        let res = session.browser_begin().await.unwrap();
        assert_eq!(res["method"], "browser");

        let mut completed = false;
        for _ in 0..40 {
            let st = session.status();
            if st["login_state"] == "complete" {
                assert_eq!(st["accounts"].as_array().unwrap().len(), 1);
                assert_eq!(st["accounts"][0]["email"], "team1@example.com");
                completed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(completed, "expected browser login to auto-select plan 1-1 and complete; status={}", session.status());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn browser_login_exposes_multi_plan_prompt_and_accepts_selection() {
        let root = temp_root("multi-plan");
        let fake_agy = write_fake_agy_login_cmd(
            &root,
            "fake-agy-multi",
            r#"
const fs = require('fs');
const path = require('path');
const gdArg = process.argv.find(a => a.startsWith('--gemini_dir='));
const gd = gdArg.slice('--gemini_dir='.length);
process.stdout.write('Opening browser for Google sign-in: https://accounts.google.com/o/oauth2/v2/auth?test=2\n');
process.stdout.write('Select a plan for multi@example.com:\n');
process.stdout.write('  1. Personal\n');
process.stdout.write('  2. Team Pro\n');
process.stdout.write('Enter plan number (1-2, or q to cancel): ');
process.stdin.setEncoding('utf8');
let buf = '';
process.stdin.on('data', chunk => {
  buf += chunk;
  if (buf.includes('\n')) {
    const pick = buf.trim();
    if (pick !== '2') { process.exit(3); }
    fs.mkdirSync(path.join(gd, 'antigravity-cli'), { recursive: true });
    fs.writeFileSync(path.join(gd, 'antigravity-unified-session'), '');
    fs.writeFileSync(path.join(gd, 'antigravity-cli', 'antigravity-oauth-token'), JSON.stringify({
      token: { access_token: 'tok-2', refresh_token: 'ref-2' },
      id_token_email: 'multi@example.com'
    }));
    process.stdout.write('Signed in (multi@example.com).\n');
    process.exit(0);
  }
});
"#,
        );

        let session = Arc::new(AgyAccountSession::with_root(root.clone(), Some(fake_agy)));
        session.browser_begin().await.unwrap();

        let mut saw_pending_plan = false;
        for _ in 0..40 {
            let st = session.status();
            if st["login_state"] == "pending_plan" {
                assert_eq!(st["plan_max"], 2);
                assert_eq!(st["plan_options"].as_array().unwrap().len(), 2);
                saw_pending_plan = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(saw_pending_plan, "expected pending_plan state; status={}", session.status());

        session.submit_code("2").await.unwrap();
        let mut completed = false;
        for _ in 0..40 {
            let st = session.status();
            if st["login_state"] == "complete" {
                assert_eq!(st["accounts"].as_array().unwrap().len(), 1);
                assert_eq!(st["accounts"][0]["email"], "multi@example.com");
                completed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(completed, "expected multi-plan login to complete after submit_code(2); status={}", session.status());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_cpa_and_stored_token_import_formats() {
        let cpa = r#"{
            "access_token": "ya29.abc",
            "refresh_token": "1//0refresh",
            "email": "cpa@example.com",
            "expired": "2026-12-20T12:00:00Z",
            "type": "antigravity"
        }"#;
        let parsed = parse_imported_credentials(cpa).unwrap();
        assert_eq!(parsed.access_token, "ya29.abc");
        assert_eq!(parsed.refresh_token, "1//0refresh");
        assert_eq!(parsed.token_type, "Bearer");
        assert_eq!(parsed.expiry, "2026-12-20T12:00:00Z");
        assert_eq!(parsed.auth_method, "consumer");
        assert!(!parsed.unified);
        assert_eq!(parsed.email.as_deref(), Some("cpa@example.com"));

        let stored = r#"{
            "token": {
                "access_token": "ya29.u",
                "token_type": "Bearer",
                "refresh_token": "1//0u",
                "expiry": "2026-12-20T20:00:00+08:00"
            },
            "auth_method": "consumer",
            "unified": true,
            "id_token_email": "uni@example.com"
        }"#;
        let parsed_u = parse_imported_credentials(stored).unwrap();
        assert!(parsed_u.unified);
        assert_eq!(parsed_u.email.as_deref(), Some("uni@example.com"));

        assert!(matches!(
            parse_imported_credentials("{}"),
            Err(AgyAccountError::InvalidArgument(_))
        ));
        assert!(matches!(
            parse_imported_credentials("not-json"),
            Err(AgyAccountError::InvalidArgument(_))
        ));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn import_credentials_validates_with_agy_and_deduplicates_by_email() {
        let root = std::env::temp_dir().join(format!("harness-agy-import-{}", random_hex(6)));
        fs::create_dir_all(&root).unwrap();
        let fake_agy = write_fake_agy_login_cmd(
            &root,
            "fake-agy-import",
            r#"
const fs = require('fs');
const path = require('path');
const gdArg = process.argv.find(a => a.startsWith('--gemini_dir=')) || '';
const gd = gdArg.slice('--gemini_dir='.length);
const tokPath = path.join(gd, 'antigravity-cli', 'antigravity-oauth-token');
if (!fs.existsSync(tokPath)) {
  process.stderr.write('Error: not signed in\n');
  process.exit(1);
}
const data = JSON.parse(fs.readFileSync(tokPath, 'utf8'));
if (!data.token || data.token.refresh_token === 'bad-token') {
  process.stderr.write('Error: not signed in (saved credentials are expired or revoked)\n');
  process.exit(1);
}
process.stdout.write('Signed in as ' + data.id_token_email + ' (Google OAuth).\n');
"#,
        );

        let session = Arc::new(AgyAccountSession::with_root(root.clone(), Some(fake_agy)));

        // Invalid token is rejected and leaves no accounts behind.
        let bad = r#"{"access_token":"ya29.x","refresh_token":"bad-token","email":"bad@example.com","expired":"2026-12-20T12:00:00Z"}"#;
        assert!(matches!(
            session.import_credentials(bad).await,
            Err(AgyAccountError::LoginFailed(_))
        ));
        assert_eq!(session.status()["accounts"].as_array().unwrap().len(), 0);

        // Valid CPA export succeeds and creates an isolated slot.
        let good1 = r#"{"access_token":"ya29.v1","refresh_token":"1//0good1","email":"team@example.com","expired":"2026-12-20T12:00:00Z","type":"antigravity"}"#;
        let st1 = session.import_credentials(good1).await.unwrap();
        assert_eq!(st1["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(st1["accounts"][0]["email"], "team@example.com");
        let slot1 = st1["accounts"][0]["slot"].as_str().unwrap().to_owned();
        assert!(root.join(&slot1).join("antigravity-cli").join("antigravity-oauth-token").is_file());

        // Re-importing the same email updates credentials in place without creating a duplicate slot.
        let good2 = r#"{"access_token":"ya29.v2","refresh_token":"1//0good2","email":"TEAM@example.com","expired":"2026-12-20T13:00:00Z","type":"antigravity"}"#;
        let st2 = session.import_credentials(good2).await.unwrap();
        assert_eq!(st2["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(st2["accounts"][0]["slot"], slot1);
        let raw_tok = fs::read_to_string(
            root.join(&slot1).join("antigravity-cli").join("antigravity-oauth-token"),
        )
        .unwrap();
        assert!(raw_tok.contains("1//0good2"));

        let _ = fs::remove_dir_all(&root);
    }
}
