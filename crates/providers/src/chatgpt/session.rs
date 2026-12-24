//! Local accounts, cancellable browser/device attempts, vault-only persistence.
#[path = "persistent_handoff.rs"]
mod handoff;
pub use handoff::{HotPersistentState, PersistentHandoff};
#[path = "images.rs"]
mod images;
pub use images::{GeneratedImage, ImageRequest, MAX_REFERENCES};
#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
pub use super::keyring::FastMode;
use super::{
    keyring::{AccountIndex, AccountRecord, AccountVault, Cooldown, OsAccountVault, CURRENT_SLOT},
    native::{self, NativeOAuth},
    quota::QuotaSnapshot,
    *,
};
use crate::{BoxFuture, ImageResolver, ModelStream, RequestProvider};
use harness_types::{PreparedRequest, ProviderError, RequestCapabilities, WireRequest};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::{timeout, Duration},
};
use tokio_util::sync::CancellationToken;

fn quota_now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

#[derive(Clone)]
struct Account {
    record: AccountRecord,
    account_id: String,
    user_id: Option<String>,
    auth: Arc<AuthManager>,
    quota: Arc<Mutex<QuotaSnapshot>>,
    usage_attempt: Arc<AtomicU64>,
    usage_refresh_in_flight: Arc<AtomicBool>,
    usage_refresh_notify: Arc<tokio::sync::Notify>,
    needs_login: Arc<AtomicBool>,
    /// The stored login cannot be read: listed and kept, but unused until it can be.
    unreadable: bool,
    /// The backend refused a request although credits were reported: ignore credits until then.
    credits_denied_until: Arc<std::sync::atomic::AtomicI64>,
}

struct UsageRefreshGuard {
    in_flight: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl UsageRefreshGuard {
    fn enter(account: &Account) -> Self {
        account.usage_refresh_in_flight.store(true, Ordering::Release);
        Self {
            in_flight: Arc::clone(&account.usage_refresh_in_flight),
            notify: Arc::clone(&account.usage_refresh_notify),
        }
    }
}

impl Drop for UsageRefreshGuard {
    fn drop(&mut self) {
        self.in_flight.store(false, Ordering::Release);
        self.notify.notify_waiters();
    }
}

impl Account {
    fn is_team(&self) -> bool {
        matches!(self.record.plan_type.as_deref(), Some("team" | "business" | "chatgpt_team" | "chatgpt_business"))
    }

    fn cooldown(&self, now: i64) -> Option<Cooldown> {
        self.record.cooldown.filter(|c| c.until > now) // expired estimates only inform backoff
    }
    fn usage_pressure(&self, now: i64) -> Option<f64> {
        let quota = self.quota.lock().unwrap();
        quota
            .windows
            .iter()
            .filter(|w| w.limit_id == "codex" && matches!(w.window_minutes, 300 | 10080))
            .filter(|w| (0..=300_000).contains(&now.saturating_sub(w.observed_at_ms)))
            .filter(|w| w.reset_at_ms.is_none_or(|at| at > now))
            .map(|w| w.used_percent)
            .max_by(f64::total_cmp)
    }
    fn eligible(&self, now: i64) -> bool {
        !self.needs_login.load(Ordering::Acquire)
            && self.cooldown(now).is_none()
            && self.usage_pressure(now).is_none_or(|used| used < 100.0)
    }

    /// Credits explicitly reported usable recently; unknown or stale never counts.
    fn credits_ok(&self, now: i64) -> bool {
        !self.needs_login.load(Ordering::Acquire)
            && now >= self.credits_denied_until.load(Ordering::Acquire)
            && self
                .quota
                .lock()
                .unwrap()
                .credits
                .as_ref()
                .is_some_and(|c| c.usable() && (0..=3_600_000).contains(&now.saturating_sub(c.observed_at_ms)))
    }

    fn quota_reset(&self, now: i64) -> Option<i64> {
        let quota = self.quota.lock().unwrap();
        let windows = || {
            quota
                .windows
                .iter()
                .filter(|w| w.limit_id == "codex" && matches!(w.window_minutes, 300 | 10080))
                .filter(|w| (0..=300_000).contains(&now.saturating_sub(w.observed_at_ms)))
                .filter_map(|w| Some((w.used_percent, w.reset_at_ms.filter(|at| *at > now)?)))
        };
        windows()
            .filter(|(used, _)| *used >= 100.0)
            .map(|(_, at)| at)
            .max()
            .or_else(|| windows().max_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, at)| at))
    }
}

impl Cooldown {
    fn from_reset(now: i64, reset: Option<i64>, previous: Option<Self>) -> Self {
        let attempts = if reset.is_some() {
            0
        } else {
            previous.filter(|c| c.estimated).map_or(1, |c| c.attempts.saturating_add(1))
        };
        Self {
            until: reset.unwrap_or_else(|| now.saturating_add(crate::quota_backoff_ms(attempts))),
            estimated: reset.is_none(),
            attempts,
        }
    }
}

struct Accounts {
    entries: Vec<Account>,
    active: Option<String>,
    auto_rotate: bool,
    fast_mode: FastMode,
    /// Runtime-only switch (server settings): use credit-bearing accounts when no subscription quota is left.
    credits_fallback: bool,
}
impl Default for Accounts {
    fn default() -> Self {
        Self {
            entries: vec![],
            active: None,
            auto_rotate: true,
            fast_mode: FastMode::default(),
            credits_fallback: false,
        }
    }
}
impl Accounts {
    fn active(&self) -> Option<&Account> {
        self.entries.iter().find(|a| Some(&a.record.key) == self.active.as_ref())
    }
    /// Choose only from configured accounts. Prefer a fresh low reading over an
    /// unknown one; ties retain the user's configured order.
    fn alternate(&self, failed: &Account, now: i64) -> Option<&Account> {
        self.alternate_subscription(failed, now).or_else(|| self.alternate_credits(failed, now))
    }
    /// Only reachable when the switch is on: an account with explicit credits, in configured order.
    fn alternate_credits(&self, failed: &Account, now: i64) -> Option<&Account> {
        if !self.credits_fallback {
            return None;
        }
        self.entries.iter().find(|a| a.record.key != failed.record.key && a.credits_ok(now))
    }
    /// Subscription quota or credits keep this account usable (credits only with the switch on).
    fn usable(&self, account: &Account, now: i64) -> bool {
        account.eligible(now) || (self.credits_fallback && account.credits_ok(now))
    }
    fn alternate_subscription(&self, failed: &Account, now: i64) -> Option<&Account> {
        self.entries
            .iter()
            .filter(|candidate| candidate.record.key != failed.record.key && candidate.eligible(now))
            .map(|candidate| (candidate, candidate.usage_pressure(now).unwrap_or(f64::INFINITY)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(candidate, _)| candidate)
    }

    fn all_cooling(&self, now: i64) -> ProviderError {
        let Some(recovery) = self
            .entries
            .iter()
            .filter(|a| !a.needs_login.load(Ordering::Acquire))
            .filter_map(|a| {
                a.cooldown(now).or_else(|| {
                    a.usage_pressure(now).filter(|used| *used >= 100.0)?;
                    let reset = a.quota_reset(now);
                    Some(Cooldown::from_reset(now, reset, a.record.cooldown))
                })
            })
            .min_by_key(|c| c.until)
        else {
            return provider_error(AuthError::LoginRequired);
        };
        let at = chrono::DateTime::from_timestamp_millis(recovery.until)
            .map(|t| t.to_rfc3339())
            .unwrap_or_else(|| recovery.until.to_string());
        ProviderError::RateLimited {
            message: format!(
                "All ChatGPT accounts are cooling down; earliest recovery {at}{}",
                if recovery.estimated { " (local estimate)" } else { "" }
            ),
            retry_after_ms: Some((recovery.until - now) as u64),
        }
    }
    fn index(&self) -> AccountIndex {
        AccountIndex {
            accounts: self.entries.iter().map(|a| a.record.clone()).collect(),
            active: self.active.clone(),
            auto_rotate: self.auto_rotate,
            fast_mode: self.fast_mode,
        }
    }
}

pub struct ChatGptSession {
    accounts: Mutex<Accounts>,
    #[cfg(feature = "test-support")]
    test_account: Mutex<Option<String>>,
    #[cfg(feature = "test-support")]
    test_quota_alternate: AtomicBool,
    loaded: AtomicBool,
    discovery_epoch: AtomicU64,
    rotations: tokio::sync::watch::Sender<()>,
    storage: Arc<dyn AccountVault>,
    operation: tokio::sync::Mutex<()>,
    pending: Mutex<Option<CancellationToken>>,
    login_state: Mutex<String>,
    models: Mutex<Vec<String>>,
    model_capabilities: Mutex<std::collections::BTreeMap<String, Value>>,
    persistent_policy: Mutex<Option<(String, persistent::Policy)>>,
    persistent_runs: Mutex<std::collections::HashMap<String, (String, chrono::DateTime<chrono::Utc>)>>,
    prepared: Arc<Mutex<PreparedAdapters>>,
    #[cfg(feature = "test-support")]
    test_quota: Arc<Mutex<QuotaSnapshot>>,
    stream_client: OnceLock<reqwest::Client>,
    /// Account key -> when its image quota is back. Images are metered separately from chat.
    image_cooldowns: Mutex<std::collections::HashMap<String, i64>>,
    oauth: Arc<NativeOAuth>,
    #[cfg(test)]
    transport: Option<Arc<dyn crate::HttpTransport>>,
}
impl Default for ChatGptSession {
    fn default() -> Self {
        Self {
            accounts: Default::default(),
            #[cfg(feature = "test-support")]
            test_account: Mutex::new(None),
            #[cfg(feature = "test-support")]
            test_quota_alternate: AtomicBool::new(false),
            loaded: AtomicBool::new(false),
            discovery_epoch: AtomicU64::new(0),
            rotations: tokio::sync::watch::channel(()).0,
            storage: Arc::new(OsAccountVault),
            operation: tokio::sync::Mutex::new(()),
            pending: Mutex::new(None),
            login_state: Mutex::new("idle".into()),
            models: Mutex::new(vec![]),
            model_capabilities: Default::default(),
            persistent_policy: Default::default(),
            persistent_runs: Default::default(),
            prepared: Default::default(),
            #[cfg(feature = "test-support")]
            test_quota: Default::default(),
            stream_client: OnceLock::new(),
            image_cooldowns: Default::default(),
            oauth: Arc::new(NativeOAuth::default()),
            #[cfg(test)]
            transport: None,
        }
    }
}
impl ChatGptSession {
    fn account(&self, t: &TokenSet, mut record: AccountRecord) -> Result<Account, AuthError> {
        if t.issuer != native::ISSUER {
            return Err(AuthError::IdentityMismatch);
        }
        let auth = Arc::new(AuthManager::new(
            true,
            native::ISSUER.into(),
            t.account_id.clone(),
            self.storage.slot(&record.slot)?,
            self.oauth.clone(),
        )?);
        record.plan_type = t.plan_type.clone().or(record.plan_type);
        record.workspace_id = t.workspace_id.clone().or(record.workspace_id).or_else(|| Some(t.account_id.clone()));
        record.workspace_name = t.workspace_name.clone().or(record.workspace_name);
        Ok(Account {
            record,
            account_id: t.account_id.clone(),
            user_id: t.chatgpt_account_user_id.clone(),
            auth,
            quota: Default::default(),
            usage_attempt: Default::default(),
            usage_refresh_in_flight: Default::default(),
            usage_refresh_notify: Arc::new(tokio::sync::Notify::new()),
            needs_login: Default::default(),
            unreadable: false,
            credits_denied_until: Default::default(),
        })
    }

