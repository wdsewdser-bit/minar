//! What the turn has used so far: every request once, plus the windows that are already settled.

use harness_types::{BackendEvent, ModelEvent, TokenUsage};
use serde_json::Value;

use super::super::parse_claude_usage;
use super::{model, ClaudeStreamParser, Events, SYNTHETIC};
use crate::response_observation::sdk;

impl ClaudeStreamParser {
    fn parse_usage(&self, raw: &Value) -> TokenUsage {
        parse_claude_usage(raw, &self.quota_bucket_id)
    }

    /// The input side of a request that starts, and on some transports a first count of its output.
    pub(super) fn usage_at_start(&mut self, message: &Value, out: &mut Events) {
        if self.emitted_usage_any {
            return;
        }
        let raw = &message["usage"];
        let id = message["id"].as_str().filter(|id| !id.is_empty() && message["model"] != SYNTHETIC);
        self.active_usage_message = id.map(str::to_owned);
        out.extend(id.map(|id| model(sdk(id, "start", raw, &Value::Null))));
        if !raw["input_tokens"].is_u64() {
            return;
        }
        let usage = self.parse_usage(raw);
        match id {
            Some(id) if raw["output_tokens"].is_u64() => self.record_usage_snapshot(id, usage.clone(), out),
            // Kept for a later delta with nothing but the output: no output is known yet.
            Some(id) => {
                self.usage_by_message_id.entry(id.to_owned()).or_insert_with(|| usage.clone());
            }
            None => {}
        }
        // A transport that leaves the cache counters out here has them in the assistant message.
        if raw["cache_read_input_tokens"].is_u64() || raw["cache_creation_input_tokens"].is_u64() {
            self.observe_cache_request(message, &usage, out);
        }
    }

    /// `message_delta` and `message_stop` of the running request.
    pub(super) fn usage_on_the_way(&mut self, event: &Value, out: &mut Events) {
        let Some(id) = self.active_usage_message.clone().filter(|_| !self.emitted_usage_any) else { return };
        let (stop, raw) = (event["type"] == "message_stop", &event["usage"]);
        out.push(model(sdk(&id, if stop { "stop" } else { "delta" }, raw, &Value::Null)));
        let complete = raw["input_tokens"].is_u64() || self.usage_by_message_id.contains_key(&id);
        if !stop && raw.is_object() && complete {
            self.record_usage_snapshot(&id, self.parse_usage(raw), out);
        }
    }

    /// The counters in an assistant message.
    pub(super) fn usage_of_answer(&mut self, message: &Value, out: &mut Events) {
        if self.emitted_usage_any || message["model"] == SYNTHETIC {
            return;
        }
        let Some(id) = message["id"].as_str().filter(|id| !id.is_empty()) else { return };
        let raw = &message["usage"];
        out.push(model(sdk(id, "assistant", raw, &message["content"])));
        if !raw["input_tokens"].is_u64() {
            return;
        }
        let usage = self.parse_usage(raw);
        self.observe_cache_request(message, &usage, out);
        // How full the context is: a number of one request, not of the turn.
        if self.context_snapshot_ids.insert(id.to_owned()) {
            out.push(model(ModelEvent::ContextSnapshot { input_tokens: usage.total_input_tokens() }));
        }
        if raw["output_tokens"].is_u64() {
            self.record_usage_snapshot(id, usage, out);
        }
    }

    /// What a window that is over has used. A rejected candidate counts too, without ending the current window.
    pub(super) fn usage_of_window(&mut self, data: &Value, out: &mut Events) {
        if self.emitted_usage_any {
            return;
        }
        let (raw, rejected) = (&data["usage"], data["rejected_candidate"] == true);
        let usage = raw.is_object().then(|| self.parse_usage(raw));
        self.prior_window_is_partial |= rejected || usage.is_none();
        self.prior_window_usage = match usage {
            None if !rejected => self.current_usage(),
            usage => sum_usage(self.prior_window_usage.take().into_iter().chain(usage)),
        };
        if !rejected {
            self.usage_by_message_id.clear();
            self.active_usage_message = None;
        }
        out.extend(self.partial_usage());
    }

