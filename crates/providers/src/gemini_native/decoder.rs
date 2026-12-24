//! The server-sent events of a Gemini answer.

use std::sync::atomic::{AtomicU64, Ordering};

use harness_types::{CallId, ModelEvent, NativeItem, ProviderError, QuotaBucketId, TokenUsage};
use serde_json::{json, Value};

use super::errors::{classify_parsed_gemini_error, extract_gemini_error_info};
use super::history::push_coalesced_part;
use super::{GEMINI_CONTENT_PART_KIND, GEMINI_NATIVE_BACKEND};
use crate::stream::{SseEvent, SseEventDecoder};

/// 将 Gemini `usageMetadata` 换算为 Harness `TokenUsage`。
/// Convert Gemini `usageMetadata` into `TokenUsage`:
/// - `input_tokens = promptTokenCount - cachedContentTokenCount` (saturating)
/// - `cache_read_tokens = cachedContentTokenCount`
/// - `output_tokens = candidatesTokenCount + thoughtsTokenCount`
/// - `reasoning_tokens = thoughtsTokenCount` (subset of `output_tokens`, not double-counted)
pub fn parse_gemini_usage(usage_meta: &Value, quota_bucket_id: &QuotaBucketId) -> TokenUsage {
    let prompt_tokens = usage_meta.get("promptTokenCount").and_then(Value::as_u64).unwrap_or(0);
    let cache_read_tokens = usage_meta.get("cachedContentTokenCount").and_then(Value::as_u64).unwrap_or(0);
    let uncached_input = prompt_tokens.saturating_sub(cache_read_tokens);
    let candidates_tokens = usage_meta.get("candidatesTokenCount").and_then(Value::as_u64).unwrap_or(0);
    let thoughts_tokens = usage_meta.get("thoughtsTokenCount").and_then(Value::as_u64);
    let output_tokens = candidates_tokens.saturating_add(thoughts_tokens.unwrap_or(0));

    TokenUsage {
        input_tokens: uncached_input,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens: 0,
        reasoning_tokens: thoughts_tokens,
        cache_write_known: false,
        cache_write_5m_tokens: None,
        cache_write_1h_tokens: None,
        cache_write_30m_tokens: None,
        cache_write_12h_tokens: None,
        quota_bucket_id: Some(quota_bucket_id.clone()),
    }
}

#[derive(Clone, Debug)]
struct PendingGeminiToolCall {
    call_id: CallId,
    name: String,
    input: Value,
}

/// Gemini 原生 SSE 流解码器（无 `[DONE]`，以 `finishReason` + 正常 EOF 收尾；流中错误事件立即判败）。
/// Stateful decoder for Gemini `:streamGenerateContent?alt=sse` streams.
fn next_stream_call_nonce() -> String {
    static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = FALLBACK_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut rnd = [0u8; 4];
    if getrandom::getrandom(&mut rnd).is_ok() {
        format!("{:08x}{:04x}", u32::from_be_bytes(rnd), (seq & 0xFFFF) as u16)
    } else {
        format!("{seq:012x}")
    }
}

pub struct GeminiNativeStreamDecoder {
    quota_bucket_id: QuotaBucketId,
    call_nonce: String,
    emitted_actual_model: bool,
    captured_parts: Vec<Value>,
    pending_tool_calls: Vec<PendingGeminiToolCall>,
    next_synthetic_call_index: usize,
    finish_reason: Option<String>,
    latest_usage: Option<TokenUsage>,
}

impl GeminiNativeStreamDecoder {
    pub fn new(quota_bucket_id: QuotaBucketId) -> Self {
        Self::with_call_nonce(quota_bucket_id, next_stream_call_nonce())
    }

    pub fn with_call_nonce(quota_bucket_id: QuotaBucketId, call_nonce: impl Into<String>) -> Self {
        Self {
            quota_bucket_id,
            call_nonce: call_nonce.into(),
            emitted_actual_model: false,
            captured_parts: Vec::new(),
            pending_tool_calls: Vec::new(),
            next_synthetic_call_index: 0,
            finish_reason: None,
            latest_usage: None,
        }
    }
}

fn map_gemini_finish_reason(native: Option<&str>, has_tool_calls: bool) -> String {
    if has_tool_calls && matches!(native, Some("STOP") | None) {
        return "tool_calls".to_owned();
    }
    match native {
        Some("STOP") => "stop".to_owned(),
        Some("MAX_TOKENS") => "length".to_owned(),
        Some(other) if !other.is_empty() => other.to_ascii_lowercase(),
        _ => "stop".to_owned(),
    }
}

