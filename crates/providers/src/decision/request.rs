//! One question to the endpoint: keys in turn, quotas, the audit entry.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};

use super::questions::{normalize_noul, normalize_score};
use super::{now_ms, DecisionBackend, DecisionConfig, DecisionResult, KeyState};

/// Why there is no answer, as the settings page shows it.
type Reason = std::borrow::Cow<'static, str>;

const TIMED_OUT: &str = "The call timed out";

/// A larger answer is not read.
const ANSWER_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, Serialize)]
pub struct DecisionAudit {
    pub session_id: Option<String>,
    pub backend: &'static str,
    pub duration_ms: u64,
    pub key_lookup_ms: u64,
    pub http_ms: u64,
    pub result: Value,
    pub fallback: bool,
    pub reason: Option<String>,
    pub key_index: Option<usize>,
    pub key_suffix: Option<String>,
    pub rotated: bool,
    pub phase: &'static str,
}

pub(super) type AuditSink = Arc<dyn Fn(DecisionAudit) + Send + Sync>;

struct AuditGuard {
    sink: Option<AuditSink>,
    start: Instant,
    audit: DecisionAudit,
}

impl AuditGuard {
    /// The entry of one attempt. The sink may wait for a database commit, so it is only written when the attempt is
    /// over and its answer read; that also covers one that is too large, breaks off or is cancelled.
    fn attempt(&self, start: Instant, result: Value, reason: Option<String>, fallback: bool) -> Self {
        let audit = DecisionAudit { phase: "attempt", result, reason, fallback, ..self.audit.clone() };
        Self { sink: self.sink.clone(), start, audit }
    }
}

impl Drop for AuditGuard {
    fn drop(&mut self) {
        self.audit.duration_ms = self.start.elapsed().as_millis() as u64;
        if let Some(sink) = &self.sink {
            sink(self.audit.clone());
        }
    }
}

/// IANA timezone rules handle both PST/PDT and 23/25-hour days.
pub fn next_pacific_midnight_ms(at_ms: i64) -> i64 {
    use chrono::TimeZone;
    let local = chrono::Utc
        .timestamp_millis_opt(at_ms)
        .single()
        .expect("timestamp")
        .with_timezone(&chrono_tz::America::Los_Angeles);
    let midnight = local.date_naive().succ_opt().expect("next day").and_hms_opt(0, 0, 0).expect("midnight");
    chrono_tz::America::Los_Angeles
        .from_local_datetime(&midnight)
        .earliest()
        .expect("Pacific midnight")
        .timestamp_millis()
}

/// How long a key rests after it ran into its quota: until the next day in California if the daily one is used up.
pub(super) fn rest_after_quota(answer: &[u8], now: i64) -> KeyState {
    let details: Value = serde_json::from_slice(answer).unwrap_or(Value::Null);
    let mut daily = false;
    let mut delay_ms = 60000;
    quota_fields(&details, &mut daily, &mut delay_ms);
    if daily {
        KeyState { exhausted_until_ms: next_pacific_midnight_ms(now), cooldown_until_ms: 0 }
    } else {
        KeyState { exhausted_until_ms: 0, cooldown_until_ms: now.saturating_add(delay_ms.max(1)) }
    }
}

fn quota_fields(value: &Value, daily: &mut bool, delay_ms: &mut i64) {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                if key == "quotaId" && v.as_str().is_some_and(|s| s.to_ascii_lowercase().contains("perday")) {
                    *daily = true;
                }
                if key == "retryDelay" {
                    if let Some(ms) = v.as_str().and_then(crate::quota_reset::parse_duration_ms) {
                        *delay_ms = ms;
                    }
                }
                quota_fields(v, daily, delay_ms);
            }
        }
        Value::Array(values) => {
            for value in values {
                quota_fields(value, daily, delay_ms);
            }
        }
        _ => {}
    }
}

/// What an answer says: a number from 0 to 1 or the chosen option. Nothing if it does not fit its question.
fn meaning(question: &Value, answer: &Value) -> Option<Value> {
    match question["type"].as_str()? {
        "noul" => normalize_noul(answer).map(|number| json!(number)),
        "score" => normalize_score(question, answer).map(|number| json!(number)),
        "choice" => {
            let choice = answer["choice"].as_str()?;
            question["criteria"].get(choice).map(|_| json!(choice))
        }
        _ => None,
    }
}

