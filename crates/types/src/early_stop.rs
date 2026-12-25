//! Conservative, shared end-of-turn hard gates used by runtime and offline replay.
pub const DEFAULT_THRESHOLD: f64 = 0.9;
pub const MIN_THRESHOLD: f64 = 0.85;
pub fn valid_threshold(threshold: f64) -> bool {
    threshold.is_finite() && (MIN_THRESHOLD..=1.0).contains(&threshold)
}
pub fn passes_probability(probability: Option<f64>, threshold: f64) -> bool {
    valid_threshold(threshold) && probability.is_some_and(|p| p.is_finite() && (threshold..=1.0).contains(&p))
}
/// Only a necessary condition: a list or future-work/continue phrase never bypasses the API.
/// Ignore fenced code and quoted text to avoid treating a quoted plan as an instruction to act.
pub fn has_continuation_signal(text: &str) -> bool {
    let mut fenced = false;
    let mut prose = String::new();
    for line in text.lines() {
        let s = line.trim();
        if s.starts_with("~~~") || s.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced || s.starts_with('>') {
            continue;
        }
        let lower = s.to_ascii_lowercase();
        if ["- ", "* ", "+ ", "• "].iter().any(|prefix| s.starts_with(prefix)) {
            return true;
        }
        let digits = s.chars().take_while(char::is_ascii_digit).count();
        if digits > 0 && [". ", ") ", "、"].iter().any(|sep| s[digits..].starts_with(sep)) {
            return true;
        }
        prose.push_str(&lower);
        prose.push('\n');
    }
    [
        "接下来",
        "还需要",
        "下一步",
        "剩余步骤",
        "剩下的步骤",
        "后续步骤",
        "要不要继续",
        "是否继续",
        "需要我继续",
        "可以继续吗",
        "shall i continue",
        "should i continue",
        "want me to continue",
        "would you like me to continue",
        "next step",
        "remaining steps",
        "still need",
        "i will next",
    ]
    .iter()
    .any(|phrase| prose.contains(phrase))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_probability_and_structure_are_independent_required_gates() {
        for p in [None, Some(f64::NAN), Some(-0.1), Some(1.1), Some(0.849), Some(0.899)] {
            assert!(!passes_probability(p, DEFAULT_THRESHOLD));
        }
        assert!(passes_probability(Some(0.9), DEFAULT_THRESHOLD));
        assert!(passes_probability(Some(0.86), 0.85));
        assert!(!passes_probability(Some(1.0), 0.84));
        for text in [
            "接下来运行测试",
            "还需要验证",
            "下一步：检查",
            "要不要继续？",
            "Should I continue?",
            "Next steps: test",
            "1. verify",
            "- run tests",
            "1、验证",
        ] {
            assert!(has_continuation_signal(text), "{text}");
        }
        for text in [
            "这个文件管理 Actor 状态机。工具输出被压缩，后面的实现没有读到。",
            "完成",
            "> 接下来运行测试",
            "```text
- next steps
```",
        ] {
            assert!(!has_continuation_signal(text), "{text}");
        }
    }
}
