use super::*;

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

impl ProviderRegistry {
    /// 未知模型的全局默认输出上限（meta 表，缺省 131072）/ Global fallback output cap for models without known capability data.
    pub(crate) fn global_default_max_output_tokens(&self) -> u64 {
        self.store()
            .and_then(|s| {
                s.read_with(|c| {
                    Ok(c.query_row(
                        "SELECT value_json FROM meta WHERE key='default_max_output_tokens'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .ok())
                })
                .ok()
                .flatten()
            })
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.as_u64())
            .filter(|n| (MIN_OUTPUT_TOKENS..=MAX_OUTPUT_TOKENS).contains(n))
            .unwrap_or(harness_providers::DEFAULT_UNKNOWN_MAX_OUTPUT_TOKENS)
    }

    #[allow(dead_code)]
    pub(crate) fn set_global_default_max_output_tokens(&self, tokens: Option<u64>) -> Result<u64> {
        let store = self.store().ok_or_else(Error::internal)?;
        match tokens {
            Some(n) => {
                let valid = validate_output_tokens(n)?;
                store.write_with(move |tx, _| {
                    tx.execute(
                        "INSERT INTO meta(key,value_json) VALUES('default_max_output_tokens',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                        [valid.to_string()],
                    )?;
                    Ok(())
                })?;
                Ok(valid)
            }
            None => {
                store.write_with(|tx, _| {
                    tx.execute("DELETE FROM meta WHERE key='default_max_output_tokens'", [])?;
                    Ok(())
                })?;
                Ok(harness_providers::DEFAULT_UNKNOWN_MAX_OUTPUT_TOKENS)
            }
        }
    }

    /// 用户给某模型单独设置的输出上限（meta 优先于配置文件）/ Per-model output cap set by the user (meta beats config file).
    pub(crate) fn model_max_output_override(&self, provider: &str, model: &str) -> Option<u64> {
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        let table = self.capability_table();
        let kind = self.list_entries().into_iter().find(|p| p.id == provider).map(|p| p.kind).unwrap_or_default();
        let canonical = table.resolve(provider, &kind, model).map(|e| e.model_id.as_str()).unwrap_or(model);
        self.model_max_output_override_for_canonical(provider, model, canonical)
    }

    pub(crate) fn model_max_output_override_for_canonical(&self, provider: &str, model: &str, canonical: &str) -> Option<u64> {
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        let pick = |map: &BTreeMap<String, BTreeMap<String, harness_providers::ModelCapabilityOverride>>| {
            map.get(provider).and_then(|m| {
                m.get(model)
                    .and_then(|o| o.max_output_tokens)
                    .or_else(|| m.get(canonical).and_then(|o| o.max_output_tokens))
                    .filter(|n| *n > 0)
            })
        };
        pick(&self.meta_model_overrides()).or_else(|| pick(&self.config_model_overrides.lock().expect("config_model_overrides")))
    }

    pub(crate) fn global_context_window(&self) -> u64 {
        let configured = self
            .store()
            .and_then(|s| {
                s.read_with(|c| {
                    Ok(c.query_row(
                        "SELECT value_json FROM meta WHERE key='global_context_window'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .ok())
                })
                .ok()
                .flatten()
            })
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.as_u64())
            .filter(|n| (MIN_CONTEXT_WINDOW_TOKENS..=MAX_CONTEXT_WINDOW_TOKENS).contains(n));
        configured.unwrap_or_else(|| harness_types::features::ContextLimits::default().limit_tokens)
    }

    #[allow(dead_code)]
    pub(crate) fn set_global_context_window(&self, window: Option<u64>) -> Result<u64> {
        let store = self.store().ok_or_else(Error::internal)?;
        match window {
            Some(tokens) => {
                let valid = validate_context_window(tokens)?;
                store.write_with(move |tx, _| {
                    tx.execute(
                        "INSERT INTO meta(key,value_json) VALUES('global_context_window',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                        [valid.to_string()],
                    )?;
                    Ok(())
                })?;
                Ok(valid)
            }
            None => {
                store.write_with(|tx, _| {
                    tx.execute("DELETE FROM meta WHERE key='global_context_window'", [])?;
                    Ok(())
                })?;
                Ok(harness_types::features::ContextLimits::default().limit_tokens)
            }
        }
    }

    pub(crate) fn provider_context_window_override(&self, provider: &str) -> Option<u64> {
        if provider.is_empty() {
            return None;
        }
        let stored = self.store().and_then(|s| {
            s.read_with(|c| {
                Ok(c.query_row(
                    "SELECT value_json FROM meta WHERE key=?1",
                    [format!("provider_context_window:{provider}")],
                    |r| r.get::<_, String>(0),
                )
                .ok())
            })
            .ok()
            .flatten()
        });
        if let Some(raw) = stored {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if val.is_null() {
                    return None;
                }
                if let Some(n) = val
                    .as_u64()
                    .filter(|n| (MIN_CONTEXT_WINDOW_TOKENS..=MAX_CONTEXT_WINDOW_TOKENS).contains(n))
                {
                    return Some(n);
                }
            }
        }
        let is_agy = provider == "agy"
            || self
                .list_entries()
                .into_iter()
                .find(|p| p.id == provider)
                .is_some_and(|p| p.kind == "agy");
        if is_agy {
            Some(AGY_DEFAULT_CONTEXT_WINDOW_TOKENS)
        } else {
            None
        }
    }

    pub(crate) fn model_context_window_override(&self, provider: &str, model: &str) -> Option<u64> {
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        let table = self.capability_table();
        let kind = self
            .list_entries()
            .into_iter()
            .find(|p| p.id == provider)
            .map(|p| p.kind)
            .unwrap_or_default();
        let canonical = table
            .resolve(provider, &kind, model)
            .map(|e| e.model_id.as_str())
            .unwrap_or(model);
        let meta = self.meta_model_overrides();
        if let Some(map) = meta.get(provider) {
            if let Some(w) = map
                .get(model)
                .and_then(|o| o.context_window)
                .or_else(|| map.get(canonical).and_then(|o| o.context_window))
                .filter(|n| *n > 0)
            {
                return Some(w);
            }
        }
        let cfg = self
            .config_model_overrides
            .lock()
            .expect("config_model_overrides")
            .clone();
        if let Some(map) = cfg.get(provider) {
            if let Some(w) = map
                .get(model)
                .and_then(|o| o.context_window)
                .or_else(|| map.get(canonical).and_then(|o| o.context_window))
                .filter(|n| *n > 0)
            {
                return Some(w);
            }
        }
        if kind == "agy" {
            if let Some(agy) = self.agy_bridge() {
                if let Some(w) = agy
                    .config()
                    .context_windows
                    .get(model)
                    .or_else(|| agy.config().context_windows.get(canonical))
                    .copied()
                    .filter(|n| *n > 0)
                {
                    return Some(w);
                }
            }
        }
        // 动态目录报的 context_window 是物理窗口，只在 physical_context_window 里用于截断，不算用户设置；
        // 否则 Claude 目录报 1M 会绕过全局 256k 默认。
        // Dynamic catalog windows are physical limits (clamp only), never a user override.
        None
    }

    pub(crate) fn physical_context_window(&self, provider: &str, model: &str) -> Option<u64> {
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        let kind = self
            .list_entries()
            .into_iter()
            .find(|p| p.id == provider)
            .map(|p| p.kind)
            .unwrap_or_default();
        self.physical_capability_table()
            .context_window_for(provider, &kind, model)
            .filter(|&w| w > 0)
    }

    /// 唯一的三级上下文窗口解析函数：先按 模型 > 供应商 > 全局 解析设置值，再与已知物理上限取较小值。
    pub(crate) fn resolve_context_window(&self, provider: &str, model: &str) -> ResolvedContextWindow {
        let (configured, source) = if let Some(tokens) = self.model_context_window_override(provider, model) {
            (tokens, ContextWindowSource::Model)
        } else if let Some(tokens) = self.provider_context_window_override(provider) {
            (tokens, ContextWindowSource::Provider)
        } else {
            (self.global_context_window(), ContextWindowSource::Global)
        };
        let physical_window = self.physical_context_window(provider, model);
        let (tokens, clamped) = match physical_window {
            Some(phys) if configured > phys => (phys, true),
            _ => (configured, false),
        };
        ResolvedContextWindow {
            tokens,
            source,
            physical_window,
            clamped,
        }
    }

    pub(crate) fn model_window(&self, provider: &str, model: &str) -> Option<u64> {
        Some(self.resolve_context_window(provider, model).tokens)
    }

    pub(crate) fn context_usage_value(&self, provider: &str, model: &str, tokens: u64, source: &str) -> Value {
        let resolved = self.resolve_context_window(provider, model);
        let window = resolved.tokens;
        json!({
            "context_tokens": tokens,
            "context_window": window,
            "context_window_source": resolved.source.as_str(),
            "physical_window": resolved.physical_window,
            "clamped": resolved.clamped,
            "used_percent": if window > 0 { Some(tokens as f64 / window as f64 * 100.0) } else { None },
            "source": source,
            "provider_id": provider,
            "model_id": model,
            "observed_at_ms": auth::now_ms()
        })
    }

    pub(crate) fn empty_context_usage_value(&self, provider: &str, model: &str) -> Value {
        let resolved = self.resolve_context_window(provider, model);
        json!({
            "context_tokens": Value::Null,
            "context_window": resolved.tokens,
            "context_window_source": resolved.source.as_str(),
            "physical_window": resolved.physical_window,
            "clamped": resolved.clamped,
            "used_percent": Value::Null,
            "source": "none",
            "provider_id": provider,
            "model_id": model,
            "observed_at_ms": auth::now_ms()
        })
    }
}

/// 本地估算某个窗口下一次请求的体积：消息块加上系统提示与工具定义的开销。开销取本会话
/// 同一模型第一条实报与当时窗口估算之差；没有实报时只能算消息本身。
/// Estimate the next request for a window: message blocks plus system/tool overhead,
/// calibrated from this session's first reported sample for the same model.
pub(super) fn local_context_estimate(
    store: &Store,
    sid: &str,
    provider: &str,
    model: &str,
    cut: Option<u64>,
    window: &[harness_types::Message],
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
            let then = harness_runtime::reconstruct_session_context_up_to(
                store,
                &harness_types::SessionId::new(sid),
                Some(seq),
                None,
            )
            .map_err(runtime_rpc_error)?;
            tokens.saturating_sub(window_estimate(&then.window_messages))
        }
        None => 0,
    };
    Ok(overhead + window_estimate(window))
}

/// 历史思考不随下一次请求发送，不计入 / Historical reasoning is not resent.
fn window_estimate(window: &[harness_types::Message]) -> u64 {
    window
        .iter()
        .map(|m| {
            let reasoning: u64 = m
                .blocks
                .iter()
                .filter(|b| matches!(b, harness_types::Block::Reasoning { .. }))
                .map(harness_context::estimate_block_tokens)
                .sum();
            harness_context::estimate_message_tokens(m).saturating_sub(reasoning)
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
