//! Requests of the harness, bound to the account they were prepared for.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use harness_types::{PreparedRequest, ProviderError, RequestCapabilities, ThinkingLevel, WireRequest};
use serde_json::{json, Value};
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

use super::super::adapter::{self, ChatGptConfig, ChatGptProvider};
use super::super::auth::AuthError;
use super::super::socket::{HeaderObserver, SocketTransport};
use super::super::{native, persistent};
use super::accounts::{quota_now_ms, Account};
use super::ChatGptSession;
use crate::capabilities::{advertised_upper_effort, DynamicModelCapabilities};
use crate::responses::freeform;
use crate::{BoxFuture, CapabilityTable, ImageResolver, ModelStream, RequestProvider};

impl ChatGptSession {
    pub(super) fn persistent_policy_for(&self, account: &Account) -> Option<persistent::Policy> {
        self.persistent_policy
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(key, _)| key == &account.record.key)
            .map(|(_, policy)| policy.clone())
    }

    pub fn persistent_fork_deadline(&self, run: &str) -> Option<String> {
        let (account, start) = self.persistent_runs.lock().unwrap().get(run)?.clone();
        let policy = self.persistent_policy.lock().unwrap();
        let (_, policy) = policy.as_ref().filter(|(key, _)| *key == account)?;
        Some(persistent::deadline_text(start + chrono::Duration::seconds(policy.budget_seconds)))
    }

    pub fn is_persistent_run(&self, run_id: &str) -> bool {
        self.persistent_runs.lock().unwrap().contains_key(run_id)
    }

    pub(super) fn persistent_deadline(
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

    pub fn provider(self: &Arc<Self>, resolver: Option<Arc<dyn ImageResolver>>) -> Arc<dyn RequestProvider> {
        Arc::new(SessionProvider { session: self.clone(), resolver, prepared: self.prepared.clone() })
    }

    pub(super) fn stream_client(&self) -> Result<&reqwest::Client, AuthError> {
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
        let observer: HeaderObserver = Arc::new(move |headers| quota.lock().unwrap().observe(headers, quota_now_ms()));
        let http = crate::ReqwestTransport::with_client(client.clone()).with_header_observer(Arc::clone(&observer));
        let transport: Arc<dyn crate::HttpTransport> = Arc::new(SocketTransport {
            http: Arc::new(http),
            client: client.clone(),
            sockets: Arc::clone(&self.sockets),
            observer,
        });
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
pub(super) struct PreparedBinding {
    pub(super) key: String,
    pub(super) account: Account,
    pub(super) provider: Arc<ChatGptProvider>,
    /// The tier the request went out in. A keep-alive repeats it.
    pub(super) fast: bool,
    pub(super) in_flight: usize,
}

pub(super) fn set_service_tier(payload: &mut Value, fast: bool) {
    let payload = payload.as_object_mut().expect("Codex request object");
    if fast {
        payload.insert("service_tier".into(), json!("priority"));
    } else {
        payload.remove("service_tier");
    }
}

pub(super) type PreparedAdapters = std::collections::VecDeque<PreparedBinding>;

/// Keeps the binding of a request that is being started.
struct PreparedInFlightGuard {
    bindings: Arc<Mutex<PreparedAdapters>>,
    key: String,
}

impl Drop for PreparedInFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.bindings.lock() {
            if let Some(entry) = guard.iter_mut().rev().find(|b| b.key == self.key) {
                entry.in_flight = entry.in_flight.saturating_sub(1);
            }
        }
    }
}

pub(super) struct SessionProvider {
    pub(super) session: Arc<ChatGptSession>,
    pub(super) resolver: Option<Arc<dyn ImageResolver>>,
    pub(super) prepared: Arc<Mutex<PreparedAdapters>>,
}

