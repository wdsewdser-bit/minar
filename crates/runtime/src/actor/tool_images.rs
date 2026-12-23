//! Public bridge history must retain trusted screenshot references even though the native SDK runs tools.
use super::*;
impl<B: RuntimeBackend, T: ToolRunner> SessionActor<B, T> {
    pub(super) fn archive_tool_images(
        &mut self,
        turn: &mut ActiveTurn,
        call: CallId,
        name: &str,
        result: &ToolExecResult,
    ) {
        if result.images.is_empty() {
            return;
        }
        let use_message = self.make_message(
            Role::Assistant,
            vec![Block::ToolUse {
                call_id: call.clone(),
                name: name.to_owned(),
                input: serde_json::json!({}),
                rationale: None,
            }],
            Provenance::CoreSynthetic,
        );
        let result_message = self.make_message(
            Role::Tool,
            vec![Block::ToolResult {
                call_id: call,
                content: super::model_tool_text(name, result.output.clone()),
                is_error: result.is_error,
                artifact_ref: None,
                images: result.images.clone(),
            }],
            Provenance::CoreSynthetic,
        );
        turn.messages.extend([use_message, result_message]);
    }
}