    /// Stands in for an account whose stored login cannot be read. The record stays in the
    /// index and the credential is left alone; any use reports that a login is required.
    fn unreadable(&self, record: AccountRecord) -> Result<Account, AuthError> {
        struct NoLogin;
        impl TokenKeyring for NoLogin {
            fn load(&self) -> Result<Option<TokenSet>, AuthError> {
                Ok(None)
            }
            fn store(&self, _: &TokenSet) -> Result<(), AuthError> {
                Err(AuthError::KeyringUnavailable)
            }
        }
        let account_id = record.key.clone();
        let auth =
            AuthManager::new(true, native::ISSUER.into(), account_id.clone(), Arc::new(NoLogin), self.oauth.clone())?;
        Ok(Account {
            record,
            account_id,
            user_id: None,
            auth: Arc::new(auth),
            quota: Default::default(),
            usage_attempt: Default::default(),
            usage_refresh_in_flight: Default::default(),
            usage_refresh_notify: Arc::new(tokio::sync::Notify::new()),
            needs_login: Arc::new(AtomicBool::new(true)),
            unreadable: true,
            credits_denied_until: Default::default(),
        })
    }

    fn key(t: &TokenSet) -> String {
        let mut hash = blake3::Hasher::new();
        hash.update(t.account_id.as_bytes());
        hash.update(b"\0");
        if let Some(user) = &t.chatgpt_account_user_id {
            hash.update(user.as_bytes());
        }
        hash.finalize().to_hex().to_string()
    }

    fn record(t: &TokenSet, slot: String, added_at_ms: Option<i64>) -> AccountRecord {
        AccountRecord {
            key: Self::key(t),
            slot,
            added_at_ms,
            cooldown: None,
            email: t.email.clone(),
            display_name: t.display_name.clone(),
            plan_type: t.plan_type.clone(),
            workspace_id: t.workspace_id.clone().or_else(|| Some(t.account_id.clone())),
            workspace_name: t.workspace_name.clone(),
        }
    }

    async fn store_index_async(&self, index: AccountIndex) -> Result<(), AuthError> {
        let storage = Arc::clone(&self.storage);
        tokio::task::spawn_blocking(move || storage.store_index(&index))
            .await
            .map_err(|_| AuthError::KeyringUnavailable)?
    }

    async fn slot_load_async(&self, slot_name: String) -> Result<Option<TokenSet>, AuthError> {
        let storage = Arc::clone(&self.storage);
        tokio::task::spawn_blocking(move || storage.slot(&slot_name)?.load())
            .await
            .map_err(|_| AuthError::KeyringUnavailable)?
    }

    async fn slot_store_async(&self, slot_name: String, tokens: TokenSet) -> Result<(), AuthError> {
        let storage = Arc::clone(&self.storage);
        tokio::task::spawn_blocking(move || storage.slot(&slot_name)?.store(&tokens))
            .await
            .map_err(|_| AuthError::KeyringUnavailable)?
    }

    async fn slot_delete_async(&self, slot_name: String) -> Result<(), AuthError> {
        let storage = Arc::clone(&self.storage);
        tokio::task::spawn_blocking(move || storage.slot(&slot_name)?.delete())
            .await
            .map_err(|_| AuthError::KeyringUnavailable)?
    }

    fn load_vault_blocking(
        storage: &dyn AccountVault,
    ) -> Result<Option<(bool, FastMode, Option<String>, Vec<(Option<TokenSet>, AccountRecord)>)>, AuthError> {
        if let Some(index) = storage.load_index()? {
            let mut entries = Vec::with_capacity(index.accounts.len());
            for record in index.accounts {
                let read = || storage.slot(&record.slot)?.load();
                // Another process may replace a login while it is read, so read it once more.
                // One that stays unreadable must not take the other accounts down with it.
                match read().or_else(|_| read()) {
                    Ok(Some(mut tokens)) => {
                        native::recover_identity(&mut tokens);
                        entries.push((Some(tokens), record));
                    }
                    Ok(None) => {}
                    Err(_) => entries.push((None, record)),
                }
            }
            Ok(Some((index.auto_rotate, index.fast_mode, index.active, entries)))
        } else if let Some(mut tokens) = storage.slot(CURRENT_SLOT)?.load()? {
            native::recover_identity(&mut tokens);
            let record = Self::record(&tokens, CURRENT_SLOT.into(), None);
            let active = Some(record.key.clone());
            Ok(Some((false, FastMode::default(), active, vec![(Some(tokens), record)])))
        } else {
            Ok(None)
        }
    }

    fn commit_loaded_vault(
        &self,
        loaded_from_vault: Option<(bool, FastMode, Option<String>, Vec<(Option<TokenSet>, AccountRecord)>)>,
    ) -> Result<(), AuthError> {
        let mut accounts = Accounts::default();
        if let Some((auto_rotate, fast_mode, active, entries)) = loaded_from_vault {
            accounts.auto_rotate = auto_rotate;
            accounts.fast_mode = fast_mode;
            for (tokens, record) in entries {
                let account = match tokens.and_then(|t| self.account(&t, record.clone()).ok()) {
                    Some(account) => account,
                    None => {
                        eprintln!("[chatgpt] 有一个账号的登录信息读不出，已标记为需要重新登录，其他账号照常使用");
                        self.unreadable(record)?
                    }
                };
                accounts.entries.push(account);
            }
            accounts.active = active
                .filter(|key| accounts.entries.iter().any(|a| &a.record.key == key))
                .or_else(|| accounts.entries.first().map(|a| a.record.key.clone()));
        }
        {
            let mut guard = self.accounts.lock().unwrap();
            if self.loaded.load(Ordering::Acquire) {
                return Ok(());
            }
            // Preserve runtime-only switches configured before lazy vault load.
            accounts.credits_fallback = guard.credits_fallback;
            *guard = accounts;
            self.loaded.store(true, Ordering::Release);
        }
        Ok(())
    }