    /// The total of the SDK. It replaces the sum of the requests and is not added to it.
    pub(super) fn usage_of_result(&mut self, result: &Value, out: &mut Events) {
        if let Some(raw) = result.get("harness_window_result_usage") {
            self.emitted_usage_any = true;
            let usage = match raw.is_object() {
                true => sum_usage(self.prior_window_usage.iter().cloned().chain([self.parse_usage(raw)])),
                false => self.current_usage(),
            };
            let partial = self.prior_window_is_partial || raw.is_null();
            out.extend(usage.map(|usage| {
                model(if partial { ModelEvent::PartialUsage { usage } } else { ModelEvent::Usage { usage } })
            }));
        } else if result["usage"].is_object() {
            self.settle_usage(&result["usage"], out);
        }
    }

    /// The total in `turn_completed`, if no result had one. The last request alone is no total once more is known.
    pub(super) fn usage_of_turn(&mut self, usage: &Value, out: &mut Events) {
        if self.emitted_usage_any {
            return;
        }
        let nothing_known = self.usage_by_message_id.is_empty() && self.prior_window_usage.is_none();
        if usage["resultUsage"].is_object() {
            self.settle_usage(&usage["resultUsage"], out);
        } else if nothing_known && usage["lastRequest"].is_object() {
            self.settle_usage(&usage["lastRequest"], out);
        }
    }

    fn settle_usage(&mut self, raw: &Value, out: &mut Events) {
        self.emitted_usage_any = true;
        out.push(model(ModelEvent::Usage { usage: self.parse_usage(raw) }));
    }

    fn observe_cache_request(&mut self, message: &Value, usage: &TokenUsage, out: &mut Events) {
        let id = message["id"].as_str().filter(|id| !id.is_empty() && message["model"] != SYNTHETIC);
        if id.is_some_and(|id| self.cache_request_ids.insert(id.to_owned())) {
            out.push(model(ModelEvent::RequestCacheUsage {
                cache_read_tokens: usage.cache_read_tokens,
                cache_write_tokens: usage.cache_write_tokens,
            }));
        }
    }

    /// Counters only grow within a request. The stream and the assistant message may each report a part of them, and
    /// the later one must not take away what the other has said.
    fn record_usage_snapshot(&mut self, id: &str, mut usage: TokenUsage, out: &mut Events) {
        if let Some(prev) = self.usage_by_message_id.get(id) {
            usage.input_tokens = usage.input_tokens.max(prev.input_tokens);
            usage.output_tokens = usage.output_tokens.max(prev.output_tokens);
            usage.cache_read_tokens = usage.cache_read_tokens.max(prev.cache_read_tokens);
            usage.cache_write_tokens = usage.cache_write_tokens.max(prev.cache_write_tokens);
            // `None` is less than every number.
            usage.cache_write_5m_tokens = usage.cache_write_5m_tokens.max(prev.cache_write_5m_tokens);
            usage.cache_write_1h_tokens = usage.cache_write_1h_tokens.max(prev.cache_write_1h_tokens);
            usage.reasoning_tokens = usage.reasoning_tokens.max(prev.reasoning_tokens);
            if prev == &usage {
                return;
            }
        }
        self.usage_by_message_id.insert(id.to_owned(), usage);
        out.extend(self.partial_usage());
    }

    /// At least this much: the total follows with the result.
    fn partial_usage(&self) -> Option<super::Event> {
        self.current_usage().map(|usage| Ok(BackendEvent::Model(ModelEvent::PartialUsage { usage })))
    }

    fn current_usage(&self) -> Option<TokenUsage> {
        sum_usage(self.prior_window_usage.iter().chain(self.usage_by_message_id.values()).cloned())
    }
}

fn sum_usage(mut samples: impl Iterator<Item = TokenUsage>) -> Option<TokenUsage> {
    let mut total = samples.next()?;
    let sum_known = |a: Option<u64>, b: Option<u64>| Some(a?.saturating_add(b?));
    for sample in samples {
        total.input_tokens = total.input_tokens.saturating_add(sample.input_tokens);
        total.output_tokens = total.output_tokens.saturating_add(sample.output_tokens);
        total.cache_read_tokens = total.cache_read_tokens.saturating_add(sample.cache_read_tokens);
        total.cache_write_tokens = total.cache_write_tokens.saturating_add(sample.cache_write_tokens);
        total.cache_write_known &= sample.cache_write_known;
        total.reasoning_tokens = sum_known(total.reasoning_tokens, sample.reasoning_tokens);
        total.cache_write_5m_tokens = sum_known(total.cache_write_5m_tokens, sample.cache_write_5m_tokens);
        total.cache_write_1h_tokens = sum_known(total.cache_write_1h_tokens, sample.cache_write_1h_tokens);
    }
    Some(total)
}
