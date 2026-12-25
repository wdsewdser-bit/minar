//! Collects the events of one model request into the output of a step.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

/// What a running step shares with the actor and the host.
#[derive(Clone)]
pub(super) struct StepLinks {
    pub(super) cancel: CancellationToken,
    /// Where requests are metered. None if somebody else does that.
    pub(super) store: Option<Arc<Store>>,
    /// Where the behavior gate reads the size of the window.
    pub(super) gate_context: Option<Arc<AtomicU64>>,
    /// Size of the window in the latest request, as the provider reports it. 0 before the first report.
    pub(super) context_sample: Arc<AtomicU64>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) cache_observations: mpsc::Sender<CacheRequestObservation>,
    pub(super) fence: FenceSlot,
}

struct StepCollector {
    links: StepLinks,
    meter: hot::StepMeter,
    output: StepModelOutput,
    /// The meter has written unfinished usage, so it has to write every later change too.
    has_usage_checkpoints: bool,
}

/// `output` is what an earlier process has collected of this step already.
pub(super) async fn collect_step(
    mut stream: ModelStream,
    meter: hot::StepMeter,
    links: StepLinks,
    output: StepModelOutput,
    has_usage_checkpoints: bool,
) -> Result<StepModelOutput, StepFailure> {
    let mut collector = StepCollector { links, meter, output, has_usage_checkpoints };
    loop {
        let event = tokio::select! {
            biased;
            _ = collector.links.cancel.cancelled() => Some(Err(ProviderError::Cancelled)),
            item = poll_fn(|cx| stream.as_mut().poll_next(cx)) => item,
        };
        match event {
            Some(Ok(event)) => {
                if collector.on_event(event).await?.is_break() {
                    break;
                }
            }
            Some(Err(error)) => return Err(collector.fail(error)),
            None => break,
        }
    }
    Ok(collector.finish())
}

