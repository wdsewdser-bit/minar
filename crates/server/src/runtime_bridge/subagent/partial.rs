//! What an unfinished child has produced so far: its text, tool evidence and usage.
use super::*;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct SubagentPartialState {
    pub(super) current_text: String,
    pub(super) completed_texts: Vec<String>,
    pub(super) tool_findings: Vec<String>,
    pub(super) usage: Option<TokenUsage>,
    pub(super) actual_model: Option<String>,
    pub(super) usage_is_partial: bool,
    pub(super) step_usage: Option<(TokenUsage, bool)>,
}

impl SubagentPartialState {
    pub(super) fn push_delta(&mut self, delta: &str) {
        if self.current_text.len() < 24_000 {
            self.current_text.push_str(delta);
        }
    }

    pub(super) fn finish_step_text(&mut self) {
        if !self.current_text.trim().is_empty() {
            self.completed_texts.push(std::mem::take(&mut self.current_text));
        } else {
            self.current_text.clear();
        }
    }

    pub(super) fn push_tool_finding(&mut self, name: &str, input: &Value, output: &str) {
        if self.tool_findings.len() >= 16 {
            return;
        }
        let args = bounded(&input.to_string(), 240);
        let excerpt = bounded(output, 1600);
        self.tool_findings.push(format!(
            "[{name}({args})]
{excerpt}"
        ));
    }

    pub(super) fn add_usage(&mut self, u: TokenUsage) {
        Self::accumulate(&mut self.usage, u);
    }

    fn accumulate(total: &mut Option<TokenUsage>, u: TokenUsage) {
        match total {
            None => *total = Some(u),
            Some(acc) => {
                acc.input_tokens = acc.input_tokens.saturating_add(u.input_tokens);
                acc.output_tokens = acc.output_tokens.saturating_add(u.output_tokens);
                acc.cache_read_tokens = acc.cache_read_tokens.saturating_add(u.cache_read_tokens);
                acc.cache_write_tokens = acc.cache_write_tokens.saturating_add(u.cache_write_tokens);
                acc.cache_write_known = acc.cache_write_known && u.cache_write_known;
                acc.cache_write_5m_tokens = match (acc.cache_write_5m_tokens, u.cache_write_5m_tokens) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)),
                    _ => None,
                };
                acc.cache_write_1h_tokens = match (acc.cache_write_1h_tokens, u.cache_write_1h_tokens) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)),
                    _ => None,
                };
                acc.cache_write_30m_tokens =
                    acc.cache_write_30m_tokens.zip(u.cache_write_30m_tokens).map(|(a, b)| a.saturating_add(b));
                acc.cache_write_12h_tokens =
                    acc.cache_write_12h_tokens.zip(u.cache_write_12h_tokens).map(|(a, b)| a.saturating_add(b));
                acc.reasoning_tokens = match (acc.reasoning_tokens, u.reasoning_tokens) {
                    (Some(a), Some(b)) => Some(a.saturating_add(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
            }
        }
    }

    pub(super) fn record_agy_usage(&mut self, usage: &TokenUsage, turn_total: bool) -> bool {
        if turn_total {
            let all_zero = usage.input_tokens == 0
                && usage.output_tokens == 0
                && usage.cache_read_tokens == 0
                && usage.reasoning_tokens.unwrap_or(0) == 0;
            // Failed AGY results can carry placeholder zero counters.
            if all_zero && self.usage.is_some() {
                return false;
            }
            self.usage = Some(usage.clone());
            self.usage_is_partial = false;
        } else {
            if self.usage.is_some() && !self.usage_is_partial {
                return false;
            }
            self.add_usage(usage.clone());
            self.usage_is_partial = true;
        }
        true
    }

    pub(super) fn finish_step_usage(&mut self) {
        if let Some((usage, partial)) = self.step_usage.take() {
            self.add_usage(usage);
            self.usage_is_partial |= partial;
        }
    }

    pub(super) fn total_usage(&self) -> Option<TokenUsage> {
        let mut total = self.usage.clone();
        if let Some((usage, _)) = &self.step_usage {
            Self::accumulate(&mut total, usage.clone());
        }
        total
    }

    pub(super) fn usage_is_partial(&self) -> bool {
        self.usage_is_partial || self.step_usage.as_ref().is_some_and(|(_, partial)| *partial)
    }

    pub(super) fn render_partial(&self) -> Option<String> {
        let mut sections = Vec::new();
        let mut text_parts = self.completed_texts.clone();
        if !self.current_text.trim().is_empty() {
            text_parts.push(self.current_text.clone());
        }
        if !text_parts.is_empty() {
            sections.push(format!(
                "已输出部分判断：
{}",
                bounded(
                    &text_parts.join(
                        "
"
                    ),
                    8000
                )
            ));
        }
        if !self.tool_findings.is_empty() {
            sections.push(format!(
                "已收集只读工具证据：
{}",
                bounded(
                    &self.tool_findings.join(
                        "

"
                    ),
                    12000
                )
            ));
        }
        if sections.is_empty() {
            None
        } else {
            Some(format!(
                "[未完成：子代理达到时间上限，以下为已获取的部分调查结果]

{}",
                sections.join(
                    "

"
                )
            ))
        }
    }
}