impl SessionProvider {
    fn prepare_request(
        &self,
        mut r: PreparedRequest,
        child_account: Option<&str>,
    ) -> Result<WireRequest, ProviderError> {
        self.session.ensure_loaded_sync()?;
        let account = self.session.active()?;
        self.check_handoff(&account, &mut r)?;
        let persistent = r.thinking == ThinkingLevel::Persistent;
        let deadline = self.take_persistent(&account, &mut r, child_account)?;
        let table = self.fit_model(&mut r)?;
        let provider = Arc::new(self.session.adapter_for(&account, self.resolver.clone())?);
        let mut wire = provider.write(&r, table.as_ref().unwrap_or(CapabilityTable::shared()))?;
        if persistent {
            persistent::encode(&mut wire.payload, deadline)?;
        } else {
            adapter::instructions_as_developer(&mut wire.payload);
            freeform::encode(&mut wire.payload);
        }
        let fast = self.session.uses_fast_tier(&account);
        set_service_tier(&mut wire.payload, fast);
        wire.wire_hash = crate::compute_wire_hash(&wire.payload)?;
        let key = format!("{}:{}", wire.request_key, wire.wire_hash);
        self.remember(PreparedBinding { key, account, provider, fast, in_flight: 0 });
        Ok(wire)
    }

    /// The handoff to a fresh Persistent run is a local checkpoint, not permission to forward an old
    /// account's encrypted reasoning. Public text and the tool history stay.
    fn check_handoff(&self, account: &Account, r: &mut PreparedRequest) -> Result<(), ProviderError> {
        let Some(boundary) = r.messages.iter().rposition(|m| {
            m.native_items.iter().any(|item| {
                item.backend == "harness"
                    && item.kind == "job_notification"
                    && item.payload["kind"] == "quota.resume"
                    && item.payload["persistent_handoff"].is_object()
            })
        }) else {
            return Ok(());
        };
        if !self.session.is_persistent_run(r.run_id.as_str())
            && r.messages[boundary + 1..].iter().all(|m| m.role != harness_types::Role::User)
        {
            let target = r.messages[boundary].native_items.iter().find_map(|item| {
                item.payload["persistent_handoff"]["to"].as_str().and_then(|to| to.strip_prefix("gpt:"))
            });
            if target != Some(account.record.key.as_str())
                || r.thinking != ThinkingLevel::Persistent
                || !self.session.persistent_target_ready(&account.record.key)
            {
                return Err(persistent::unavailable());
            }
        }
        for message in &mut r.messages[..boundary] {
            message.native_items.retain(|i| i.kind != "reasoning");
        }
        Ok(())
    }

    /// The deadline of a Persistent run, None for every other level. The content and the tools of
    /// such a run are written like any other, then the reasoning object is replaced: the level
    /// written here is never sent.
    fn take_persistent(
        &self,
        account: &Account,
        r: &mut PreparedRequest,
        child_account: Option<&str>,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, ProviderError> {
        if r.thinking != ThinkingLevel::Persistent {
            return Ok(None);
        }
        if r.model_id != persistent::MODEL || r.quota_bucket_id.0 == "prefetch" {
            return Err(persistent::unavailable());
        }
        r.thinking = ThinkingLevel::Max;
        if let Some(key) = child_account {
            if key != account.record.key || self.session.persistent_policy_for(account).is_none() {
                return Err(persistent::unavailable());
            }
            return Ok(None);
        }
        self.session.persistent_deadline(account, r.run_id.as_str()).map(Some)
    }

    /// Moves the level to one the model advertises. The table says which these are.
    fn fit_model(&self, r: &mut PreparedRequest) -> Result<Option<CapabilityTable>, ProviderError> {
        let known = self.session.model_capabilities.lock().unwrap();
        let Some(capability) = known.get(&r.model_id) else {
            return Ok(None);
        };
        let mut table = None;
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
                let patch = DynamicModelCapabilities { supported_thinking_levels: Some(levels), ..Default::default() };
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
        Ok(table)
    }

    fn remember(&self, binding: PreparedBinding) {
        let mut prepared = self.prepared.lock().unwrap();
        if prepared.len() >= 512 {
            // Only evict idle entries so active/in-flight requests never lose their binding.
            if let Some(idx) = prepared.iter().position(|b| b.in_flight == 0) {
                prepared.remove(idx);
            }
        }
        prepared.push_back(binding);
    }

    /// What this request was prepared for. It is not forgotten while the guard lives.
    fn binding(&self, key: &str) -> Option<(PreparedBinding, PreparedInFlightGuard)> {
        let mut prepared = self.prepared.lock().unwrap();
        let entry = prepared.iter_mut().rev().find(|b| b.key == key)?;
        entry.in_flight += 1;
        Some((entry.clone(), PreparedInFlightGuard { bindings: self.prepared.clone(), key: key.to_owned() }))
    }
}

impl RequestProvider for SessionProvider {
    fn capabilities(&self) -> RequestCapabilities {
        ChatGptProvider::subscription_capabilities()
    }