    // Called with operation held. A pre-index installation stays in its original slot.
    async fn load(&self) -> Result<(), AuthError> {
        if self.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        let storage = Arc::clone(&self.storage);
        let loaded_from_vault = tokio::task::spawn_blocking(move || Self::load_vault_blocking(&*storage))
            .await
            .map_err(|_| AuthError::KeyringUnavailable)??;
        self.commit_loaded_vault(loaded_from_vault)
    }

    /// Synchronous fallback used by `SessionProvider::prepare` if a turn fires immediately
    /// after cold startup or hot-switch before async catalog checks have finished loading
    /// the local account vault.
    fn ensure_loaded_sync(&self) -> Result<(), AuthError> {
        if self.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        let loaded_from_vault = Self::load_vault_blocking(&*self.storage)?;
        self.commit_loaded_vault(loaded_from_vault)
    }

    fn active(&self) -> Result<Account, AuthError> {
        self.accounts.lock().unwrap().active().cloned().ok_or(AuthError::LoginRequired)
    }

    pub fn quota_snapshot(&self) -> QuotaSnapshot {
        if let Ok(account) = self.active() {
            return account.quota.lock().unwrap().clone();
        }
        #[cfg(feature = "test-support")]
        return self.test_quota.lock().unwrap().clone();
        #[cfg(not(feature = "test-support"))]
        QuotaSnapshot::default()
    }

    pub fn quota_snapshot_for_key(&self, key: &str) -> Option<QuotaSnapshot> {
        let accounts = self.accounts.lock().unwrap();
        if let Some(account) = accounts.entries.iter().find(|a| a.record.key == key) {
            return Some(account.quota.lock().unwrap().clone());
        }
        #[cfg(feature = "test-support")]
        if self
            .test_account
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|id| blake3::hash(id.as_bytes()).to_hex().as_str() == key)
        {
            return Some(self.test_quota.lock().unwrap().clone());
        }
        None
    }

    #[cfg(feature = "test-support")]
    pub fn test_quota(&self) -> &Mutex<QuotaSnapshot> {
        &self.test_quota
    }

