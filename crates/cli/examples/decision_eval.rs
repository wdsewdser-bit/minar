//! Offline evaluator uses the production shared client; reads prepared historical samples, never opens a writable DB.
use harness_providers::decision::{DecisionBackend, DecisionConfig, DecisionResult};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::BTreeMap, time::Instant};
#[derive(Deserialize)]
struct Sample {
    gseq: i64,
    text: String,
    #[serde(default)]
    label: Option<bool>,
    #[serde(default)]
    recent: Vec<String>,
    #[serde(default)]
    files: Vec<String>,
}
#[derive(Serialize)]
struct Row {
    gseq: i64,
    label: Option<bool>,
    prediction: Option<bool>,
    probability: Option<f64>,
    latency_ms: u64,
    fallback: bool,
    reason: Option<String>,
}
fn percentile(values: &mut [u64], q: f64) -> Option<u64> {
    if values.is_empty() {
        None
    } else {
        values.sort_unstable();
        Some(values[((values.len() as f64 * q).ceil() as usize).saturating_sub(1).min(values.len() - 1)])
    }
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        return Err("usage: decision_eval SAMPLES_JSON REPORT_JSON [--no-key]".into());
    }
    let samples: Vec<Sample> = serde_json::from_slice(&std::fs::read(&args[1])?)?;
    if samples.len() > 100 {
        return Err("at most 100 samples per run".into());
    }
    let backend = DecisionBackend::default();
    let mut config = DecisionConfig { prefetch_backend: "gemini".into(), ..Default::default() };
    if args.iter().any(|s| s == "--no-key") {
        config.api_key_env = "HARNESS_OFFLINE_NO_KEY_UNSET".into();
    }
    backend.configure(config);
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = calls.clone();
    backend.set_audit_sink(std::sync::Arc::new(move |a| {
        if a.phase == "attempt" {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }));
    let mut rows = Vec::new();
    for sample in samples {
        let input = format!(
            "Current user request:\n{}\nRecent public messages:\n{}\nHot files:\n{}",
            sample.text,
            sample.recent.join("\n"),
            sample.files.join("\n")
        );
        let files = sample
            .files
            .iter()
            .take(16)
            .enumerate()
            .map(|(i, f)| (format!("file_{i}"), format!("Rate the relevance of file {f} to the current request.")))
            .collect::<BTreeMap<_, _>>();
        let start = Instant::now();
        let result = backend.decide_turn("offline-evaluation".into(), input, files, BTreeMap::new()).await;
        let (prediction, probability, reason) = match result {
            DecisionResult::Available(d) => (Some(d.prefetch_probability >= 0.5), Some(d.prefetch_probability), None),
            DecisionResult::Unavailable(reason) => (None, None, Some(reason)),
        };
        rows.push(Row {
            gseq: sample.gseq,
            label: sample.label,
            prediction,
            probability,
            latency_ms: start.elapsed().as_millis() as u64,
            fallback: prediction.is_none(),
            reason,
        });
        if calls.load(std::sync::atomic::Ordering::SeqCst) >= 200 {
            break;
        }
    }
    let labeled = rows.iter().filter(|r| r.label.is_some() && r.prediction.is_some()).count();
    let correct = rows.iter().filter(|r| r.label.is_some() && r.label == r.prediction).count();
    let mut latencies = rows.iter().filter(|r| !r.fallback).map(|r| r.latency_ms).collect::<Vec<_>>();
    let p50 = percentile(&mut latencies, 0.5);
    let p95 = percentile(&mut latencies, 0.95);
    let tp = rows.iter().filter(|r| r.label == Some(true) && r.prediction == Some(true)).count();
    let tn = rows.iter().filter(|r| r.label == Some(false) && r.prediction == Some(false)).count();
    let fp = rows.iter().filter(|r| r.label == Some(false) && r.prediction == Some(true)).count();
    let fn_ = rows.iter().filter(|r| r.label == Some(true) && r.prediction == Some(false)).count();
    let summary = json!({"samples":rows.len(),"http_calls":calls.load(std::sync::atomic::Ordering::SeqCst),"available":rows.iter().filter(|r|!r.fallback).count(),"fallback":rows.iter().filter(|r|r.fallback).count(),"labeled_available":labeled,"correct":correct,"accuracy":if labeled>0{Some(correct as f64/labeled as f64)}else{None},"p50_ms":p50,"p95_ms":p95,"threshold":0.5,"confusion":{"tp":tp,"tn":tn,"fp":fp,"fn":fn_},"positive_labels":rows.iter().filter(|r|r.label==Some(true)).count()});
    std::fs::write(&args[2], serde_json::to_vec_pretty(&json!({"summary":summary,"rows":rows}))?)?;
    println!("{}", summary);
    Ok(())
}