impl StepCollector {
    async fn on_event(&mut self, event: ModelEvent) -> Result<ControlFlow<()>, ProviderError> {
        match event {
            ModelEvent::TextDelta { text } => self.output.text.push_str(&text),
            ModelEvent::ReasoningDelta { text } => self.output.reasoning_text.push_str(&text),
            ModelEvent::ThinkingProgress { .. } => {}
            ModelEvent::NativeItemCaptured { item } => {
                let from_keeper = matches!(item.backend.as_str(), "claude-bridge" | "native-keeper");
                if from_keeper && item.kind == "keeper_fence" {
                    self.wait_at_fence(item.payload).await?;
                } else {
                    self.on_native_item(item);
                }
            }
            ModelEvent::Usage { usage } => self.on_usage(usage).await,
            ModelEvent::PartialUsage { usage } => self.on_partial_usage(usage),
            ModelEvent::ContextSnapshot { input_tokens } => {
                if input_tokens > 0 {
                    self.links.context_sample.store(input_tokens, Ordering::Relaxed);
                }
            }
            ModelEvent::RequestCacheUsage { cache_read_tokens, cache_write_tokens } => {
                self.on_request_cache(cache_read_tokens, cache_write_tokens).await;
            }
            ModelEvent::ToolCall { call_id, name, input } => {
                self.output.tool_calls.push(CollectedToolCall { call_id, name, input });
            }
            ModelEvent::Finished { finish_reason, native_finish_reason } => {
                let native = native_finish_reason.as_deref();
                self.output.batch_boundary_end = native == Some("harness_batch_boundary_end");
                self.output.finished_normally = matches!(finish_reason.as_str(), "stop" | "end_turn" | "stop_sequence");
                self.output.truncated = truncation_reason(&finish_reason, native);
                self.output.safety_blocked = is_safety_block(&finish_reason, native);
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// The native run is held at a safe point. Offers the step to the host, which may hand it to the next process,
    /// and goes on once the host gives it back.
    async fn wait_at_fence(&mut self, backend: Value) -> Result<(), ProviderError> {
        let Some(deploy_id) = backend["deploy_id"].as_u64() else {
            return Err(ProviderError::Protocol { message: "keeper fence lacks a deployment id".into() });
        };
        // If the WAL write failed, the host will see no eligible fence and must
        // abandon this deployment. Do not end the model turn for a storage error.
        if self.meter.pause_at_fence().is_err() {
            return Ok(());
        }
        let step = hot::FencedStep {
            identity: self.meter.handoff_identity(),
            backend,
            output: self.output.clone(),
            meter_usage: self.meter.usage.clone(),
            partial: self.meter.usage_is_partial,
            actual_model: self.meter.actual_model.clone(),
            has_usage_checkpoints: self.has_usage_checkpoints,
        };
        let wake = self.links.fence.park(deploy_id, step);
        let disposition = tokio::select! {
            _ = self.links.cancel.cancelled() => return Err(ProviderError::Cancelled),
            disposition = wake => disposition,
        };
        if !matches!(disposition, Ok(hot::Disposition::Resume)) {
            return Err(ProviderError::Cancelled);
        }
        self.meter.resume_after_fence(self.links.store.clone());
        Ok(())
    }

    fn on_native_item(&mut self, item: harness_types::NativeItem) {
        match (item.backend.as_str(), item.kind.as_str()) {
            // What only the meter needs stays out of the conversation.
            (_, "response_observation") => {
                let calls = self.output.tool_calls.iter().map(|call| (call.call_id.as_str(), call.name.as_str()));
                self.meter.observe_response(&item.payload, calls);
                return;
            }
            ("chatgpt", "metering_account") => {
                self.meter.observe_effective_account(item.payload["account_ref"].as_str());
                return;
            }
            (_, "request_backend") => self.meter.observe_effective_route(&item.payload),
            (_, "actual_model") => self.meter.actual_model = item.payload["model"].as_str().map(str::to_owned),
            ("responses", "service_tier") => {
                if let Some(tier) = item.payload["service_tier"].as_str() {
                    self.meter.service_tier = Some(tier.to_owned());
                }
                self.meter.requested_service_tier = item.payload["requested_service_tier"].as_str().map(str::to_owned);
            }
            ("claude-bridge", "window_handoff") => {
                // Keep public history intact, but only the latest native window can give the final report.
                self.output.final_window_text_start = self.output.text.len();
                self.links.context_sample.store(0, Ordering::Relaxed);
                // Signed native thinking blocks cannot be carried into a different session.
                self.output
                    .native_items
                    .retain(|earlier| !matches!(earlier.kind.as_str(), "thinking" | "redacted_thinking"));
            }
            _ => {}
        }
        self.output.native_items.push(item);
    }

    async fn on_usage(&mut self, usage: TokenUsage) {
        let usage = match self.output.last_usage.take() {
            Some(earlier) => merge_usage(earlier, usage),
            None => usage,
        };
        self.output.last_usage = Some(usage.clone());
        if let Some(gate) = &self.links.gate_context {
            let tokens = match self.links.context_sample.load(Ordering::Relaxed) {
                0 => compute_handoff_input_usage(&usage).total_input_tokens,
                sample => sample,
            };
            gate.store(tokens, Ordering::Relaxed);
        }
        let changed = self.meter.usage_is_partial || self.meter.usage.as_ref() != Some(&usage);
        self.meter.usage = Some(usage.clone());
        self.meter.usage_is_partial = false;
        if self.has_usage_checkpoints && changed {
            self.meter.checkpoint();
        }
        // For API/non-bridge providers that do not emit per-subrequest RequestCacheUsage,
        // report the step's live usage immediately so cache_keepalive status & remaining TTL
        // refresh in real time during multi-step turns (never lagging on a stale pre-turn timestamp).
        let has_input = usage.cache_read_tokens > 0 || usage.cache_write_tokens > 0 || usage.input_tokens > 0;
        if has_input && !self.output.observed_request_usage {
            let observation = CacheRequestObservation {
                at: crate::clock_util::now(self.links.clock.as_ref()),
                read: usage.cache_read_tokens,
                write: usage.cache_write_tokens,
                input_tokens: usage.input_tokens,
                from_step_usage: true,
                identity: self.request_identity(),
            };
            let _ = self.links.cache_observations.send(observation).await;
        }
    }

    async fn on_request_cache(&mut self, read: u64, write: u64) {
        // Timestamp the per-request sample before handing it back to the actor.
        let at = crate::clock_util::now(self.links.clock.as_ref());
        let is_first = !std::mem::replace(&mut self.output.observed_request_usage, true);
        let first_read = self.output.request_cache_reads.map_or(read, |(first, _)| first);
        self.output.request_cache_reads = Some((first_read, read));
        let sample = self.links.context_sample.load(Ordering::Relaxed);
        let observation = CacheRequestObservation {
            at,
            read,
            write,
            input_tokens: sample.saturating_sub(read).saturating_sub(write),
            from_step_usage: false,
            identity: if is_first { self.request_identity() } else { None },
        };
        let _ = self.links.cache_observations.send(observation).await;
    }

    /// Partial usage sums up every request of the turn. It is no measure of the window: only a sample of a single
    /// request may reach the behavior gate.
    fn on_partial_usage(&mut self, usage: TokenUsage) {
        let sample = self.links.context_sample.load(Ordering::Relaxed);
        if let Some(gate) = self.links.gate_context.as_ref().filter(|_| sample > 0) {
            gate.store(sample, Ordering::Relaxed);
        }
        if self.output.last_usage.is_none() && self.meter.usage.as_ref() != Some(&usage) {
            self.meter.usage = Some(usage);
            self.meter.usage_is_partial = true;
            self.has_usage_checkpoints = true;
            self.meter.checkpoint();
        }
    }

    fn request_identity(&self) -> Option<harness_types::NativeItem> {
        self.output.native_items.iter().find(|item| item.kind == "request_backend").cloned()
    }

    fn fail(self, error: ProviderError) -> StepFailure {
        let StepModelOutput { text, reasoning_text, native_items, tool_calls, .. } = self.output;
        StepFailure { error, text, reasoning_text, native_items, had_calls: !tool_calls.is_empty() }
    }

    fn finish(mut self) -> StepModelOutput {
        if let Some(usage) = &self.output.last_usage {
            self.output.native_items.push(harness_types::NativeItem {
                backend: self.meter.effective_provider().to_owned(),
                kind: "token_usage".into(),
                payload: json!(usage),
            });
        }
        self.output
    }
}

/// Providers report usage of one request several times. Counters only grow; a later detail replaces an earlier one.
fn merge_usage(earlier: TokenUsage, later: TokenUsage) -> TokenUsage {
    TokenUsage {
        input_tokens: earlier.input_tokens.max(later.input_tokens),
        output_tokens: earlier.output_tokens.max(later.output_tokens),
        cache_read_tokens: earlier.cache_read_tokens.max(later.cache_read_tokens),
        cache_write_tokens: earlier.cache_write_tokens.max(later.cache_write_tokens),
        reasoning_tokens: earlier.reasoning_tokens.max(later.reasoning_tokens),
        cache_write_known: earlier.cache_write_known || later.cache_write_known,
        cache_write_5m_tokens: later.cache_write_5m_tokens.or(earlier.cache_write_5m_tokens),
        cache_write_1h_tokens: later.cache_write_1h_tokens.or(earlier.cache_write_1h_tokens),
        cache_write_30m_tokens: later.cache_write_30m_tokens.or(earlier.cache_write_30m_tokens),
        cache_write_12h_tokens: later.cache_write_12h_tokens.or(earlier.cache_write_12h_tokens),
        quota_bucket_id: later.quota_bucket_id.or(earlier.quota_bucket_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collector(gate: &Arc<AtomicU64>) -> StepCollector {
        let request = PreparedRequest {
            session_id: SessionId::new("s"),
            run_id: RunId::new("r"),
            step_id: StepId::new("step"),
            provider_id: ProviderId::new("p"),
            model_id: "m".into(),
            tier: Tier::Med,
            thinking: ThinkingLevel::Off,
            quota_bucket_id: QuotaBucketId::new("q"),
            system_layers: Vec::new(),
            messages: Vec::new(),
            tools_schema: Value::Null,
            max_output_tokens: 1,
        };
        let (cache_observations, _) = mpsc::channel(1);
        StepCollector {
            links: StepLinks {
                cancel: CancellationToken::new(),
                store: None,
                gate_context: Some(Arc::clone(gate)),
                context_sample: Arc::default(),
                clock: Arc::new(SystemClock),
                cache_observations,
                fence: FenceSlot::default(),
            },
            meter: hot::StepMeter {
                meter: harness_store::metering::RequestMeter::new(None, &request, 0),
                native_fence: None,
            },
            output: StepModelOutput::default(),
            has_usage_checkpoints: false,
        }
    }

    #[test]
    fn the_running_total_of_a_turn_never_reaches_the_behavior_gate() {
        let gate = Arc::new(AtomicU64::new(0));
        let mut step = collector(&gate);
        let total = TokenUsage { input_tokens: 500_000, ..TokenUsage::default() };

        step.on_partial_usage(total.clone());
        assert_eq!(gate.load(Ordering::Relaxed), 0, "no request has reported its size yet");
        for window in [20_000, 95_000] {
            step.links.context_sample.store(window, Ordering::Relaxed);
            step.on_partial_usage(total.clone());
            assert_eq!(gate.load(Ordering::Relaxed), window);
        }
    }
}