    pub fn request_usage(&self) {
        for account in &self.accounts.lock().unwrap().entries {
            let now = auth::unix_now();
            let last = account.usage_attempt.load(Ordering::Acquire);
            if now.saturating_sub(last) >= 60
                && account.usage_attempt.compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire).is_ok()
            {
                let guard = UsageRefreshGuard::enter(account);
                let account = account.clone();
                tokio::spawn(async move {
                    let _guard = guard;
                    let _ = Self::refresh_usage(&account).await;
                });
            }
        }
    }

    /// Refresh one account's usage cache, sharing the per-account 60s throttle with
    /// request_usage: the caller that wins the CAS fetches, concurrent callers wait
    /// up to a bounded timeout for the in-flight refresh to finish (success or error).
    pub async fn refresh_usage_for_key(&self, key: &str) {
        const MAX_WAIT: Duration = Duration::from_secs(15);
        let account = self.accounts.lock().unwrap().entries.iter().find(|a| a.record.key == key).cloned();
        let Some(account) = account else { return };
        let before = account.quota.lock().unwrap().observed_at_ms;
        let now = auth::unix_now();
        let last = account.usage_attempt.load(Ordering::Acquire);
        if now.saturating_sub(last) >= 60
            && account.usage_attempt.compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire).is_ok()
        {
            let _guard = UsageRefreshGuard::enter(&account);
            let _ = Self::refresh_usage(&account).await;
            return;
        }
        let deadline = tokio::time::Instant::now() + MAX_WAIT;
        loop {
            let notified = account.usage_refresh_notify.notified();
            if !account.usage_refresh_in_flight.load(Ordering::Acquire)
                || account.quota.lock().unwrap().observed_at_ms != before
            {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return;
            }
            if timeout(remaining, notified).await.is_err() {
                return;
            }
        }
    }

    async fn refresh_usage(account: &Account) -> Result<(), AuthError> {
        let auth = &account.auth;
        let token = auth.access_token(auth::unix_now()).await?;
        let sampled_at = quota_now_ms();
        let response = native::client()
            .get(native::USAGE_URL)
            .bearer_auth(token)
            .header("chatgpt-account-id", auth.account_id())
            .header("originator", "harness")
            .send()
            .await
            .map_err(|_| AuthError::Temporary)?;
        if !response.status().is_success() {
            return Err(if matches!(response.status().as_u16(), 401 | 403) {
                AuthError::LoginRequired
            } else {
                AuthError::Temporary
            });
        }
        let value: Value = response.json().await.map_err(|_| AuthError::InvalidTokens)?;
        account.quota.lock().unwrap().observe_usage(&value, sampled_at);
        Ok(())
    }
    pub fn thinking_capabilities(&self) -> Value {
        let mut capabilities = json!(*self.model_capabilities.lock().unwrap());
        if self.active().ok().is_some_and(|account| self.persistent_policy_for(&account).is_some()) {
            capabilities[persistent::MODEL]["native_persistent"] = json!(true);
        }
        capabilities
    }

    fn persistent_policy_for(&self, account: &Account) -> Option<persistent::Policy> {
        self.persistent_policy
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(key, _)| key == &account.record.key)
            .map(|(_, policy)| policy.clone())
    }

    pub fn is_persistent_run(&self, run_id: &str) -> bool {
        self.persistent_runs.lock().unwrap().contains_key(run_id)
    }

    fn persistent_deadline(
        &self,
        account: &Account,
        run: &str,
    ) -> Result<chrono::DateTime<chrono::Utc>, ProviderError> {
        let policy = self.persistent_policy_for(account).ok_or_else(persistent::unavailable)?;
        let now = chrono::Utc::now();
        let mut runs = self.persistent_runs.lock().unwrap();
        // No unbounded process state from completed requests.
        runs.retain(|id, (_, started)| id == run || (now - *started).num_seconds() <= 86_400);
        let (account_key, start) = runs.entry(run.to_owned()).or_insert_with(|| (account.record.key.clone(), now));
        if account_key != &account.record.key {
            return Err(ProviderError::AuthRequired {
                message: "Persistent run's ChatGPT account changed; refusing to move the run".into(),
            });
        }
        let age = (now - *start).num_seconds();
        if age >= policy.budget_seconds {
            return Err(ProviderError::CapabilityUnsupported {
                capability: "the Persistent run's deadline has elapsed".into(),
            });
        }
        if policy.refresh_seconds.is_some_and(|seconds| age >= seconds) {
            *start = now;
        }
        Ok(*start + chrono::Duration::seconds(policy.budget_seconds))
    }
    pub fn models(&self) -> Vec<String> {
        self.models.lock().unwrap().clone()
    }
    #[cfg(test)]
    fn auth(&self) -> Result<Arc<AuthManager>, AuthError> {
        self.active().map(|account| account.auth)
    }
    /// Local account identity for scoping durable subscription work. Never sent to UI.
    pub fn current_account_id(&self) -> Option<String> {
        #[cfg(feature = "test-support")]
        if let Some(id) = self.test_account.lock().unwrap().clone() {
            return Some(id);
        }
        self.active().ok().map(|account| account.user_id.unwrap_or(account.account_id))
    }

    /// A different selectable account, not the current account itself.
    pub fn can_rotate_to_another_account(&self) -> bool {
        #[cfg(feature = "test-support")]
        if self.test_account.lock().unwrap().is_some() {
            return self.test_quota_alternate.load(Ordering::Relaxed);
        }
        let accounts = self.accounts.lock().unwrap();
        let now = quota_now_ms();
        accounts.auto_rotate && accounts.active().is_some_and(|active| accounts.alternate(active, now).is_some())
    }

    #[cfg(feature = "test-support")]
    pub fn set_test_quota_alternate(&self, available: bool) {
        self.test_quota_alternate.store(available, Ordering::Relaxed);
    }

    pub fn has_available_account(&self) -> bool {
        #[cfg(feature = "test-support")]
        if self.test_account.lock().unwrap().is_some() {
            return true;
        }
        let accounts = self.accounts.lock().unwrap();
        let now = quota_now_ms();
        if accounts.auto_rotate {
            accounts.entries.iter().any(|account| accounts.usable(account, now))
        } else {
            accounts.active().is_some_and(|account| accounts.usable(account, now))
        }
    }

    /// Server setting `credits_fallback`; off keeps behaviour identical to before.
    pub fn set_credits_fallback(&self, on: bool) {
        self.accounts.lock().unwrap().credits_fallback = on;
    }

    /// The active account is currently being used on credits (switch on, no subscription quota).
    pub fn active_on_credits(&self) -> bool {
        #[cfg(feature = "test-support")]
        if self.test_account.lock().unwrap().is_some() {
            return self.test_on_credits();
        }
        let accounts = self.accounts.lock().unwrap();
        let now = quota_now_ms();
        accounts.active().is_some_and(|a| Self::on_credits(&accounts, a, now))
    }

    /// On credits and a subscription account has quota again: a persistent run should wrap up and switch back.
    pub fn credits_switch_back_ready(&self) -> bool {
        #[cfg(feature = "test-support")]
        if self.test_account.lock().unwrap().is_some() {
            return self.test_on_credits() && self.test_quota_alternate.load(Ordering::Relaxed);
        }
        let accounts = self.accounts.lock().unwrap();
        let now = quota_now_ms();
        accounts
            .active()
            .is_some_and(|a| Self::on_credits(&accounts, a, now) && accounts.alternate_subscription(a, now).is_some())
    }

    #[cfg(feature = "test-support")]
    fn test_on_credits(&self) -> bool {
        let quota = self.test_quota.lock().unwrap();
        self.accounts.lock().unwrap().credits_fallback
            && quota.credits.as_ref().is_some_and(|c| c.usable())
            && quota.windows.iter().any(|w| w.used_percent >= 100.0)
    }

    /// A quota rejection although credits were reported: stop trusting them until the estimated recovery.
    fn deny_credits(&self, failed: &Account, message: &str, retry_after_ms: Option<u64>) {
        let now = quota_now_ms();
        if !self.accounts.lock().unwrap().credits_fallback || !failed.credits_ok(now) {
            return;
        }
        let until = crate::quota_reset_from_message(message, now)
            .or_else(|| {
                retry_after_ms
                    .and_then(|ms| i64::try_from(ms).ok())
                    .filter(|ms| *ms > 0)
                    .and_then(|ms| now.checked_add(ms))
            })
            .or_else(|| failed.quota_reset(now))
            .unwrap_or_else(|| now.saturating_add(crate::quota_backoff_ms(1)));
        failed.credits_denied_until.store(until, Ordering::Release);
    }

    /// True when the switch is on, this account has no subscription quota and runs on credits.
    fn on_credits(accounts: &Accounts, account: &Account, now: i64) -> bool {
        accounts.credits_fallback && !account.eligible(now) && account.credits_ok(now)
    }

    pub fn current_account_key(&self) -> Option<String> {
        #[cfg(feature = "test-support")]
        if let Some(id) = self.test_account.lock().unwrap().as_deref() {
            return Some(blake3::hash(id.as_bytes()).to_hex().to_string());
        }
        self.active().ok().map(|account| account.record.key)
    }

    /// Set an isolated account identity in offline cross-provider tests.
    #[cfg(feature = "test-support")]
    pub fn set_test_account(&self, id: &str) {
        *self.test_account.lock().unwrap() = Some(id.to_owned());
    }

    /// For an existing saved route, local readiness does not require a
    /// metadata round trip. The actual send still authenticates normally.
    pub async fn local_account_ready(&self) -> bool {
        let _op = self.operation.lock().await;
        self.load().await.is_ok()
            && (self.active().is_ok_and(|a| !a.needs_login.load(Ordering::Acquire))
                || self.can_rotate_to_another_account())
    }

    pub async fn status(&self) -> Result<Value, AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        self.request_usage();
        let accounts = self.accounts.lock().unwrap();
        let now = quota_now_ms();
        let list: Vec<_> = accounts.entries.iter().map(|a| {
            let cooldown = a.cooldown(now);
            json!({
            "needs_login": a.needs_login.load(Ordering::Acquire),
            "key": a.record.key, "email": a.record.email, "display_name": a.record.display_name,
            "added_at_ms": a.record.added_at_ms, "active": Some(&a.record.key) == accounts.active.as_ref(),
            "plan_type": a.record.plan_type, "workspace_id": a.record.workspace_id, "workspace_name": a.record.workspace_name,
            "space_type": if a.is_team() { "team" } else if a.record.plan_type.is_some() { "personal" } else { "unknown" },
            "quota": *a.quota.lock().unwrap(),
            "cooldown_until": cooldown.map(|c| c.until),
            "cooldown_estimated": cooldown.is_some_and(|c| c.estimated),
            "using_credits": Self::on_credits(&accounts, a, now) && Some(&a.record.key) == accounts.active.as_ref(),
        })}).collect();
        Ok(
            json!({"logged_in": accounts.active.is_some(), "login_state": *self.login_state.lock().unwrap(), "models": self.models(), "accounts": list, "auto_rotate": accounts.auto_rotate, "fast_mode": accounts.fast_mode}),
        )
    }
    pub fn subscribe_rotations(&self) -> tokio::sync::watch::Receiver<()> {
        self.rotations.subscribe()
    }

    pub async fn discover(&self) -> Result<Vec<String>, AuthError> {
        loop {
            let result = self.discover_with(Self::fetch_models).await;
            if let Err(ref error) = result {
                let account = self.active()?;
                if !account.needs_login.load(Ordering::Acquire)
                    || !matches!(error, AuthError::LoginRequired | AuthError::RefreshUncertain)
                    || !matches!(self.replacement_for(&account).await, Ok(Some(_)))
                {
                    return result;
                }
            } else {
                return result;
            }
        }
    }

    async fn fetch_models(account: Account) -> Result<Value, AuthError> {
        let auth = &account.auth;
        let token = auth.access_token(auth::unix_now()).await?;
        let response = native::client()
            .get(format!("{}/models", native::BASE_URL))
            .query(&[("client_version", native::CATALOG_VERSION)])
            .bearer_auth(token)
            .header("chatgpt-account-id", auth.account_id())
            .header("originator", "harness")
            .send()
            .await
            .map_err(|_| AuthError::Temporary)?;
        if !response.status().is_success() {
            return Err(if matches!(response.status().as_u16(), 401 | 403) {
                AuthError::LoginRequired
            } else {
                AuthError::Temporary
            });
        }
        response.json().await.map_err(|_| AuthError::Temporary)
    }

    async fn discover_with<F, Fut>(&self, fetch: F) -> Result<Vec<String>, AuthError>
    where
        F: FnOnce(Account) -> Fut,
        Fut: std::future::Future<Output = Result<Value, AuthError>>,
    {
        // Capture identity under the operation lock, then release it for OAuth
        // and catalog I/O. Never publish a late response after a switch/relogin.
        let (account, epoch) = {
            let _op = self.operation.lock().await;
            self.load().await?;
            let account = self.active()?;
            (account, self.discovery_epoch.fetch_add(1, Ordering::AcqRel) + 1)
        };
        let result = fetch(account.clone()).await;
        let _op = self.operation.lock().await;
        if self.discovery_epoch.load(Ordering::Acquire) != epoch
            || !self.active().is_ok_and(|a| Arc::ptr_eq(&a.auth, &account.auth))
        {
            return Err(AuthError::DiscoverySuperseded);
        }
        let value = match result {
            Ok(value) => value,
            // A transport interruption is not a capability revocation. Preserve
            // only this account's previously confirmed policy; never infer one.
            Err(e @ (AuthError::Temporary | AuthError::KeyringUnavailable)) => return Err(e),
            Err(error) => {
                account.needs_login.store(true, Ordering::Release);
                self.clear_models();
                return Err(error);
            }
        };
        let catalog = value["models"].as_array().ok_or(AuthError::Temporary)?;
        self.apply_catalog(&account, catalog)
    }

    fn apply_catalog(&self, account: &Account, catalog: &[Value]) -> Result<Vec<String>, AuthError> {
        let models = catalog
            .iter()
            .filter(|m| m["visibility"].as_str() != Some("hide"))
            .filter_map(|m| m["slug"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if models.is_empty() {
            self.clear_models();
            return Err(AuthError::InvalidTokens);
        }
        account.needs_login.store(false, Ordering::Release);
        *self.persistent_policy.lock().unwrap() =
            catalog.iter().find_map(persistent::Policy::from_model).map(|policy| (account.record.key.clone(), policy));
        let metadata = catalog
            .iter()
            .filter_map(|model| {
                let id = model["slug"].as_str()?;
                let levels = model["supported_reasoning_levels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v["effort"].as_str())
                    .filter(|s| *s != "persistent")
                    .map(|s| if s == "none" { "off" } else { s })
                    .collect::<Vec<_>>();
                let supports_vision =
                    model["input_modalities"].as_array().map(|a| a.iter().any(|v| v.as_str() == Some("image")));
                let display_name = model["display_name"].as_str().or_else(|| model["title"].as_str());
                let context_window = model["context_window"]
                    .as_u64()
                    .or_else(|| model["max_context_tokens"].as_u64())
                    .or_else(|| model["context_length"].as_u64());
                let max_output_tokens = model["max_output_tokens"].as_u64();
                let default_thinking =
                    model["default_reasoning_level"].as_str().map(|s| if s == "none" { "off" } else { s });
                Some((
                    id.to_owned(),
                    json!({
                        "supports_effort":!levels.is_empty(),
                        "effort_levels":levels,
                        "input_modalities":model["input_modalities"],
                        "supports_vision": supports_vision,
                        "display_name": display_name,
                        "context_window": context_window,
                        "max_output_tokens": max_output_tokens,
                        "default_thinking": default_thinking
                    }),
                ))
            })
            .collect();
        *self.model_capabilities.lock().unwrap() = metadata;
        *self.models.lock().unwrap() = models.clone();
        Ok(models)
    }
    fn cancel(&self) {
        if let Some(c) = self.pending.lock().unwrap().take() {
            c.cancel();
        }
    }
    fn rotated(&self) {
        self.clear_models();
        self.rotations.send_replace(());
    }

    fn clear_models(&self) {
        self.discovery_epoch.fetch_add(1, Ordering::AcqRel);
        self.models.lock().unwrap().clear();
        self.model_capabilities.lock().unwrap().clear();
        *self.persistent_policy.lock().unwrap() = None;
    }

    async fn install_locked(&self, tokens: TokenSet) -> Result<(), AuthError> {
        self.install(tokens, false).await
    }

    // Legacy login/import replaces the active slot. Add never replaces an account.
    async fn install(&self, tokens: TokenSet, add: bool) -> Result<(), AuthError> {
        self.load().await?;
        let (mut index, old) = {
            let accounts = self.accounts.lock().unwrap();
            let old = if add {
                // Signing in again to an account that needs it replaces that login in place.
                let key = Self::key(&tokens);
                accounts.entries.iter().find(|a| a.record.key == key && a.needs_login.load(Ordering::Acquire)).cloned()
            } else {
                accounts.active().cloned()
            };
            let duplicate = accounts.entries.iter().any(|a| {
                if old.as_ref().is_some_and(|old| old.record.key == a.record.key) {
                    return false;
                }
                a.account_id == tokens.account_id
                    && match (&a.user_id, &tokens.chatgpt_account_user_id) {
                        (Some(a), Some(b)) => a == b,
                        _ => true,
                    }
            });
            if duplicate {
                return Err(AuthError::DuplicateAccount);
            }
            (accounts.index(), old)
        };
        let slot = if index.accounts.is_empty() {
            CURRENT_SLOT.into()
        } else if let Some(old) = &old {
            if old.record.slot == CURRENT_SLOT || old.record.key == Self::key(&tokens) {
                old.record.slot.clone()
            } else {
                format!("acct-{}", Self::key(&tokens))
            }
        } else {
            format!("acct-{}", Self::key(&tokens))
        };
        let record = Self::record(&tokens, slot, Some(quota_now_ms()));
        let account = self.account(&tokens, record.clone())?;
        let position = old.as_ref().and_then(|old| index.accounts.iter().position(|a| a.key == old.record.key));
        if let Some(i) = position {
            index.accounts[i] = record;
        } else {
            index.accounts.push(record);
        }
        if !add || index.active.is_none() {
            index.active = Some(account.record.key.clone());
        }
        let slot_name = account.record.slot.clone();
        let replaces_slot = old.as_ref().is_some_and(|old| old.record.slot == account.record.slot);
        if replaces_slot {
            if let Some(old) = &old {
                old.auth.invalidate().await;
            }
        }
        self.slot_store_async(slot_name.clone(), tokens).await?;
        let index_len = index.accounts.len();
        let next_active = index.active.clone();
        if let Err(error) = self.store_index_async(index).await {
            if !replaces_slot {
                let _ = self.slot_delete_async(slot_name).await;
            }
            return Err(error);
        }
        if !replaces_slot {
            if let Some(old) = &old {
                old.auth.invalidate().await;
            }
        }
        {
            let mut accounts = self.accounts.lock().unwrap();
            if let Some(i) = position {
                accounts.entries[i] = account;
            } else {
                accounts.entries.push(account);
            }
            accounts.active = next_active;
        }
        if !add || index_len == 1 {
            self.clear_models();
        }
        if let Some(old) = old.filter(|_| !replaces_slot) {
            self.slot_delete_async(old.record.slot.clone()).await?;
        }
        Ok(())
    }

    /// Read the login of a marked account again. It stays marked if that fails.
    async fn reread(&self, key: &str) -> Result<(), AuthError> {
        let record = self
            .accounts
            .lock()
            .unwrap()
            .entries
            .iter()
            .find(|a| a.unreadable && a.record.key == key)
            .map(|a| a.record.clone());
        let Some(record) = record else {
            return Ok(());
        };
        let mut tokens = self.slot_load_async(record.slot.clone()).await?.ok_or(AuthError::LoginRequired)?;
        native::recover_identity(&mut tokens);
        let account = self.account(&tokens, record)?;
        if let Some(entry) = self.accounts.lock().unwrap().entries.iter_mut().find(|a| a.record.key == key) {
            *entry = account;
        }
        Ok(())
    }

    pub async fn switch_account(&self, key: &str) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        self.reread(key).await?;
        let (position, changed, index) = {
            let accounts = self.accounts.lock().unwrap();
            let position =
                accounts.entries.iter().position(|a| a.record.key == key).ok_or(AuthError::AccountNotFound)?;
            let changed = accounts.active.as_deref() != Some(key);
            if !changed && accounts.entries[position].record.cooldown.is_none() {
                return Ok(());
            }
            let mut index = accounts.index();
            index.active = Some(key.to_owned());
            index.accounts[position].cooldown = None;
            (position, changed, index)
        };
        let next_active = index.active.clone();
        self.store_index_async(index).await?;
        {
            let mut accounts = self.accounts.lock().unwrap();
            accounts.active = next_active;
            accounts.entries[position].record.cooldown = None;
        }
        if changed {
            self.clear_models();
        }
        Ok(())
    }

    pub async fn set_auto_rotate(&self, enabled: bool) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        let index = {
            let accounts = self.accounts.lock().unwrap();
            let mut index = accounts.index();
            index.auto_rotate = enabled;
            index
        };
        self.store_index_async(index).await?;
        self.accounts.lock().unwrap().auto_rotate = enabled;
        Ok(())
    }

    pub async fn set_fast_mode(&self, mode: FastMode) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        let index = {
            let accounts = self.accounts.lock().unwrap();
            let mut index = accounts.index();
            index.fast_mode = mode;
            index
        };
        self.store_index_async(index).await?;
        self.accounts.lock().unwrap().fast_mode = mode;
        Ok(())
    }

    fn apply_service_tier(&self, wire: &mut WireRequest, account: &Account) -> Result<(), ProviderError> {
        let mode = self.accounts.lock().unwrap().fast_mode;
        let priority = match mode {
            FastMode::Off => false,
            FastMode::TeamOnly => account.is_team(),
            FastMode::All => true,
        };
        let payload = wire.payload.as_object_mut().expect("Codex request object");
        if priority {
            payload.insert("service_tier".into(), json!("priority"));
        } else {
            payload.remove("service_tier");
        }
        wire.wire_hash = crate::compute_wire_hash(&wire.payload)?;
        Ok(())
    }

    // Called only at the start of a turn that already needs a fresh cache.
    pub async fn rotate_at_cache_boundary(&self) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        let index = {
            let accounts = self.accounts.lock().unwrap();
            if !accounts.auto_rotate {
                return Ok(());
            }
            let now = quota_now_ms();
            let Some(active) = accounts.active() else {
                return Ok(());
            };
            // Running on credits: go back to a subscription account as soon as one has quota again.
            let back = if Self::on_credits(&accounts, active, now) {
                accounts.alternate_subscription(active, now)
            } else {
                None
            };
            let used = active.usage_pressure(now).filter(|used| *used >= 90.0);
            if used.is_none() && back.is_none() {
                return Ok(());
            }
            back.or_else(|| {
                accounts
                    .alternate(active, now)
                    .filter(|a| a.usage_pressure(now).is_some_and(|pressure| used.is_some_and(|used| pressure < used)))
            })
            .map(|next| {
                let mut index = accounts.index();
                index.active = Some(next.record.key.clone());
                index
            })
        };
        if let Some(index) = index {
            let next_active = index.active.clone();
            self.store_index_async(index).await?;
            self.accounts.lock().unwrap().active = next_active;
            self.rotated();
        }
        Ok(())
    }

    async fn replacement_for(&self, bound: &Account) -> Result<Option<Account>, ProviderError> {
        let _op = self.operation.lock().await;
        let (next, index) = {
            let accounts = self.accounts.lock().unwrap();
            let now = quota_now_ms();
            if !accounts.auto_rotate {
                return Ok(None);
            }
            let Some(current) = accounts.entries.iter().find(|a| Arc::ptr_eq(&a.auth, &bound.auth)) else {
                return Err(provider_error(AuthError::LoginRequired));
            };
            if current.eligible(now) {
                return Ok(None);
            }
            // Out of subscription quota: stay on credits unless a subscription account has recovered.
            if accounts.credits_fallback
                && current.credits_ok(now)
                && accounts.alternate_subscription(current, now).is_none()
            {
                return Ok(None);
            }
            let next = accounts.alternate(current, now).cloned().ok_or_else(|| accounts.all_cooling(now))?;
            if current.needs_login.load(Ordering::Acquire) {
                eprintln!("[chatgpt] 当前账号需要重新登录，已跳过并切换至可用账号");
            }
            let index = (accounts.active.as_ref() == Some(&bound.record.key)).then(|| {
                let mut index = accounts.index();
                index.active = Some(next.record.key.clone());
                index
            });
            (next, index)
        };
        if let Some(index) = index {
            let next_active = index.active.clone();
            self.store_index_async(index).await.map_err(provider_error)?;
            self.accounts.lock().unwrap().active = next_active;
            self.rotated();
        }
        Ok(Some(next))
    }

    async fn on_exhausted(
        &self,
        failed: &Account,
        error: &ProviderError,
        retry: bool,
    ) -> Result<Option<Account>, ProviderError> {
        let ProviderError::RateLimited { message, retry_after_ms } = error else {
            return Ok(None);
        };
        if !message
            .split_once('{')
            .and_then(|(_, json)| serde_json::from_str::<Value>(&format!("{{{json}")).ok())
            .is_some_and(|value| value["quota_exhausted"] == true)
        {
            return Ok(None);
        }
        self.deny_credits(failed, message, *retry_after_ms);
        let _op = self.operation.lock().await;
        let (position, now, cooldown, index, next) = {
            let accounts = self.accounts.lock().unwrap();
            if !accounts.auto_rotate {
                return Ok(None);
            }
            let Some(position) = accounts.entries.iter().position(|a| Arc::ptr_eq(&a.auth, &failed.auth)) else {
                return Ok(None);
            };
            let now = quota_now_ms();
            let reset = crate::quota_reset_from_message(message, now)
                .or_else(|| {
                    retry_after_ms
                        .and_then(|ms| i64::try_from(ms).ok())
                        .filter(|ms| *ms > 0)
                        .and_then(|ms| now.checked_add(ms))
                })
                .or_else(|| failed.quota_reset(now));
            let cooldown = Cooldown::from_reset(now, reset, accounts.entries[position].record.cooldown);
            let mut index = accounts.index();
            index.accounts[position].cooldown = Some(cooldown);
            let next = accounts.alternate(failed, now).cloned();
            if accounts.active.as_deref() == Some(failed.record.key.as_str()) {
                if let Some(a) = &next {
                    index.active = Some(a.record.key.clone());
                }
            }
            (position, now, cooldown, index, next)
        };
        let next_active = index.active.clone();
        self.store_index_async(index).await.map_err(provider_error)?;
        let (rotated, all_cooling) = {
            let mut accounts = self.accounts.lock().unwrap();
            accounts.entries[position].record.cooldown = Some(cooldown);
            let rotated = if accounts.active != next_active {
                accounts.active = next_active;
                true
            } else {
                false
            };
            let all_cooling = next.is_none().then(|| accounts.all_cooling(now));
            (rotated, all_cooling)
        };
        if rotated {
            self.rotated();
        }
        if let Some(err) = all_cooling {
            return Err(err);
        }
        Ok(next.filter(|_| retry))
    }

    pub async fn delete_account(&self, key: &str) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        self.delete_locked(key).await
    }

    async fn delete_locked(&self, key: &str) -> Result<(), AuthError> {
        let (account, mut index) = {
            let accounts = self.accounts.lock().unwrap();
            let account =
                accounts.entries.iter().find(|a| a.record.key == key).cloned().ok_or(AuthError::AccountNotFound)?;
            (account, accounts.index())
        };
        index.accounts.retain(|a| a.key != key);
        let was_active = index.active.as_deref() == Some(key);
        if was_active {
            index.active = index.accounts.first().map(|a| a.key.clone());
        }
        let next_active = index.active.clone();
        self.store_index_async(index).await?;
        {
            let mut accounts = self.accounts.lock().unwrap();
            accounts.entries.retain(|a| a.record.key != key);
            accounts.active = next_active;
        }
        account.auth.invalidate().await;
        if was_active {
            self.clear_models();
        }
        self.slot_delete_async(account.record.slot.clone()).await
    }
    pub async fn import_codex(&self) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        let home =
            std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).ok_or(AuthError::InvalidConfig)?;
        let path = std::path::PathBuf::from(home).join(".codex/auth.json");
        let metadata = tokio::fs::metadata(&path).await.map_err(|_| AuthError::LoginRequired)?;
        if metadata.len() > 1024 * 1024 {
            return Err(AuthError::InvalidTokens);
        }
        let text = tokio::fs::read_to_string(path).await.map_err(|_| AuthError::LoginRequired)?;
        let tokens = native::parse_codex_auth(&text)?;
        self.cancel();
        self.install_locked(tokens).await?;
        *self.login_state.lock().unwrap() = "complete".into();
        Ok(())
    }
    pub async fn logout(&self) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.cancel();
        *self.login_state.lock().unwrap() = "idle".into();
        self.load().await?;
        let key = self.accounts.lock().unwrap().active.clone();
        if let Some(key) = key {
            self.delete_locked(&key).await?;
        }
        Ok(())
    }
    async fn finish_login(&self, cancel: &CancellationToken, result: Result<TokenSet, AuthError>, add: bool) {
        let _op = self.operation.lock().await;
        if cancel.is_cancelled() {
            return;
        }
        let result = match result {
            Ok(tokens) => self.install(tokens, add).await,
            Err(e) => Err(e),
        };
        *self.login_state.lock().unwrap() = match result {
            Ok(()) => "complete".into(),
            Err(e) => e.to_string(),
        };
        self.pending.lock().unwrap().take();
    }
    pub async fn browser_begin(self: &Arc<Self>, add: bool) -> Result<Value, AuthError> {
        let _op = self.operation.lock().await;
        let listener = match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 1455)).await {
            Ok(l) => l,
            Err(_) => {
                TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 1457)).await.map_err(|_| AuthError::InvalidConfig)?
            }
        };
        let port = listener.local_addr().map_err(|_| AuthError::InvalidConfig)?.port();
        let (attempt, url) = AuthorizationAttempt::begin(native::browser_config(port))?;
        let url = native::browser_url(&url)?;
        self.cancel();
        let cancel = CancellationToken::new();
        *self.pending.lock().unwrap() = Some(cancel.clone());
        *self.login_state.lock().unwrap() = "pending_browser".into();
        let this = self.clone();
        tokio::spawn(async move {
            let result = tokio::select! {_ = cancel.cancelled()=>return,r=timeout(Duration::from_secs(300),receive_callback(listener,port,attempt,this.oauth.clone()))=>r.unwrap_or(Err(AuthError::ExpiredAttempt))};
            this.finish_login(&cancel, result, add).await;
        });
        Ok(json!({"authorization_url":url,"expires_in":300,"method":"browser"}))
    }
    pub async fn device_begin(self: &Arc<Self>, add: bool) -> Result<Value, AuthError> {
        let _op = self.operation.lock().await;
        let value = self.oauth.device_begin().await?;
        let id = value["device_auth_id"].as_str().ok_or(AuthError::InvalidTokens)?.to_owned();
        let code = value["user_code"]
            .as_str()
            .or_else(|| value["usercode"].as_str())
            .ok_or(AuthError::InvalidTokens)?
            .to_owned();
        let interval = value["interval"]
            .as_u64()
            .or_else(|| value["interval"].as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(5)
            .clamp(1, 900);
        self.cancel();
        let cancel = CancellationToken::new();
        *self.pending.lock().unwrap() = Some(cancel.clone());
        *self.login_state.lock().unwrap() = "pending_device".into();
        let this = self.clone();
        let prompt_code = code.clone();
        tokio::spawn(async move {
            let work = async {
                loop {
                    tokio::time::sleep(Duration::from_secs(interval + 3)).await;
                    if let Some(tokens) = this.oauth.device_poll(&id, &code).await? {
                        break Ok(tokens);
                    }
                }
            };
            let result = tokio::select! {_ = cancel.cancelled()=>return,r=timeout(Duration::from_secs(900),work)=>r.unwrap_or(Err(AuthError::ExpiredAttempt))};
            this.finish_login(&cancel, result, add).await;
        });
        Ok(
            json!({"verification_url":format!("{}/codex/device",native::ISSUER),"user_code":prompt_code,"interval":interval,"expires_in":900,"method":"device"}),
        )
    }
    /// Read-only live probe: isolate a Team account and never refresh its credential.
    #[doc(hidden)]
    pub async fn team_probe_provider(self: &Arc<Self>, mode: FastMode) -> Result<Arc<dyn RequestProvider>, AuthError> {
        struct ReadOnly(TokenSet);
        impl TokenKeyring for ReadOnly {
            fn load(&self) -> Result<Option<TokenSet>, AuthError> {
                Ok(Some(self.0.clone()))
            }
            fn store(&self, _: &TokenSet) -> Result<(), AuthError> {
                Err(AuthError::KeyringUnavailable)
            }
        }
        struct NoRefresh;
        impl OAuthTransport for NoRefresh {
            fn exchange(&self, _: CodeExchange) -> BoxFuture<Result<TokenSet, AuthError>> {
                Box::pin(async { Err(AuthError::LoginRequired) })
            }
            fn refresh(&self, _: TokenSet) -> BoxFuture<Result<TokenSet, AuthError>> {
                Box::pin(async { Err(AuthError::LoginRequired) })
            }
        }
        let _op = self.operation.lock().await;
        self.load().await?;
        let team_accounts: Vec<Account> = {
            let accounts = self.accounts.lock().unwrap();
            accounts.entries.iter().filter(|a| a.is_team()).cloned().collect()
        };
        for mut account in team_accounts {
            let Some(tokens) = self.slot_load_async(account.record.slot.clone()).await? else { continue };
            if tokens.expires_at_secs <= auth::unix_now() + 180 {
                continue;
            }
            account.auth = Arc::new(AuthManager::new(
                true,
                native::ISSUER.into(),
                tokens.account_id.clone(),
                Arc::new(ReadOnly(tokens)),
                Arc::new(NoRefresh),
            )?);
            let isolated = Arc::new(Self {
                accounts: Mutex::new(Accounts {
                    active: Some(account.record.key.clone()),
                    entries: vec![account],
                    auto_rotate: false,
                    fast_mode: mode,
                    credits_fallback: false,
                }),
                loaded: AtomicBool::new(true),
                ..Default::default()
            });
            return Ok(isolated.provider(None));
        }
        Err(AuthError::LoginRequired)
    }

    pub fn provider(self: &Arc<Self>, resolver: Option<Arc<dyn ImageResolver>>) -> Arc<dyn RequestProvider> {
        Arc::new(SessionProvider { session: self.clone(), resolver, prepared: self.prepared.clone() })
    }
    fn stream_client(&self) -> Result<&reqwest::Client, AuthError> {
        if let Some(client) = self.stream_client.get() {
            return Ok(client);
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| AuthError::Temporary)?;
        Ok(self.stream_client.get_or_init(|| client))
    }
    fn adapter_for(
        &self,
        account: &Account,
        resolver: Option<Arc<dyn ImageResolver>>,
    ) -> Result<ChatGptProvider, AuthError> {
        let quota = account.quota.clone();
        // Share sockets/TLS only. Observers, credentials and prepared replay
        // bindings stay scoped to the account that actually sent the request.
        let client = self.stream_client()?;
        let transport =
            crate::ReqwestTransport::with_client(client.clone()).with_header_observer(Arc::new(move |headers| {
                quota.lock().unwrap().observe(headers, quota_now_ms());
            }));
        let transport: Arc<dyn crate::HttpTransport> = Arc::new(transport);
        #[cfg(test)]
        let transport = self.transport.clone().unwrap_or(transport);
        let mut provider = ChatGptProvider::with_transport(
            ChatGptConfig { enabled: true, responses_url: native::RESPONSES_URL.into() },
            account.auth.clone(),
            transport,
        )?;
        if let Some(resolver) = resolver {
            provider = provider.with_image_resolver(resolver);
        }
        Ok(provider)
    }
}
#[derive(Clone)]
struct PreparedBinding {
    key: String,
    account: Account,
    provider: Arc<ChatGptProvider>,
    replay: Option<Value>,
    in_flight: usize,
}
type PreparedAdapters = std::collections::VecDeque<PreparedBinding>;

