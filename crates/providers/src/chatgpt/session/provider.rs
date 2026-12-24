//! Requests of the harness, bound to the account they were prepared for.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use harness_types::{PreparedRequest, ProviderError, RequestCapabilities, WireRequest};
use serde_json::{json, Value};
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

use super::super::adapter::{self, ChatGptConfig, ChatGptProvider};
use super::super::auth::AuthError;
use super::super::{native, persistent};
use super::accounts::{quota_now_ms, Account};
use super::ChatGptSession;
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

pub(super) struct SessionProvider {
    pub(super) session: Arc<ChatGptSession>,
    pub(super) resolver: Option<Arc<dyn ImageResolver>>,
    pub(super) prepared: Arc<Mutex<PreparedAdapters>>,
}

impl RequestProvider for SessionProvider {
    fn capabilities(&self) -> RequestCapabilities {
        ChatGptProvider::subscription_capabilities()
    }
    fn prepare(&self, mut r: PreparedRequest) -> Result<WireRequest, ProviderError> {
        self.session.ensure_loaded_sync()?;
        let account = self.session.active()?;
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
            use crate::capabilities::{advertised_upper_effort, DynamicModelCapabilities};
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
        let provider = Arc::new(self.session.adapter_for(&account, self.resolver.clone())?);
        let mut wire = provider.write(&r, table.as_ref().unwrap_or(CapabilityTable::shared()))?;
        if let Some(deadline) = deadline {
            persistent::encode(&mut wire.payload, deadline)?;
        } else {
            adapter::instructions_as_developer(&mut wire.payload);
        }
        let fast = self.session.uses_fast_tier(&account);
        set_service_tier(&mut wire.payload, fast);
        wire.wire_hash = crate::compute_wire_hash(&wire.payload)?;
        let key = format!("{}:{}", wire.request_key, wire.wire_hash);
        let mut prepared = self.prepared.lock().unwrap();
        if prepared.len() >= 512 {
            // Only evict idle entries so active/in-flight requests never lose their binding.
            if let Some(idx) = prepared.iter().position(|b| b.in_flight == 0) {
                prepared.remove(idx);
            }
        }
        prepared.push_back(PreparedBinding { key, account, provider, fast, in_flight: 0 });
        Ok(wire)
    }
    fn start(&self, mut r: WireRequest, c: CancellationToken) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let key = format!("{}:{}", r.request_key, r.wire_hash);
        let prepared = {
            let mut guard = self.prepared.lock().unwrap();
            if let Some(entry) = guard.iter_mut().rev().find(|b| b.key == key) {
                entry.in_flight += 1;
                Some((entry.key.clone(), entry.account.clone(), entry.provider.clone(), entry.fast))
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
            let (key, mut account, mut provider, mut fast) = match prepared {
                Some(found) => found,
                None => {
                    if r.payload.get("max_output_tokens").is_some() {
                        return Err(ProviderError::Protocol {
                            message: "ChatGPT keepalive request binding is no longer cached; re-prepare required"
                                .into(),
                        });
                    }
                    session.load().await?;
                    let active = session.active()?;
                    let provider = Arc::new(session.adapter_for(&active, resolver.clone())?);
                    (key, active, provider, r.payload["service_tier"].is_string())
                }
            };
            // Keepalive lowers the output cap on the exact wire; never move that probe to another account.
            if r.payload.get("max_output_tokens").is_some() {
                set_service_tier(&mut r.payload, fast);
                return provider.send(&r, c).await;
            }
            let persistent = persistent::is_wire(&r.payload);
            if persistent {
                let active = session.active()?;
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
                provider = Arc::new(session.adapter_for(&next, resolver.clone())?);
                account = next;
                fast = session.uses_fast_tier(&account);
                set_service_tier(&mut r.payload, fast);
            }
            let max_rotations = session.accounts.lock().unwrap().entries.len().max(1);
            let mut tried = std::collections::HashSet::from([account.record.key.clone()]);
            let mut rotations = 0usize;
            let result = loop {
                let error = match provider.send(&r, c.clone()).await {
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
                provider = Arc::new(session.adapter_for(&next, resolver.clone())?);
                account = next;
                fast = session.uses_fast_tier(&account);
                set_service_tier(&mut r.payload, fast);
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
                binding.fast = fast;
            }
            result.map(|inner| Box::pin(MeteredAccountStream { account_ref: Some(account_ref), inner }) as ModelStream)
        })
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
