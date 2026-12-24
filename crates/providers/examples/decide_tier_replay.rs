//! Replay both relative modes using live API, current value and prior assistant tail.
use harness_providers::decision::{DecisionBackend, DecisionConfig, DecisionResult};
use harness_types::auto_tier::{accepted_direction, relative_effort, relative_tier, AutoTierMode};
use harness_types::{ThinkingLevel, Tier};
use serde_json::{json, Value};
use std::io::{self, Read};
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let rows: Vec<Value> = serde_json::from_str(&input)?;
    let backend = DecisionBackend::default();
    backend.configure(DecisionConfig { auto_tier: true, timeout_ms: 3000, ..Default::default() });
    for row in rows {
        for mode in [AutoTierMode::Tier, AutoTierMode::Effort] {
            let current: Tier = serde_json::from_value(row["actual"].clone()).unwrap_or(Tier::Med);
            let effort: ThinkingLevel =
                serde_json::from_value(row["actual_effort"].clone()).unwrap_or(ThinkingLevel::Medium);
            let input = harness_types::auto_tier::decision_input(
                current,
                effort,
                row["text"].as_str().unwrap_or(""),
                row["assistant_tail"].as_str().unwrap_or(""),
            );
            let start = std::time::Instant::now();
            let (direction, confidence, suggested, reason) = match backend
                .decide_turn_with_selection(
                    row["session_id"].as_str().unwrap_or("replay").into(),
                    input,
                    Default::default(),
                    Default::default(),
                    Some(mode),
                )
                .await
            {
                DecisionResult::Available(d) => {
                    let raw = d.direction.as_deref().unwrap_or("keep");
                    let accepted = accepted_direction(raw, d.confidence, 0.6, 0.85, false);
                    let selected = if mode == AutoTierMode::Tier {
                        json!(relative_tier(current, accepted))
                    } else {
                        json!(relative_effort(effort, accepted))
                    };
                    (
                        d.direction.clone(),
                        d.confidence,
                        selected,
                        if raw == accepted { accepted.to_owned() } else { "below_confidence_keep".into() },
                    )
                }
                DecisionResult::Unavailable(r) => (None, None, Value::Null, r),
            };
            println!(
                "{}",
                json!({"gseq":row["gseq"],"mode":mode,"actual":if mode==AutoTierMode::Tier {&row["actual"]} else {&row["actual_effort"]},"direction":direction,"confidence":confidence,"suggested":suggested,"score":confidence,"reason":reason,"duration_ms":start.elapsed().as_millis()})
            );
        }
    }
    Ok(())
}
