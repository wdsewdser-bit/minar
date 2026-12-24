//! Opt-in end-of-turn decision contract. Semantic API plus conservative shared hard gates.
use harness_types::{RunId, SessionId, StepId};
use serde::Serialize;

pub const CONTINUE_NOTE: &str = "[自动续跑] 上一条回复列出了剩余步骤但未执行，请直接继续完成；确实需要用户输入的除外。";

#[derive(Clone, Debug, Serialize)]
pub struct EarlyStopContext {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub step_id: StepId,
    pub user_input: String,
    pub final_text: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct EarlyStopDecision {
    pub probability: Option<f64>,
    pub reason: String,
    pub duration_ms: u64,
}

impl EarlyStopDecision {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self { probability: None, reason: reason.into(), duration_ms: 0 }
    }
    pub fn should_resume(&self, threshold: f64) -> bool {
        harness_types::early_stop::passes_probability(self.probability, threshold)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probability_gate_is_fail_closed() {
        for p in [None, Some(f64::NAN), Some(-0.1), Some(1.1), Some(0.49)] {
            assert!(!EarlyStopDecision { probability: p, reason: String::new(), duration_ms: 0 }.should_resume(0.9));
        }
        for p in [0.9, 1.0] {
            assert!(
                EarlyStopDecision { probability: Some(p), reason: String::new(), duration_ms: 0 }.should_resume(0.9)
            );
        }
    }
}