/// The answers, if every question has one that fits it.
pub(super) fn answers_to(questions: &Value, answer: &[u8]) -> Result<Value, &'static str> {
    const INVALID: &str = "The response of the decision API has a wrong format";
    let value: Value = serde_json::from_slice(answer).map_err(|_| INVALID)?;
    if value["prompt_feedback"]["block_reason"].is_string() {
        return Err("The decision API refused the input");
    }
    let answers =
        value.get("answers").filter(|v| v.is_object()).ok_or("The response of the decision API has no answers")?;
    for (id, question) in questions.as_object().into_iter().flatten() {
        if answers[id]["type"] != question["type"] || meaning(question, &answers[id]).is_none() {
            return Err(INVALID);
        }
    }
    Ok(answers.clone())
}

fn key_header(key: &str) -> Result<reqwest::header::HeaderValue, &'static str> {
    let mut header = reqwest::header::HeaderValue::from_str(key.trim()).map_err(|_| "The key is not valid")?;
    header.set_sensitive(true);
    Ok(header)
}

/// Sends one attempt and reads its answer.
async fn send(request: reqwest::RequestBuilder, guard: &mut AuditGuard) -> Result<(u16, Vec<u8>), &'static str> {
    let start = Instant::now();
    let response = match request.send().await {
        Ok(response) => response,
        Err(e) => {
            let reason = if e.is_timeout() { TIMED_OUT } else { "The connection to the decision API failed" };
            drop(guard.attempt(start, json!({"status":"unavailable"}), Some(reason.into()), true));
            return Err(reason);
        }
    };
    let status = response.status().as_u16();
    guard.audit.http_ms = guard.audit.http_ms.saturating_add(start.elapsed().as_millis() as u64);
    let _attempt = guard.attempt(start, json!({"http_status": status}), None, status != 200);
    Ok((status, read_answer(response).await?))
}

