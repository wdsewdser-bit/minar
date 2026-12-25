//! Why a model stopped. Every provider has its own words for it, and a turn only needs these four answers.

/// What the end of an answer means for the turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopClass {
    /// The model is done, or it waits for the results of its tool calls.
    Normal,
    /// The output limit or the context window cut the answer off.
    Truncated,
    /// A safety filter withheld the answer or broke it off.
    Safety,
    /// The provider could not finish the answer.
    Error,
}

impl StopClass {
    /// Reads the word of any provider, in upper or lower case. An unknown word counts as a normal end.
    pub fn of(reason: &str) -> Self {
        match reason.to_ascii_lowercase().as_str() {
            "length" | "max_tokens" | "max_output_tokens" | "model_context_window_exceeded" | "incomplete" => {
                Self::Truncated
            }
            "refusal"
            | "content_filter"
            | "safety"
            | "prohibited_content"
            | "blocklist"
            | "spii"
            | "recitation"
            | "image_safety"
            | "image_prohibited_content"
            | "image_recitation" => Self::Safety,
            "error"
            | "failed"
            | "insufficient_system_resource"
            | "other"
            | "language"
            | "malformed_function_call"
            | "malformed_response"
            | "unexpected_tool_call"
            | "too_many_tool_calls"
            | "missing_thought_signature"
            | "image_other"
            | "no_image" => Self::Error,
            _ => Self::Normal,
        }
    }

    /// Whether the text of a failed request says that a safety filter refused it. There is no common code for that: Claude
    /// names its safeguards or its usage policy (AUP), Azure its content management policy, and OpenAI says that it
    /// flagged the request.
    pub fn is_safety_error(message: &str) -> bool {
        const MARKERS: [&str; 3] =
            ["safeguards flagged", "content management policy", "flagged as potentially violating"];
        let text = message.to_ascii_lowercase();
        MARKERS.iter().any(|marker| text.contains(marker))
            || text.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| word == "aup")
    }

    /// The kind of content that a safety filter names in the text of a refused request. Claude writes it as
    /// `Details: [cyber]`, sometimes with backticks around the brackets.
    pub fn safety_category(message: &str) -> Option<&str> {
        const LABEL: &str = "details:";
        let at = message.to_ascii_lowercase().find(LABEL)? + LABEL.len();
        let rest = message[at..].trim_start_matches(|c: char| c.is_whitespace() || c == '`');
        let (category, _) = rest.strip_prefix('[')?.split_once(']')?;
        let is_word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
        (!category.is_empty() && category.len() <= 40 && category.chars().all(is_word)).then_some(category)
    }

    /// The word `ModelEvent::Finished` carries, the same for every provider.
    pub fn finish_reason(self, calls_tools: bool) -> &'static str {
        match self {
            Self::Normal if calls_tools => "tool_calls",
            Self::Normal => "stop",
            Self::Truncated => "length",
            Self::Safety => "content_filter",
            Self::Error => "error",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_of_every_provider_fall_into_four_classes() {
        for (class, words) in [
            (
                StopClass::Normal,
                &["end_turn", "stop_sequence", "tool_use", "stop", "STOP", "tool_calls", "completed", ""][..],
            ),
            (
                StopClass::Truncated,
                &["max_tokens", "MAX_TOKENS", "length", "max_output_tokens", "model_context_window_exceeded"],
            ),
            (
                StopClass::Safety,
                &["refusal", "content_filter", "SAFETY", "PROHIBITED_CONTENT", "BLOCKLIST", "SPII", "RECITATION"],
            ),
            (StopClass::Error, &["error", "insufficient_system_resource", "OTHER", "MALFORMED_FUNCTION_CALL"]),
        ] {
            for word in words {
                assert_eq!(StopClass::of(word), class, "{word}");
            }
        }
    }

    #[test]
    fn the_text_of_an_error_says_whether_a_safety_filter_refused_the_request() {
        for refused in [
            "API Error: Opus 5.5's safeguards flagged this message (https://www.anthropic.com/legal/aup).",
            "Claude Code is unable to respond to this request, which appears to violate our Usage Policy (https://www.anthropic.com/legal/aup).",
            "blocked: AUP",
            "HTTP 400: The response was filtered due to the prompt triggering Azure OpenAI's content management policy.",
            "HTTP 400: Your request was flagged as potentially violating our usage policy.",
        ] {
            assert!(StopClass::is_safety_error(refused), "{refused}");
        }
        for other in
            ["HTTP 429: rate limit", "context length exceeded", "connection reset by peer", "startup failed", ""]
        {
            assert!(!StopClass::is_safety_error(other), "{other}");
        }
    }

    #[test]
    fn a_refused_request_may_name_what_the_filter_saw() {
        for (details, category) in [
            ("Details: `[cyber]`", Some("cyber")),
            ("Details: [reasoning_extraction] and more", Some("reasoning_extraction")),
            ("", None),
            ("Details: none", None),
            ("Details: []", None),
            ("Details: [see the page]", None),
        ] {
            let message = format!("API Error: the safeguards flagged this message. {details}");
            assert_eq!(StopClass::safety_category(&message), category, "{details}");
        }
    }

    #[test]
    fn a_turn_reads_the_same_word_whatever_the_provider_said() {
        assert_eq!(StopClass::Normal.finish_reason(false), "stop");
        assert_eq!(StopClass::Normal.finish_reason(true), "tool_calls");
        // A cut-off or blocked answer is not a tool call, even with calls in it.
        assert_eq!(StopClass::Truncated.finish_reason(true), "length");
        assert_eq!(StopClass::Safety.finish_reason(true), "content_filter");
        assert_eq!(StopClass::Error.finish_reason(true), "error");
    }
}