    fn prepare(&self, r: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.prepare_request(r, None)
    }

    fn prepare_persistent_child(
        &self,
        r: PreparedRequest,
        _table: &CapabilityTable,
        account: &str,
    ) -> Result<WireRequest, ProviderError> {
        self.prepare_request(r, Some(account))
    }

    fn start(&self, request: WireRequest, cancel: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let key = format!("{}:{}", request.request_key, request.wire_hash);
        let bound = self.binding(&key);
        let (session, resolver, bindings) = (self.session.clone(), self.resolver.clone(), self.prepared.clone());
        Box::pin(async move {
            // A keep-alive lowers the output limit of a request that was sent before.
            let keep_alive = request.payload.get("max_output_tokens").is_some();
            let (binding, _in_flight) = match bound {
                Some((binding, guard)) => (binding, Some(guard)),
                None if keep_alive => {
                    return Err(ProviderError::Protocol {
                        message: "ChatGPT keepalive request binding is no longer cached; re-prepare required".into(),
                    });
                }
                None => {
                    session.load().await?;
                    let account = session.active()?;
                    let provider = Arc::new(session.adapter_for(&account, resolver.clone())?);
                    let fast = request.payload["service_tier"].is_string();
                    (PreparedBinding { key: key.clone(), account, provider, fast, in_flight: 0 }, None)
                }
            };
            let PreparedBinding { account, provider, fast, .. } = binding;
            let mut sending = Sending { session, resolver, request, account, provider, fast };
            if keep_alive {
                // Never move this probe to another account.
                set_service_tier(&mut sending.request.payload, fast);
                return sending.send(cancel).await;
            }
            let stream = if persistent::is_wire(&sending.request.payload) {
                sending.check_persistent()?;
                sending.send_pinned(cancel).await?
            } else {
                let stream = sending.send_rotating(cancel).await?;
                sending.clear_estimated_cooldown().await;
                stream
            };
            let Sending { account, provider, fast, .. } = sending;
            account.needs_login.store(false, Ordering::Release);
            let account_ref = metering_account_ref(&account.record.key);
            if let Some(binding) = bindings.lock().unwrap().iter_mut().rev().find(|b| b.key == key) {
                binding.account = account;
                binding.provider = provider;
                binding.fast = fast;
            }
            Ok(Box::pin(MeteredAccountStream { account_ref: Some(account_ref), inner: stream }) as ModelStream)
        })
    }
}

/// A request on its way, and the account it goes out with now.
struct Sending {
    session: Arc<ChatGptSession>,
    resolver: Option<Arc<dyn ImageResolver>>,
    request: WireRequest,
    account: Account,
    provider: Arc<ChatGptProvider>,
    fast: bool,
}

impl Sending {
    /// One attempt with the current account.
    async fn send(&self, cancel: CancellationToken) -> Result<ModelStream, ProviderError> {
        self.provider.send(&self.request, cancel).await
    }

    fn move_to(&mut self, next: Account) -> Result<(), ProviderError> {
        self.provider = Arc::new(self.session.adapter_for(&next, self.resolver.clone())?);
        self.account = next;
        self.fast = self.session.uses_fast_tier(&self.account);
        set_service_tier(&mut self.request.payload, self.fast);
        Ok(())
    }

