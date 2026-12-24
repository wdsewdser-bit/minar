//! Tools that only tell something: progress for the user, reasons to stop, and the session's own log.

use super::*;

impl ToolCall {
    /// Shows progress to the user. Its images are checked and stored first: when one is bad, nothing is shown and the
    /// model reads why.
    pub(super) async fn report(self: &Arc<Self>) -> CallResult {
        let call = self.clone();
        let published = off_worker(move || {
            use harness_tools::report_images::{load_report_images, parse_report_image_paths};
            let runner = &call.runner;
            let paths = parse_report_image_paths(call.input.get("images"))?;
            let images = load_report_images(&runner.workspace_root, &runner.store, &paths)?;
            tool_images::publish_report_images(&runner.store, runner.tool_event_session_id(), &images)
        });
        let images: Vec<Value> = published.await.map_err(|error| {
            failed(format!("{error}\nThe report was not shown. Fix or drop images and call report again."))
        })?;
        let text = self.input["text"].as_str().unwrap_or("").trim();
        let mut running = self.started();
        running["arguments"] = json!({"text": text});
        self.card("running", running);
        let arguments = json!({"text": text, "images": self.input["images"]});
        self.card("completed", json!({"arguments": arguments, "images": images, "output": "ok"}));
        Ok(ToolExecResult::ok_readonly("ok"))
    }

    pub(super) async fn session_logs(self: &Arc<Self>) -> CallResult {
        let hint = self.soft_gate(true)?;
        let call = self.clone();
        let logs = off_worker(move || {
            run_code_host::session_logs_result(&call.runner.store, &call.runner.session_id, &call.input)
        })
        .await;
        let is_error = logs.is_err();
        let logs = logs.unwrap_or_else(|error| json!({"ok": false, "error": error.to_string()}));
        let output = serde_json::to_string_pretty(&logs).unwrap_or_else(|_| "{}".to_owned());
        let (shown, cut) = card_output(&output);
        let display = tool_display::build_tool_display(&self.name, &logs);
        let state = if is_error { "failed" } else { "completed" };
        self.card(state, json!({"output": shown, "output_truncated": cut, "display": display}));
        let output = self.runner.behavior_gate_postprocess_classic(&self.features, 0, hint.as_ref(), None, output);
        Ok(ToolExecResult { is_error, ..ToolExecResult::ok_readonly(output) })
    }
}

pub(super) fn report_safety_block(input: &Value) -> ToolExecResult {
    let invalid = |message: &str| failed(format!("INVALID_ARGUMENT: {message}"));
    let Some(reason) = input["reason"].as_str().map(str::trim).filter(|text| !text.is_empty()) else {
        return invalid("report_safety_block requires a non-empty reason");
    };
    if input.as_object().is_some_and(|fields| fields.keys().any(|key| key != "reason")) {
        return invalid("report_safety_block accepts only reason");
    }
    ToolExecResult::ok_readonly("ok").with_harness_note("report_safety_block", reason)
}

pub(super) fn report_blocker(input: &Value) -> ToolExecResult {
    let invalid = |message: &str| failed(format!("INVALID_ARGUMENT: {message}"));
    let Some(summary) = input["summary"].as_str().map(str::trim).filter(|text| !text.is_empty()) else {
        return invalid("report_blocker requires a non-empty summary");
    };
    if input
        .get("kind")
        .is_some_and(|kind| !matches!(kind.as_str(), Some("missing_input" | "broken_tool" | "environment" | "other")))
    {
        return invalid("kind must be missing_input, broken_tool, environment, or other");
    }
    if input.as_object().is_some_and(|fields| fields.keys().any(|key| key != "summary" && key != "kind")) {
        return invalid("report_blocker accepts only summary and kind");
    }
    ToolExecResult::ok_readonly("ok").with_harness_note("report_blocker", summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_blocker_validates_summary_and_kind() {
        for input in [
            json!({}),
            json!({"summary": 42}),
            json!({"summary": "  "}),
            json!({"summary": "Blocked", "kind": "unexpected"}),
        ] {
            let result = report_blocker(&input);
            assert!(result.is_error && result.output.starts_with("INVALID_ARGUMENT:"));
            assert!(result.reported_blocker().is_none());
        }
        for input in [json!({"summary": "Blocked"}), json!({"summary": " Blocked ", "kind": "missing_input"})] {
            let result = report_blocker(&input);
            assert!(!result.is_error);
            assert_eq!(result.output, "ok");
            assert_eq!(result.reported_blocker(), Some("Blocked"));
        }
    }

    #[test]
    fn report_safety_block_validates_reason() {
        for input in [json!({}), json!({"reason": 42}), json!({"reason": "  "}), json!({"reason": "x", "extra": 1})] {
            let result = report_safety_block(&input);
            assert!(result.is_error && result.output.starts_with("INVALID_ARGUMENT:"));
            assert!(result.reported_stop().is_none());
        }
        let result = report_safety_block(&json!({"reason": " Credential theft "}));
        assert!(!result.is_error);
        assert_eq!(result.output, "ok");
        let (source, text, reason) = result.reported_stop().unwrap();
        assert_eq!(
            (source, text.as_str(), reason.as_str()),
            ("report_safety_block", "Credential theft", "safety_block: Credential theft")
        );
        assert!(result.reported_blocker().is_none());
    }
}
