use super::provider_registry::CapabilitySnapshot;
use super::stored_settings::stored_setting;
use super::*;
use harness_types::is_agy_kind;

pub(crate) const MIN_CONTEXT_WINDOW_TOKENS: u64 = 1_000;
pub(crate) const MAX_CONTEXT_WINDOW_TOKENS: u64 = 10_000_000;
pub(crate) const AGY_DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 512_000;

pub(crate) const MIN_OUTPUT_TOKENS: u64 = 256;
pub(crate) const MAX_OUTPUT_TOKENS: u64 = 2_000_000;

pub(crate) fn validate_output_tokens(tokens: u64) -> Result<u64> {
    if (MIN_OUTPUT_TOKENS..=MAX_OUTPUT_TOKENS).contains(&tokens) {
        Ok(tokens)
    } else {
        Err(Error::invalid())
    }
}

pub(crate) fn validate_context_window(tokens: u64) -> Result<u64> {
    if (MIN_CONTEXT_WINDOW_TOKENS..=MAX_CONTEXT_WINDOW_TOKENS).contains(&tokens) {
        Ok(tokens)
    } else {
        Err(Error::invalid())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContextWindowSource {
    Model,
    Provider,
    Global,
}

impl ContextWindowSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Provider => "provider",
            Self::Global => "global",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedContextWindow {
    pub(crate) tokens: u64,
    pub(crate) source: ContextWindowSource,
    pub(crate) physical_window: Option<u64>,
    pub(crate) clamped: bool,
}

impl From<ResolvedContextWindow> for StepWindow {
    fn from(window: ResolvedContextWindow) -> Self {
        Self {
            tokens: Some(window.tokens),
            source: Some(window.source.as_str().to_owned()),
            physical: window.physical_window,
            clamped: window.clamped,
        }
    }
}

/// How full the window is: the payload of a `context.usage` event, and what the web UI shows.
/// Without a token count nothing was measured yet.
pub(super) fn usage_sample(
    provider: &str,
    model: &str,
    window: &StepWindow,
    tokens: Option<u64>,
    source: &str,
) -> Value {
    let size = window.tokens.filter(|size| *size > 0);
    let used_percent = tokens.zip(size).map(|(used, size)| used as f64 / size as f64 * 100.0);
    json!({
        "context_tokens": tokens,
        "context_window": window.tokens,
        "context_window_source": window.source,
        "physical_window": window.physical,
        "clamped": window.clamped,
        "used_percent": used_percent,
        "source": source,
        "text_tokenizer_source": (source == "local_estimated").then(|| harness_context::tokenizer::estimate_text_tokens(model, "").source),
        "provider_id": provider,
        "model_id": model,
        "observed_at_ms": auth::now_ms()
    })
}

impl ProviderRegistry {
    /// Output cap for models without known capability data (meta table, 131072 by default).
    pub(crate) fn global_default_max_output_tokens(&self) -> u64 {
        self.store()
            .and_then(|store| stored_setting(&store, "default_max_output_tokens"))
            .filter(|n| (MIN_OUTPUT_TOKENS..=MAX_OUTPUT_TOKENS).contains(n))
            .unwrap_or(harness_providers::DEFAULT_UNKNOWN_MAX_OUTPUT_TOKENS)
    }

    pub(crate) fn global_context_window(&self) -> u64 {
        let configured = self
            .store()
            .and_then(|store| stored_setting(&store, "global_context_window"))
            .filter(|n| (MIN_CONTEXT_WINDOW_TOKENS..=MAX_CONTEXT_WINDOW_TOKENS).contains(n));
        configured.unwrap_or_else(|| harness_types::features::ContextLimits::default().limit_tokens)
    }

    pub(crate) fn provider_context_window_override(&self, provider: &str) -> Option<u64> {
        if provider.is_empty() {
            return None;
        }
        let stored: Option<Value> =
            self.store().and_then(|store| stored_setting(&store, &format!("provider_context_window:{provider}")));
        if let Some(value) = stored {
            // A stored null says that this provider has no window of its own, not even a built-in one.
            if value.is_null() {
                return None;
            }
            let tokens = value.as_u64().filter(|n| (MIN_CONTEXT_WINDOW_TOKENS..=MAX_CONTEXT_WINDOW_TOKENS).contains(n));
            if tokens.is_some() {
                return tokens;
            }
        }
        let is_agy = provider == "agy" || self.get_provider(provider).is_some_and(|p| is_agy_kind(&p.kind));
        if is_agy {
            Some(AGY_DEFAULT_CONTEXT_WINDOW_TOKENS)
        } else {
            None
        }
    }

    pub(crate) fn resolve_context_window(&self, provider: &str, model: &str) -> ResolvedContextWindow {
        self.capabilities().resolve_context_window(provider, model)
    }

    pub(crate) fn model_window(&self, provider: &str, model: &str) -> Option<u64> {
        Some(self.resolve_context_window(provider, model).tokens)
    }

    pub(crate) fn context_usage_value(&self, provider: &str, model: &str, tokens: u64, source: &str) -> Value {
        let window = self.resolve_context_window(provider, model).into();
        usage_sample(provider, model, &window, Some(tokens), source)
    }

    pub(crate) fn empty_context_usage_value(&self, provider: &str, model: &str) -> Value {
        let window = self.resolve_context_window(provider, model).into();
        usage_sample(provider, model, &window, None, "none")
    }
}

impl CapabilitySnapshot<'_> {
    /// The window that the user set for one model. What a model list reports is a physical limit, never a setting:
    /// a list that says 1M must not lift the global default.
    pub(crate) fn model_context_window_override(&self, provider: &str, model: &str) -> Option<u64> {
        self.override_of(provider, model, |patch| patch.context_window).or_else(|| {
            let agy = self.registry.agy_bridge().filter(|_| is_agy_kind(self.kind(provider)))?;
            let windows = &agy.config().context_windows;
            windows.get(model).or_else(|| windows.get(self.canonical(provider, model))).copied().filter(|n| *n > 0)
        })
    }

    fn physical_context_window(&self, provider: &str, model: &str) -> Option<u64> {
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        self.physical.context_window_for(provider, self.kind(provider), model).filter(|&w| w > 0)
    }

    /// The one place that decides how much context a model gets: the setting of the model, else of the provider,
    /// else the global one, and never more than the model can take.
    pub(crate) fn resolve_context_window(&self, provider: &str, model: &str) -> ResolvedContextWindow {
        let (configured, source) = if let Some(tokens) = self.model_context_window_override(provider, model) {
            (tokens, ContextWindowSource::Model)
        } else if let Some(tokens) = self.registry.provider_context_window_override(provider) {
            (tokens, ContextWindowSource::Provider)
        } else {
            (self.registry.global_context_window(), ContextWindowSource::Global)
        };
        let physical_window = self.physical_context_window(provider, model);
        let tokens = physical_window.map_or(configured, |physical| configured.min(physical));
        ResolvedContextWindow { tokens, source, physical_window, clamped: tokens < configured }
    }
}

/// Estimate the next request for a window: message blocks plus system/tool overhead,
/// calibrated from this session's first reported sample for the same model.
pub(super) fn local_context_estimate(
    store: &Store,
    sid: &str,
    provider: &str,
    model: &str,
    cut: Option<u64>,
    window: &[Message],
) -> Result<u64> {
    let limit = cut.unwrap_or(i64::MAX as u64);
    let first: Option<(u64, u64)> = store.read_with(|conn| {
        let mut stmt = conn.prepare(
            "SELECT seq, json_extract(payload_json,'$.context_tokens') FROM event
             WHERE stream_id=?1 AND type='context.usage' AND seq<=?4
               AND json_extract(payload_json,'$.provider_id')=?2 AND json_extract(payload_json,'$.model_id')=?3
               AND json_extract(payload_json,'$.source')='reported_canonical'
               AND json_type(payload_json,'$.context_tokens')='integer'
               AND json_extract(payload_json,'$.context_tokens')>0
             ORDER BY seq LIMIT 1",
        )?;
        let mut rows = stmt.query((sid, provider, model, limit))?;
        Ok(match rows.next()? {
            Some(row) => Some((row.get(0)?, row.get(1)?)),
            None => None,
        })
    })?;
    let overhead = match first {
        Some((seq, tokens)) => {
            let then = harness_runtime::reconstruct_session_context_up_to(store, &SessionId::new(sid), Some(seq), None)
                .map_err(runtime_rpc_error)?;
            tokens.saturating_sub(window_estimate(model, &then.window_messages))
        }
        None => 0,
    };
    Ok(overhead + window_estimate(model, window))
}

/// Historical reasoning is not resent.
fn window_estimate(model: &str, window: &[Message]) -> u64 {
    window
        .iter()
        .map(|m| {
            harness_context::tokenizer::message_frame_tokens(model)
                + m.blocks
                    .iter()
                    .filter(|b| !matches!(b, Block::Reasoning { .. }))
                    .map(|b| harness_context::tokenizer::estimate_block_tokens_for_model(model, b))
                    .sum::<u64>()
        })
        .sum()
}

/// Read the last real sample at the same stream cut as the session summary.
/// An unfinished or unsuccessful run may increase the reading, but cannot lower it.
pub(super) fn last_reported_usage(
    store: &Store,
    sid: &str,
    provider: &str,
    model: &str,
    cut: Option<u64>,
) -> Result<Option<(u64, i64)>> {
    let cut = cut.unwrap_or(i64::MAX as u64);
    Ok(store.read_with(|conn| {
        let mut stmt = conn.prepare(
            "WITH samples AS (
                SELECT e.seq, COALESCE(json_extract(e.payload_json,'$.observed_at_ms'),e.at_ms) AS at_ms,
                    json_extract(e.payload_json,'$.context_tokens') AS tokens,
                    EXISTS (SELECT 1 FROM event f WHERE f.stream_id=e.stream_id AND f.run_id=e.run_id
                        AND f.type='run.finished' AND f.seq<=?4 AND json_extract(f.payload_json,'$.status')='succeeded') AS succeeded
                FROM event e
                WHERE e.stream_id=?1 AND e.type='context.usage' AND e.seq<=?4
                  AND e.seq>COALESCE((SELECT MAX(a.seq) FROM event a WHERE a.stream_id=?1 AND a.seq<=?4
                      AND a.type='context.activated' AND json_extract(a.payload_json,'$.reason') IN ('skeletal_handoff','rewind_squash','revert')),0)
                  AND json_extract(e.payload_json,'$.provider_id')=?2 AND json_extract(e.payload_json,'$.model_id')=?3
                  AND json_extract(e.payload_json,'$.source')='reported_canonical'
                  AND json_type(e.payload_json,'$.context_tokens')='integer'
                  AND json_extract(e.payload_json,'$.context_tokens')>0
                  -- Old bridges published the cumulative final usage immediately before usage.recorded.
                  -- Ignore it when the same run already published a per-request snapshot before partial metering.
                  AND NOT (EXISTS (SELECT 1 FROM event u WHERE u.stream_id=e.stream_id AND u.seq=e.seq+1
                      AND u.run_id=e.run_id AND u.type='usage.recorded' AND json_extract(u.payload_json,'$.normalized.partial')=0)
                    AND EXISTS (SELECT 1 FROM event p JOIN event s ON s.stream_id=p.stream_id AND s.seq=p.seq-1
                      WHERE p.stream_id=e.stream_id AND p.run_id=e.run_id AND p.seq<e.seq AND p.type='usage.recorded'
                        AND json_extract(p.payload_json,'$.normalized.partial')=1 AND s.type='context.usage'
                        AND s.run_id=e.run_id AND json_extract(s.payload_json,'$.context_tokens')>0))
            )
            SELECT tokens, at_ms FROM samples
            WHERE seq>=COALESCE((SELECT MAX(seq) FROM samples WHERE succeeded),0)
            ORDER BY tokens DESC, seq DESC LIMIT 1",
        )?;
        let mut rows = stmt.query((sid, provider, model, cut))?;
        Ok(match rows.next()? {
            Some(row) => Some((row.get(0)?, row.get(1)?)),
            None => None,
        })
    })?)
}