    /// Marks the account when the error says that it has to sign in again.
    fn needs_login(&self, error: &ProviderError) -> bool {
        let login = matches!(error, ProviderError::AuthRequired { .. });
        if login {
            self.account.needs_login.store(true, Ordering::Release);
        }
        login
    }

    /// A Persistent run is pinned to its account (no state moves between accounts), so a full
    /// subscription window must stop the request here: the next request would be billed as credits.
    /// The quota flow wraps the run and hands off to another account.
    fn check_persistent(&self) -> Result<(), ProviderError> {
        let (session, account) = (&self.session, &self.account);
        if !Arc::ptr_eq(&session.active()?.auth, &account.auth) || session.persistent_policy_for(account).is_none() {
            return Err(persistent::unavailable());
        }
        let now = quota_now_ms();
        let full = account.usage_pressure(now).is_some_and(|used| used >= 100.0);
        let cooling = account.cooldown(now).map(|c| c.until);
        let on_credits = session.accounts.lock().unwrap().credits_fallback && account.credits_ok(now);
        if !(full || cooling.is_some()) || on_credits {
            return Ok(());
        }
        let reset = account.quota_reset(now).or(cooling);
        Err(ProviderError::RateLimited {
            message: format!(
                "HTTP 429 {}",
                json!({"type":"subscription_reset","quota_exhausted":true,"reset_at_ms":reset})
            ),
            retry_after_ms: reset.and_then(|at| u64::try_from(at.saturating_sub(now)).ok()),
        })
    }

    async fn send_pinned(&self, cancel: CancellationToken) -> Result<ModelStream, ProviderError> {
        let error = match self.send(cancel).await {
            Ok(stream) => return Ok(stream),
            Err(error) => error,
        };
        self.needs_login(&error);
        if let ProviderError::RateLimited { message, retry_after_ms } = &error {
            if message.contains("quota_exhausted") {
                self.session.deny_credits(&self.account, message, *retry_after_ms);
            }
        }
        Err(error)
    }

    /// Goes on with the next account when this one is used up or signed out, with each account once.
    async fn send_rotating(&mut self, cancel: CancellationToken) -> Result<ModelStream, ProviderError> {
        if let Some(next) = self.session.replacement_for(&self.account).await? {
            self.move_to(next)?;
        }
        let mut tried = std::collections::HashSet::from([self.account.record.key.clone()]);
        loop {
            let error = match self.send(cancel.clone()).await {
                Ok(stream) => return Ok(stream),
                Err(error) => error,
            };
            let next = if self.needs_login(&error) {
                self.session.replacement_for(&self.account).await?
            } else {
                self.session.on_exhausted(&self.account, &error, true).await?
            };
            match next.filter(|candidate| tried.insert(candidate.record.key.clone())) {
                Some(next) => self.move_to(next)?,
                None => return Err(error),
            }
        }
    }

    /// The account answered: forget its expired estimate, never a newer concurrent rejection.
    async fn clear_estimated_cooldown(&self) {
        if !self.account.record.cooldown.is_some_and(|c| c.estimated) {
            return;
        }
        let session = &self.session;
        let _op = session.operation.lock().await;
        let cleared = {
            let accounts = session.accounts.lock().unwrap();
            let expired = accounts.entries.iter().position(|a| {
                Arc::ptr_eq(&a.auth, &self.account.auth)
                    && a.record.cooldown.is_some_and(|c| c.estimated && c.until <= quota_now_ms())
            });
            expired.map(|i| {
                let mut index = accounts.index();
                index.accounts[i].cooldown = None;
                (i, index)
            })
        };
        if let Some((i, index)) = cleared {
            if session.store_index_async(index).await.is_ok() {
                session.accounts.lock().unwrap().entries[i].record.cooldown = None;
            }
        }
    }
}

pub(super) fn metering_account_ref(local_key: &str) -> String {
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
