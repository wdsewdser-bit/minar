//! Classify stdin samples with shared API and precision gates; --audit-all also probes hard-gate rejects.
use harness_providers::decision::{
    early_stop_input, DecisionAudit, DecisionBackend, DecisionConfig, DecisionResult, EARLY_STOP_FINAL_CHARS,
};
use harness_types::early_stop::{has_continuation_signal, passes_probability};
use serde_json::{json, Value};
use std::{
    io::{self, Read},
    sync::{Arc, Mutex},
};
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin().read_to_string(&mut input)?;
    let samples: Vec<Value> = serde_json::from_str(&input)?;
    let audit_all = std::env::args().any(|arg| arg == "--audit-all");
    let backend = DecisionBackend::default();
    let config = DecisionConfig { early_stop: true, ..Default::default() };
    backend.configure(config.clone());
    let audits = Arc::new(Mutex::new(Vec::<DecisionAudit>::new()));
    let sink = audits.clone();
    backend.set_audit_sink(Arc::new(move |a| sink.lock().unwrap().push(a)));
    for row in samples {
        audits.lock().unwrap().clear();
        let started = std::time::Instant::now();
        let (user, text) = (row["user_text"].as_str().unwrap_or(""), row["assistant_text"].as_str().unwrap_or(""));
        let structural_signal = has_continuation_signal(text);
        let api_called = structural_signal || audit_all;
        let result = if api_called {
            backend.early_stop(row["session_id"].as_str().unwrap_or("replay").into(), user, text).await
        } else {
            DecisionResult::Unavailable("no_continuation_structure".into())
        };
        let (probability, api_reason) = match result {
            DecisionResult::Available(p) => (Some(p), None),
            DecisionResult::Unavailable(reason) => (None, Some(reason)),
        };
        let would_resume = structural_signal && passes_probability(probability, config.early_stop_threshold);
        let reason = if !structural_signal { Some("no_continuation_structure".to_owned()) } else { api_reason.clone() };
        let audit = audits.lock().unwrap();
        let attempts:Vec<Value>=audit.iter().filter(|a|a.phase=="attempt").map(|a|json!({"http_status":a.result["http_status"],"key_index":a.key_index,"rotated":a.rotated,"duration_ms":a.duration_ms,"reason":a.reason})).collect();
        let completed = audit.iter().find(|a| a.phase == "completed");
        println!(
            "{}",
            json!({"gseq":row["gseq"],"run_id":row["run_id"],"probability":probability,"threshold":config.early_stop_threshold,"structural_signal":structural_signal,"would_resume":would_resume,"reason":reason,"api_called":api_called,"api_reason":api_reason,"duration_ms":started.elapsed().as_millis(),"timeout_ms":config.early_stop_timeout_ms,"input_bytes":early_stop_input(user,text).len(),"original_final_chars":text.chars().count(),"sent_final_chars":text.chars().count().min(EARLY_STOP_FINAL_CHARS),"attempts":attempts,"key_lookup_ms":completed.map(|a|a.key_lookup_ms)})
        );
    }
    Ok(())
}
