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
        s if s == "prefetch disabled" => "disabled",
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
        "main_not_dearer" => "主模型不比子代理贵，预取不省钱",
        "non_positive_net" => "预计省不下钱",
        "positive_net" => "预计能省钱",
        "unknown_price" => "缺少价格数据",
        "locating" => "正在本地定位",
        "investigating" => "正在只读调查",
        "precise_local" => "本地精确定位完成",
        "agent_finished" => "只读调查完成",
        "ranked_local" => "排名定位完成",
        "subagent_disabled" => "未启用预取子代理",
        "no_evidence" => "未注入预取证据",
        "timeout" => "预取超时，继续主对话",
        "fallback" => "已回退到主对话",
        "net_negative_auto_off" => "净收益为负，已自动关闭决策 API",
        "explicit_skip" => "本回合已跳过预取",
        "disabled" => "预取未启用",
        "no_source_workset" => "没有可定位的源码文件",
        "classifier_failed" => "预取判断不可用",
        "slice_generation_failed" => "定位生成失败",
        "source_read_failed" => "源码读取失败",
        "slice_rejected" => "定位结果校验未通过",
        "not_needed" => "不需要预取",
        "evidence_ready" => "预取证据已就绪",
        "vision_failed" => "图片信息提取失败",
        "vision_unsupported" => "当前预取模型不支持图片",
        _ => "已跳过",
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
            assert_ne!(label(code), "已跳过");
        }
        assert_eq!(label(reason_code("future opaque diagnostic", "")), "已跳过");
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
