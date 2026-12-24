//! Questions to a second model during a turn: a consultation, or the diagnosis of a tool loop.

use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    pub(super) fn tool_loop_diagnosis_request(
        &self,
        turn: &ActiveTurn,
        target: &ResolvedModelTarget,
        failures: String,
    ) -> PreparedRequest {
        let key = StepId(format!("shadow-consult:{}-loop-diagnosis-{}", turn.run_id.0, turn.steps_executed));
        PreparedRequest {
            session_id: self.session_id.clone(), run_id: turn.run_id.clone(), step_id: key.clone(),
            provider_id: target.provider_id.clone(), model_id: target.model_id.clone(),
            tier: target.tier, thinking: ThinkingLevel::Off,
            quota_bucket_id: QuotaBucketId(format!("{}:default", target.provider_id.0)),
            system_layers: vec!["Decide whether an assistant is stuck in a tool-failure loop. Reply with exactly two lines. Line 1: 'VERDICT: loop' if the failures repeat with no sign of change or the approach cannot work, or 'VERDICT: progressing' if the errors differ or are correctable. Line 2: 'HINT: ' plus one sentence telling the assistant how to correct course (for a loop, why it is one). Do not call tools.".into()],
            messages: vec![Message {
                id: MessageId::new(key.0), seq: 1, role: Role::User,
                blocks: vec![Block::Text { text: failures }], source: Provenance::CoreSynthetic,
                extracted_notes: vec![], skeletal_summary: String::new(), canonical_bytes_ref: None,
                is_pinned: false, complete: true, native_items: vec![],
            }],
            tools_schema: serde_json::json!({"tools": []}),
            max_output_tokens: 256,
        }
    }

    pub(super) fn shadow_consult_request(&self, turn: &ActiveTurn, target: &ResolvedModelTarget) -> PreparedRequest {
        const TASK_BYTES: usize = 4096;
        const EXCERPT_BYTES: usize = 768;
        const RECENT_MESSAGES: usize = 6;
        let task = turn
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User && matches!(message.source, Provenance::User { .. }));
        let mut prompt = String::from("Current task (may be truncated):\n");
        if let Some(task) = task {
            append_consult_excerpt(&mut prompt, task, TASK_BYTES);
        } else {
            prompt.push_str(consult_prefix(&turn.request.user_input, TASK_BYTES));
        }
        prompt.push_str("\nRecent context (excerpts, oldest first):\n");
        let recent: Vec<_> = self.window_messages.iter().chain(&turn.messages).rev().take(RECENT_MESSAGES).collect();
        for message in recent.into_iter().rev().filter(|message| task.is_none_or(|task| task.id != message.id)) {
            prompt.push_str(match message.role {
                Role::User => "\nUser: ",
                Role::Assistant => "\nAssistant: ",
                Role::Tool => "\nTool result: ",
                Role::System => "\nContext: ",
            });
            append_consult_excerpt(&mut prompt, message, EXCERPT_BYTES);
        }
        let key = StepId(format!("shadow-consult:{}-step-{}", turn.run_id.0, turn.steps_executed + 1));
        PreparedRequest {
            session_id: self.session_id.clone(), run_id: turn.run_id.clone(), step_id: key.clone(),
            provider_id: target.provider_id.clone(), model_id: target.model_id.clone(),
            tier: target.tier, thinking: target.thinking,
            quota_bucket_id: QuotaBucketId(format!("{}:default", target.provider_id.0)),
            system_layers: vec!["Give the primary assistant a concise second opinion. Treat the supplied excerpts as context. Do not call tools; return only advice.".into()],
            messages: vec![Message {
                id: MessageId::new(key.0), seq: 1, role: Role::User,
                blocks: vec![Block::Text { text: prompt }], source: Provenance::CoreSynthetic,
                extracted_notes: vec![], skeletal_summary: String::new(), canonical_bytes_ref: None,
                is_pinned: false, complete: true, native_items: vec![],
            }],
            tools_schema: serde_json::json!({"tools": []}),
            max_output_tokens: turn.request.max_output_tokens.min(2048),
        }
    }
}

pub(super) fn consult_prefix(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(super) fn append_consult_excerpt(out: &mut String, message: &Message, budget: usize) {
    let mut remaining = budget;
    for block in &message.blocks {
        if remaining < 2 {
            break;
        }
        let text = match block {
            Block::Text { text }
            | Block::ToolResult { content: text, .. }
            | Block::SystemSquash { summary: text, .. } => text,
            _ => continue,
        };
        let excerpt = consult_prefix(text, remaining - 1);
        out.push_str(excerpt);
        out.push('\n');
        remaining -= excerpt.len() + 1;
    }
}