struct PreparedInFlightGuard {
    bindings: Arc<Mutex<PreparedAdapters>>,
    key: Option<String>,
}

impl Drop for PreparedInFlightGuard {
    fn drop(&mut self) {
        if let Some(key) = &self.key {
            if let Ok(mut guard) = self.bindings.lock() {
                if let Some(entry) = guard.iter_mut().rev().find(|b| &b.key == key) {
                    entry.in_flight = entry.in_flight.saturating_sub(1);
                }
            }
        }
    }
}

struct SessionProvider {
    session: Arc<ChatGptSession>,
    resolver: Option<Arc<dyn ImageResolver>>,
    prepared: Arc<Mutex<PreparedAdapters>>,
}
impl RequestProvider for SessionProvider {
    fn capabilities(&self) -> RequestCapabilities {
        ChatGptProvider::subscription_capabilities()
    }
    fn prepare(&self, mut r: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.session.ensure_loaded_sync().map_err(provider_error)?;
        let account = self.session.active().map_err(provider_error)?;
        // The handoff is a local checkpoint, not permission to forward an old
        // account's encrypted reasoning. Preserve public text and tool history.
        if let Some(boundary) = r.messages.iter().rposition(|m| {
            m.native_items.iter().any(|item| {
                item.backend == "harness"
                    && item.kind == "job_notification"
                    && item.payload["kind"] == "quota.resume"
                    && item.payload["persistent_handoff"].is_object()
            })
        }) {
            if !self.session.is_persistent_run(r.run_id.as_str())
                && r.messages[boundary + 1..].iter().all(|m| m.role != harness_types::Role::User)
            {
                let target = r.messages[boundary].native_items.iter().find_map(|item| {
                    item.payload["persistent_handoff"]["to"].as_str().and_then(|to| to.strip_prefix("gpt:"))
                });
                if target != Some(account.record.key.as_str())
                    || r.thinking != harness_types::ThinkingLevel::Persistent
                    || !self.session.persistent_target_ready(&account.record.key)
                {
                    return Err(persistent::unavailable());
                }
            }
            for message in &mut r.messages[..boundary] {
                message.native_items.retain(|i| i.kind != "reasoning");
            }
        }
        let deadline = if r.thinking == harness_types::ThinkingLevel::Persistent {
            if r.model_id != persistent::MODEL || r.quota_bucket_id.0 == "prefetch" {
                return Err(persistent::unavailable());
            }
            let deadline = self.session.persistent_deadline(&account, r.run_id.as_str())?;
            // Reuse the ordinary content/tool codec, then replace the wire's reasoning object.
            // An intermediate conventional effort is never sent.
            r.thinking = harness_types::ThinkingLevel::Max;
            Some(deadline)
        } else {
            None
        };
        let mut table = None;
        if let Some(capability) = self.session.model_capabilities.lock().unwrap().get(&r.model_id) {
            use crate::capabilities::{advertised_upper_effort, CapabilityTable, DynamicModelCapabilities};
            use harness_types::ThinkingLevel;
            if let Some(raw) = capability["effort_levels"].as_array() {
                let mut levels: Vec<ThinkingLevel> =
                    raw.iter().filter_map(|level| serde_json::from_value(level.clone()).ok()).collect();
                if levels.is_empty() && r.thinking == ThinkingLevel::Max {
                    levels.push(ThinkingLevel::Off);
                }
                if let Some(effort) = advertised_upper_effort(&levels, r.thinking) {
                    r.thinking = effort;
                } else if !raw.is_empty() && !levels.contains(&r.thinking) {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: "ChatGPT model does not advertise the requested reasoning effort".into(),
                    });
                }
                if !levels.is_empty() {
                    let mut capabilities = CapabilityTable::default();
                    let patch =
                        DynamicModelCapabilities { supported_thinking_levels: Some(levels), ..Default::default() };
                    capabilities.register_or_fold_provider_models(
                        "chatgpt",
                        "chatgpt",
                        std::slice::from_ref(&r.model_id),
                        &[(r.model_id.clone(), patch)].into_iter().collect(),
                        None,
                    );
                    table = Some(capabilities);
                }
            }
            if capability["input_modalities"].as_array().is_some_and(|m| !m.iter().any(|v| v == "image"))
                && r.messages.iter().flat_map(|m| &m.blocks).any(|b| matches!(b, harness_types::Block::Image { .. }))
            {
                return Err(ProviderError::CapabilityUnsupported {
                    capability: "ChatGPT model does not advertise image input".into(),
                });
            }
        }
        let provider = Arc::new(self.session.adapter_for(&account, self.resolver.clone()).map_err(provider_error)?);
        let mut wire = match table.as_ref() {
            Some(table) => provider.prepare_with_capability_table(r, table)?,
            None => provider.prepare(r)?,
        };
        if let Some(deadline) = deadline {
            persistent::encode(&mut wire.payload, deadline)?;
        } else {
            adapter::instructions_as_developer(&mut wire.payload);
        }
        self.session.apply_service_tier(&mut wire, &account)?;
        let key = format!("{}:{}", wire.request_key, wire.wire_hash);
        let mut prepared = self.prepared.lock().unwrap();
        if prepared.len() >= 512 {
            // Only evict idle entries so active/in-flight requests never lose their binding.
            if let Some(idx) = prepared.iter().position(|b| b.in_flight == 0) {
                prepared.remove(idx);
            }
        }
        prepared.push_back(PreparedBinding { key, account, provider, replay: None, in_flight: 0 });
        Ok(wire)
    }
    fn start(&self, mut r: WireRequest, c: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let key = format!("{}:{}", r.request_key, r.wire_hash);
        let prepared = {
            let mut guard = self.prepared.lock().unwrap();
            if let Some(entry) = guard.iter_mut().rev().find(|b| b.key == key) {
                entry.in_flight += 1;
                Some((entry.key.clone(), entry.account.clone(), entry.provider.clone(), entry.replay.clone()))
            } else {
                None
            }
        };
        let session = self.session.clone();
        let resolver = self.resolver.clone();
        let bindings = self.prepared.clone();
        Box::pin(async move {
            let has_cached_binding = prepared.is_some();
            let _in_flight_guard =
                PreparedInFlightGuard { bindings: bindings.clone(), key: has_cached_binding.then(|| key.clone()) };
            let (key, mut account, mut provider, replay) = match prepared {
                Some(found) => found,
                None => {
                    if r.payload.get("max_output_tokens").is_some() {
                        return Err(ProviderError::Protocol {
                            message: "ChatGPT keepalive request binding is no longer cached; re-prepare required"
                                .into(),
                        });
                    }
                    session.load().await.map_err(provider_error)?;
                    let active = session.active().map_err(provider_error)?;
                    let provider = Arc::new(session.adapter_for(&active, resolver.clone()).map_err(provider_error)?);
                    (key, active, provider, None)
                }
            };
            // Keepalive lowers the output cap on the exact wire; never move that probe to another account.
            if r.payload.get("max_output_tokens").is_some() {
                if let Some(mut payload) = replay {
                    payload["max_output_tokens"] = r.payload["max_output_tokens"].clone();
                    r.payload = payload;
                }
                return provider.start(r, c).await;
            }
            let persistent = persistent::is_wire(&r.payload);
            if persistent {
                let active = session.active().map_err(provider_error)?;
                if !Arc::ptr_eq(&active.auth, &account.auth) || session.persistent_policy_for(&account).is_none() {
                    return Err(persistent::unavailable());
                }
            }
            if persistent {
                // A persistent run is pinned to its account (no state moves between accounts), so a
                // full subscription window must stop the request here: the next request would be
                // billed as credits. The quota flow wraps the run and hands off to another account.
                let now = quota_now_ms();
                let full = account.usage_pressure(now).is_some_and(|used| used >= 100.0);
                let cooling = account.cooldown(now).map(|c| c.until);
                let on_credits = {
                    let accounts = session.accounts.lock().unwrap();
                    accounts.credits_fallback && account.credits_ok(now)
                };
                if (full || cooling.is_some()) && !on_credits {
                    let reset = account.quota_reset(now).or(cooling);
                    return Err(ProviderError::RateLimited {
                        message: format!(
                            "HTTP 429 {}",
                            json!({"type":"subscription_reset","quota_exhausted":true,"reset_at_ms":reset})
                        ),
                        retry_after_ms: reset.and_then(|at| u64::try_from(at.saturating_sub(now)).ok()),
                    });
                }
            }
            let replacement = if persistent { None } else { session.replacement_for(&account).await? };
            if let Some(next) = replacement {
                provider = Arc::new(session.adapter_for(&next, resolver.clone()).map_err(provider_error)?);
                account = next;
                session.apply_service_tier(&mut r, &account)?;
            }
            let mut replay_wire = r.clone();
            let max_rotations = session.accounts.lock().unwrap().entries.len().max(1);
            let mut tried = std::collections::HashSet::from([account.record.key.clone()]);
            let mut rotations = 0usize;
            let result = loop {
                let error = match provider.start(r.clone(), c.clone()).await {
                    Ok(stream) => break Ok(stream),
                    Err(error) => error,
                };
                let login = matches!(error, ProviderError::AuthRequired { .. });
                if login {
                    account.needs_login.store(true, Ordering::Release);
                }
                if persistent {
                    if let ProviderError::RateLimited { message, retry_after_ms } = &error {
                        if message.contains("quota_exhausted") {
                            session.deny_credits(&account, message, *retry_after_ms);
                        }
                    }
                    return Err(error);
                }
                if rotations >= max_rotations {
                    return Err(error);
                }
                let next = if login {
                    session.replacement_for(&account).await?
                } else {
                    session.on_exhausted(&account, &error, true).await?
                };
                let Some(next) = next.filter(|candidate| tried.insert(candidate.record.key.clone())) else {
                    return Err(error);
                };
                rotations += 1;
                provider = Arc::new(session.adapter_for(&next, resolver.clone()).map_err(provider_error)?);
                account = next;
                session.apply_service_tier(&mut r, &account)?;
                replay_wire = r.clone();
            };
            if !persistent && account.record.cooldown.is_some_and(|c| c.estimated) {
                // Clear only this account's expired estimate, never a newer concurrent rejection.
                let _op = session.operation.lock().await;
                let candidate = {
                    let accounts = session.accounts.lock().unwrap();
                    accounts
                        .entries
                        .iter()
                        .position(|a| {
                            Arc::ptr_eq(&a.auth, &account.auth)
                                && a.record.cooldown.is_some_and(|c| c.estimated && c.until <= quota_now_ms())
                        })
                        .map(|i| {
                            let mut index = accounts.index();
                            index.accounts[i].cooldown = None;
                            (i, index)
                        })
                };
                if let Some((i, index)) = candidate {
                    if session.store_index_async(index).await.is_ok() {
                        session.accounts.lock().unwrap().entries[i].record.cooldown = None;
                    }
                }
            }
            account.needs_login.store(false, Ordering::Release);
            let account_ref = metering_account_ref(&account.record.key);
            if let Some(binding) = bindings.lock().unwrap().iter_mut().rev().find(|b| b.key == key) {
                binding.account = account;
                binding.provider = provider;
                binding.replay = Some(replay_wire.payload);
            }
            result.map(|inner| Box::pin(MeteredAccountStream { account_ref: Some(account_ref), inner }) as ModelStream)
        })
    }
}