impl SseEventDecoder for GeminiNativeStreamDecoder {
    fn on_sse_event(&mut self, event: SseEvent) -> Result<Vec<ModelEvent>, ProviderError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(Vec::new());
        }

        let val: Value = serde_json::from_str(trimmed)
            .map_err(|err| ProviderError::Protocol { message: format!("invalid Gemini SSE JSON: {err}") })?;

        if let Some(err_obj) = val.get("error") {
            if !err_obj.is_null() {
                let info = extract_gemini_error_info(None, &val);
                let status = info.google_code.unwrap_or(502);
                let formatted = info.format_summary("Gemini SSE");
                let (mapped, _, _) = classify_parsed_gemini_error(status, &info, formatted, None);
                return Err(mapped);
            }
        }

        if let Some(block_reason) =
            val.pointer("/promptFeedback/blockReason").and_then(Value::as_str).filter(|s| !s.is_empty())
        {
            return Err(ProviderError::Protocol { message: format!("Gemini prompt blocked: {block_reason}") });
        }

        let mut out = Vec::new();

        if !self.emitted_actual_model {
            if let Some(model_ver) = val.get("modelVersion").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.emitted_actual_model = true;
                out.push(ModelEvent::NativeItemCaptured {
                    item: NativeItem {
                        backend: GEMINI_NATIVE_BACKEND.to_owned(),
                        kind: "actual_model".to_owned(),
                        payload: json!({ "model": model_ver }),
                    },
                });
            }
        }

        if let Some(usage_meta) = val.get("usageMetadata") {
            if usage_meta.is_object() {
                self.latest_usage = Some(parse_gemini_usage(usage_meta, &self.quota_bucket_id));
            }
        }

        if let Some(candidates) = val.get("candidates").and_then(Value::as_array) {
            let primary = candidates
                .iter()
                .find(|c| c.get("index").and_then(Value::as_u64).unwrap_or(0) == 0)
                .or_else(|| candidates.first());

            if let Some(cand) = primary {
                if let Some(fr) = cand.get("finishReason").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    self.finish_reason = Some(fr.to_owned());
                }

                if let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) {
                    for part in parts {
                        // 原样保存完整 Part（含 thoughtSignature、thought、functionCall、inlineData 等未知字段），
                        // 同时合并相邻同类无签名文本/思考块以减少历史与存储膨胀。
                        push_coalesced_part(&mut self.captured_parts, part.clone());

                        let is_thought = part.get("thought").and_then(Value::as_bool).unwrap_or(false);

                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                if is_thought {
                                    out.push(ModelEvent::ReasoningDelta { text: text.to_owned() });
                                } else {
                                    out.push(ModelEvent::TextDelta { text: text.to_owned() });
                                }
                            }
                        }

                        if let Some(fc) = part.get("functionCall").and_then(Value::as_object) {
                            let name = fc
                                .get("name")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| ProviderError::Protocol {
                                    message: "Gemini functionCall missing tool name".to_owned(),
                                })?
                                .to_owned();
                            let call_id = match fc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                Some(id) => CallId::new(id),
                                None => {
                                    let idx = self.next_synthetic_call_index;
                                    self.next_synthetic_call_index += 1;
                                    CallId::new(format!("gemini_call_{}_{idx}", self.call_nonce))
                                }
                            };
                            let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                            self.pending_tool_calls.push(PendingGeminiToolCall { call_id, name, input: args });
                        }
                    }
                }
            }
        }

        Ok(out)
    }

    fn on_eof(&mut self) -> Result<Vec<ModelEvent>, ProviderError> {
        let Some(native_finish) = self.finish_reason.clone() else {
            // S2: 未收到 finishReason 即断流视为提前截断，严禁刷新未确认工具调用。
            // 若存在未确认工具调用则按协议错误拒绝；纯文本/思考半途断流归类为可重试传输中断。
            self.captured_parts.clear();
            let had_pending_calls = !self.pending_tool_calls.is_empty();
            self.pending_tool_calls.clear();
            if had_pending_calls {
                return Err(ProviderError::Protocol {
                    message: "premature Gemini SSE EOF before candidate finishReason".to_owned(),
                });
            }
            return Err(ProviderError::Transport {
                message: "premature Gemini SSE EOF before candidate finishReason".to_owned(),
                retryable: true,
            });
        };

        if native_finish == "MALFORMED_FUNCTION_CALL" {
            self.captured_parts.clear();
            self.pending_tool_calls.clear();
            return Err(ProviderError::Protocol { message: "Gemini finished with MALFORMED_FUNCTION_CALL".to_owned() });
        }

        let mut out = Vec::new();
        for part in std::mem::take(&mut self.captured_parts) {
            out.push(ModelEvent::NativeItemCaptured {
                item: NativeItem {
                    backend: GEMINI_NATIVE_BACKEND.to_owned(),
                    kind: GEMINI_CONTENT_PART_KIND.to_owned(),
                    payload: part,
                },
            });
        }

        let calls = std::mem::take(&mut self.pending_tool_calls);
        let has_tool_calls = !calls.is_empty();
        for tc in calls {
            out.push(ModelEvent::ToolCall { call_id: tc.call_id, name: tc.name, input: tc.input });
        }

        if let Some(usage) = self.latest_usage.take() {
            out.push(ModelEvent::Usage { usage });
        }

        out.push(ModelEvent::Finished {
            finish_reason: map_gemini_finish_reason(Some(&native_finish), has_tool_calls),
            native_finish_reason: Some(native_finish),
        });

        Ok(out)
    }
}
