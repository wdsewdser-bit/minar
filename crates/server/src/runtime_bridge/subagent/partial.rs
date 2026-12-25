//! What an unfinished child has produced so far: its text, tool evidence and usage.
use super::*;
use std::collections::VecDeque;

/// How much of the running step's text is kept: twice this at most, always its end.
const STEP_TEXT_BYTES: usize = 24_000;
/// How many finished step texts and tool results are kept, always the latest.
const KEPT_PARTS: usize = 16;

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct SubagentPartialState {
    pub(super) current_text: String,
    pub(super) completed_texts: VecDeque<String>,
    pub(super) tool_findings: VecDeque<String>,
    pub(super) usage: Option<TokenUsage>,
    pub(super) actual_model: Option<String>,
    pub(super) usage_is_partial: bool,
    pub(super) step_usage: Option<(TokenUsage, bool)>,
    /// What the CLI turns before the current one used, and whether that is only a part of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    earlier_turns: Option<(TokenUsage, bool)>,
}

impl SubagentPartialState {
    pub(super) fn push_delta(&mut self, delta: &str) {
        self.current_text.push_str(delta);
        // Cut rarely: moving the text on every delta would cost more than the memory.
        if self.current_text.len() > 2 * STEP_TEXT_BYTES {
            let start = self.current_text.ceil_char_boundary(self.current_text.len() - STEP_TEXT_BYTES);
            self.current_text.drain(..start);
        }
    }

    pub(super) fn finish_step_text(&mut self) {
        if !self.current_text.trim().is_empty() {
            push_bounded(&mut self.completed_texts, std::mem::take(&mut self.current_text));
        } else {
            self.current_text.clear();
        }
    }

    pub(super) fn push_tool_finding(&mut self, name: &str, input: &Value, output: &str) {
        let args = bounded(&input.to_string(), 240);
        let excerpt = bounded(output, 1600);
        push_bounded(&mut self.tool_findings, format!("[{name}({args})]\n{excerpt}"));
    }

    /// The latest tool results that fit into `max` characters.
    pub(super) fn recent_findings(&self, max: usize) -> String {
        newest_within(self.tool_findings.iter().map(String::as_str), "\n\n", max)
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

    /// A CLI turn reports its own total at the end; set aside what the turns before it used.
    pub(super) fn next_turn(&mut self) {
        let partial = self.usage_is_partial();
        self.earlier_turns = self.total_usage().map(|usage| (usage, partial));
        self.usage = None;
        self.step_usage = None;
        self.usage_is_partial = false;
    }

    pub(super) fn finish_step_usage(&mut self) {
        if let Some((usage, partial)) = self.step_usage.take() {
            self.add_usage(usage);
            self.usage_is_partial |= partial;
        }
    }

    pub(super) fn total_usage(&self) -> Option<TokenUsage> {
        let mut total = self.usage.clone();
        for (usage, _) in self.step_usage.iter().chain(&self.earlier_turns) {
            Self::accumulate(&mut total, usage.clone());
        }
        total
    }

    pub(super) fn usage_is_partial(&self) -> bool {
        self.usage_is_partial || self.step_usage.iter().chain(&self.earlier_turns).any(|(_, partial)| *partial)
    }

    pub(super) fn render_partial(&self) -> Option<String> {
        let texts = self.completed_texts.iter().chain(std::iter::once(&self.current_text));
        let text = texts.filter(|text| !text.trim().is_empty()).map(String::as_str).collect::<Vec<_>>().join("\n");
        let mut sections = Vec::new();
        if !text.is_empty() {
            sections.push(format!("已输出部分判断：\n{}", bounded_tail(&text, 8000)));
        }
        if !self.tool_findings.is_empty() {
            sections.push(format!("已收集只读工具证据：\n{}", self.recent_findings(12_000)));
        }
        (!sections.is_empty())
            .then(|| format!("[未完成：子代理达到时间上限，以下为已获取的部分调查结果]\n\n{}", sections.join("\n\n")))
    }
}

fn push_bounded(parts: &mut VecDeque<String>, part: String) {
    // A state from an older server can hold more.
    while parts.len() >= KEPT_PARTS {
        parts.pop_front();
    }
    parts.push_back(part);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unfinished_report_shows_the_latest_text_and_tool_results() {
        let mut state = SubagentPartialState::default();
        for step in 0..30 {
            state.push_delta(&format!("text {step}. {}", "x".repeat(600)));
            state.push_tool_finding("read", &json!({ "step": step }), &format!("result {step}."));
            state.finish_step_text();
        }
        state.push_delta("conclusion");

        let report = state.render_partial().unwrap();

        for latest in ["conclusion", "text 29.", "result 29.", "result 14."] {
            assert!(report.contains(latest), "{latest} is missing: {report}");
        }
        for oldest in ["text 0.", "result 0.", "result 13."] {
            assert!(!report.contains(oldest), "{oldest} should have made room: {report}");
        }
        assert!(report.find("result 14.") < report.find("result 29."));
    }

    #[test]
    fn a_long_child_keeps_the_end_of_its_text_in_bounded_memory() {
        let mut state = SubagentPartialState::default();
        for _ in 0..40_000 {
            state.push_delta("验证");
        }
        state.push_delta("conclusion");
        assert!(state.current_text.ends_with("conclusion"));
        assert!(state.current_text.len() <= 48_000);

        for step in 0..1_000 {
            state.finish_step_text();
            state.push_delta(&format!("step {step}"));
        }
        assert_eq!(state.completed_texts.len(), 16);
    }
}