fn metering_account_ref(local_key: &str) -> String {
    blake3::Hash::from_bytes(blake3::derive_key("Minar metering account reference v1", local_key.as_bytes()))
        .to_hex()
        .to_string()
}

struct MeteredAccountStream {
    account_ref: Option<String>,
    inner: ModelStream,
}
impl futures_core::Stream for MeteredAccountStream {
    type Item = Result<harness_types::ModelEvent, ProviderError>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if let Some(account_ref) = self.account_ref.take() {
            return std::task::Poll::Ready(Some(Ok(harness_types::ModelEvent::NativeItemCaptured {
                item: harness_types::NativeItem {
                    backend: "chatgpt".into(),
                    kind: "metering_account".into(),
                    payload: json!({"account_ref": account_ref}),
                },
            })));
        }
        self.inner.as_mut().poll_next(cx)
    }
}

fn provider_error(e: AuthError) -> ProviderError {
    if matches!(e, AuthError::Temporary | AuthError::KeyringUnavailable) {
        return ProviderError::Transport { message: e.to_string(), retryable: e == AuthError::Temporary };
    }
    ProviderError::AuthRequired { message: format!("{e}; sign in again or explicitly select CPA / API key") }
}
async fn receive_callback(
    listener: TcpListener,
    port: u16,
    attempt: AuthorizationAttempt,
    oauth: Arc<NativeOAuth>,
) -> Result<TokenSet, AuthError> {
    loop {
        let (mut socket, peer) = listener.accept().await.map_err(|_| AuthError::Temporary)?;
        if !peer.ip().is_loopback() {
            continue;
        }
        let mut bytes = Vec::new();
        let read = timeout(Duration::from_secs(5), async {
            loop {
                let mut chunk = [0; 1024];
                let n = socket.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..n]);
                if bytes.len() > 8192 || bytes.windows(4).any(|b| b == b"\r\n\r\n") {
                    break;
                }
            }
            Ok::<(), std::io::Error>(())
        })
        .await;
        if !matches!(read, Ok(Ok(()))) || bytes.len() > 8192 {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let path = text.lines().next().and_then(|l| l.strip_prefix("GET ")).and_then(|l| l.split_whitespace().next());
        let Some(path) = path.filter(|p| p.starts_with("/auth/callback?")) else {
            let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            continue;
        };
        let result = match attempt.finish(&format!("http://127.0.0.1:{port}{path}")) {
            Ok(exchange) => oauth.exchange(exchange).await,
            Err(e) => Err(e),
        };
        let body = if result.is_ok() {
            "ChatGPT authorization received. Return to Harness to check sign-in status."
        } else {
            "ChatGPT sign-in failed. Return to Harness and start again."
        };
        let response=format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
        let _ = socket.write_all(response.as_bytes()).await;
        return result;
    }
}
