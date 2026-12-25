//! Stable public reason vocabulary; raw diagnostics remain available separately.
use serde_json::{json, Value};
pub fn reason_code(raw: &str, action: &str) -> &'static str {
    match raw {
        "main_not_dearer" => "main_not_dearer",
        "non_positive_net" => "non_positive_net",
        "positive_net" => "positive_net",
        "unknown_price" => "unknown_price",
        "locating" => "locating",
        "investigating" => "investigating",
        "precise_local" => "precise_local",
        "agent_finished" => "agent_finished",
        "ranked_local" => "ranked_local",
        "subagent_disabled" => "subagent_disabled",
        "no_evidence" => "no_evidence",
        "timeout" | "shared_pre_turn_deadline" => "timeout",
        "fallback" => "fallback",
        "net_negative_auto_off" => "net_negative_auto_off",
        s if s.starts_with("rule:net_negative_auto_off") => "net_negative_auto_off",
        s if s.contains("skip_prefetch") => "explicit_skip",
        "prefetch disabled" => "disabled",
        s if s.starts_with("rule:no_source_workset") => "no_source_workset",
        s if s.contains("deadline exceeded") => "timeout",
        s if s.contains("classifier request or response failed") => "classifier_failed",
        s if s.contains("slice generation failed") => "slice_generation_failed",
        s if s.contains("source reader failed") => "source_read_failed",
        s if s.contains("slice rejected") => "slice_rejected",
        s if s.contains("med vision extraction failed") => "vision_failed",
        s if s.contains("vision unsupported") => "vision_unsupported",
        "" if action == "pass" => "not_needed",
        "" if action == "prefetch" => "evidence_ready",
        _ => "unknown",
    }
}
pub fn label(code: &str) -> &'static str {
    match code {
        "main_not_dearer" => "The main model is not dearer than the subagent, so a prefetch saves nothing",
        "non_positive_net" => "No saving expected",
        "positive_net" => "A saving is expected",
        "unknown_price" => "The price is not known",
        "locating" => "Locating in the local files",
        "investigating" => "Investigating (read only)",
        "precise_local" => "Located in the local files",
        "agent_finished" => "Investigation finished (read only)",
        "ranked_local" => "Located by rank",
        "subagent_disabled" => "The prefetch subagent is off",
        "no_evidence" => "No prefetch evidence was added",
        "timeout" => "The prefetch timed out; the main conversation goes on",
        "fallback" => "Back to the main conversation",
        "net_negative_auto_off" => "It cost more than it saved, so the decision API was switched off",
        "explicit_skip" => "No prefetch in this turn",
        "disabled" => "The prefetch is off",
        "no_source_workset" => "There are no source files to look at",
        "classifier_failed" => "The prefetch decision is not available",
        "slice_generation_failed" => "The locations could not be generated",
        "source_read_failed" => "The source files could not be read",
        "slice_rejected" => "The locations did not pass the check",
        "not_needed" => "No prefetch needed",
        "evidence_ready" => "The prefetch evidence is ready",
        "vision_failed" => "The image could not be read",
        "vision_unsupported" => "The prefetch model does not take images",
        _ => "Skipped",
    }
}
pub fn project(kind: &str, data: &mut Value) {
    if !matches!(
        kind,
        "prefetch.completed"
            | "prefetch.progress"
            | "prefetch.cost_estimate"
            | "prefetch.timeout"
            | "prefetch.auto_off"
    ) {
        return;
    }
    let raw = if kind == "prefetch.cost_estimate" {
        data["estimate"]["reason"].as_str()
    } else if kind == "prefetch.auto_off" {
        data["reason_code"].as_str().or_else(|| data["reason"].as_str())
    } else {
        data["reason"].as_str()
    }
    .unwrap_or("");
    let code = reason_code(raw, data["action"].as_str().unwrap_or(""));
    data["reason_code"] = json!(code);
    data["reason_label"] = json!(label(code));
    data["authoritative"] = json!(kind == "prefetch.completed" || kind == "prefetch.timeout");
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_prefetch_reason_has_a_label_and_an_unknown_one_is_safe() {
        for code in [
            "main_not_dearer",
            "non_positive_net",
            "positive_net",
            "unknown_price",
            "precise_local",
            "agent_finished",
            "timeout",
            "fallback",
            "locating",
            "investigating",
        ] {
            assert_eq!(reason_code(code, ""), code);
            assert_ne!(label(code), "Skipped");
        }
        assert_eq!(label(reason_code("future opaque diagnostic", "")), "Skipped");
    }
    #[test]
    fn progress_is_not_the_result_and_the_final_action_wins() {
        let mut p = json!({"state":"skipped","reason":"main_not_dearer"});
        project("prefetch.progress", &mut p);
        assert_eq!(p["authoritative"], false);
        let mut f = json!({"action":"pass"});
        project("prefetch.completed", &mut f);
        assert_eq!(f["reason_code"], "not_needed");
        assert_eq!(f["authoritative"], true);
    }
    #[test]
    fn pass_with_positive_decision_is_not_not_needed() {
        let mut f = json!({"action":"pass","reason":"no_evidence"});
        project("prefetch.completed", &mut f);
        assert_eq!(f["reason_code"], "no_evidence");
    }
}