async fn read_answer(mut response: reqwest::Response) -> Result<Vec<u8>, &'static str> {
    const TOO_LARGE: &str = "The response of the decision API is too large";
    if response.content_length().is_some_and(|n| n > ANSWER_LIMIT as u64) {
        return Err(TOO_LARGE);
    }
    let broken = |e: reqwest::Error| {
        if e.is_timeout() {
            TIMED_OUT
        } else {
            "The response of the decision API could not be read"
        }
    };
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(broken)? {
        if bytes.len() + chunk.len() > ANSWER_LIMIT {
            return Err(TOO_LARGE);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

impl DecisionBackend {
    pub(super) fn unavailable<T>(&self, reason: &str) -> DecisionResult<T> {
        *self.reason.lock().expect("decision status") = Some(reason.into());
        DecisionResult::Unavailable(reason.into())
    }

    pub(super) async fn request(&self, input: String, questions: Value) -> DecisionResult<Value> {
        self.request_audited(input, questions, None).await
    }

    pub(super) async fn request_audited(
        &self,
        input: String,
        questions: Value,
        session_id: Option<String>,
    ) -> DecisionResult<Value> {
        self.request_audited_timeout(input, questions, session_id, None).await
    }

    pub(super) async fn request_audited_timeout(
        &self,
        input: String,
        questions: Value,
        session_id: Option<String>,
        timeout_ms: Option<u64>,
    ) -> DecisionResult<Value> {
        let mut guard = AuditGuard {
            sink: self.sink.lock().expect("decision audit").clone(),
            start: Instant::now(),
            audit: DecisionAudit {
                session_id,
                backend: "gemini",
                duration_ms: 0,
                key_lookup_ms: 0,
                http_ms: 0,
                result: json!({"status":"unavailable"}),
                fallback: true,
                reason: Some("The call was cancelled or timed out".into()),
                key_index: None,
                key_suffix: None,
                rotated: false,
                phase: "completed",
            },
        };
        let limit = self.limit_or(Duration::from_secs(10));
        let result = match tokio::time::timeout(limit, self.ask(input, &questions, &mut guard, timeout_ms)).await {
            Ok(Ok(answers)) => {
                *self.reason.lock().expect("decision status") = None;
                DecisionResult::Available(answers)
            }
            Ok(Err(reason)) => self.unavailable(&reason),
            Err(_) => self.unavailable(TIMED_OUT),
        };
        match &result {
            DecisionResult::Available(answers) => {
                let mut summary = serde_json::Map::new();
                for (id, question) in questions.as_object().into_iter().flatten() {
                    summary.insert(id.clone(), meaning(question, &answers[id]).unwrap_or(Value::Null));
                }
                guard.audit.result = json!({"status":"available","answers":summary});
                guard.audit.fallback = false;
                guard.audit.reason = None;
            }
            DecisionResult::Unavailable(reason) => guard.audit.reason = Some(reason.clone()),
        }
        result
    }

    /// Asks with one key after the other until one of them gets an answer.
    async fn ask(
        &self,
        input: String,
        questions: &Value,
        guard: &mut AuditGuard,
        timeout_ms: Option<u64>,
    ) -> Result<Value, Reason> {
        let config = self.stored_config();
        if !config.valid() {
            return Err("The settings of the decision API are not valid".into());
        }
        if input.len() > 65536 || questions.as_object().is_none_or(|q| q.is_empty() || q.len() > 1000) {
            return Err("The request to the decision API is too large".into());
        }
        let limit = self.limit_or(Duration::from_millis(timeout_ms.unwrap_or(config.timeout_ms)));
        let key_start = Instant::now();
        let keys = self.usable_keys(&config).await;
        guard.audit.key_lookup_ms = key_start.elapsed().as_millis() as u64;
        if keys.is_empty() {
            return Err("No key: the decision API is not set up".into());
        }
        let client = self.http_client().ok_or("The decision API cannot be reached")?;
        let body = json!({"model":config.model,"input":input,"questions":questions}).to_string();
        let mut refused = None;
        for (index, key) in keys.iter().enumerate() {
            let fingerprint = blake3::hash(key.as_bytes()).to_hex().to_string();
            if self.is_resting(&fingerprint) {
                continue;
            }
            guard.audit.key_index = Some(index + 1);
            guard.audit.key_suffix = Some(key.chars().rev().take(4).collect::<String>().chars().rev().collect());
            guard.audit.rotated = index > 0;
            let request = client
                .post(&config.endpoint)
                .timeout(limit)
                .header("x-goog-api-key", key_header(key)?)
                .header("Content-Type", "application/json")
                .body(body.clone());
            let (status, answer) = send(request, guard).await?;
            let rest = match status {
                200..=299 => return Ok(answers_to(questions, &answer)?),
                429 => rest_after_quota(&answer, now_ms()),
                401 | 403 => {
                    refused = Some(status);
                    KeyState { exhausted_until_ms: 0, cooldown_until_ms: now_ms().saturating_add(600_000) }
                }
                _ => return Err(format!("The decision API failed ({status})").into()),
            };
            // No waiting: the next key gets the same questions at once.
            if self.remember_key_state(fingerprint, rest).is_err() {
                return Err("The state of the decision API keys could not be saved; it is not used this time".into());
            }
        }
        Err(match refused {
            Some(status) => format!("The key is not valid ({status})").into(),
            None => "All keys are cooling down or used up for today; the decision API is not used this time".into(),
        })
    }

    /// The keys, if possible without waiting: old ones are used at once and read again in the background.
    async fn usable_keys(&self, config: &DecisionConfig) -> Vec<String> {
        let gen = self.config_gen.load(std::sync::atomic::Ordering::SeqCst);
        if let Some(keys) = self.cached_keys().or_else(|| self.stale_keys_refreshing(config)) {
            return keys;
        }
        let keys = tokio::task::spawn_blocking(self.key_lookup(config.clone())).await.unwrap_or_default();
        if self.config_gen.load(std::sync::atomic::Ordering::SeqCst) == gen {
            *self.key_cache.lock().expect("key cache") = Some((gen, Instant::now(), keys.clone()));
        }
        keys
    }

    /// The key ran into its quota or was refused, and its time is not over.
    fn is_resting(&self, fingerprint: &str) -> bool {
        let now = now_ms();
        let states = self.states.lock().expect("key states");
        states.get(fingerprint).is_some_and(|key| key.exhausted_until_ms > now || key.cooldown_until_ms > now)
    }
}
