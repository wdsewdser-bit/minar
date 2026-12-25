//! One question to the endpoint: keys in turn, quotas, the audit entry.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};

use super::questions::{normalize_noul, normalize_score};
use super::{now_ms, DecisionBackend, DecisionResult, KeyState};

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
                reason: Some("调用取消或超时 / deadline exceeded".into()),
                key_index: None,
                key_suffix: None,
                rotated: false,
                phase: "completed",
            },
        };
        let result = match tokio::time::timeout(
            self.limit_or(Duration::from_secs(10)),
            self.request_inner(input, questions.clone(), &mut guard, timeout_ms),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => self.unavailable("调用超时 / deadline exceeded"),
        };
        match &result {
            DecisionResult::Available(answers) => {
                let mut summary = serde_json::Map::new();
                for (id, q) in questions.as_object().into_iter().flatten() {
                    let a = &answers[id];
                    let v = match q["type"].as_str() {
                        Some("noul") => normalize_noul(a).map(|s| json!(s)).unwrap_or(Value::Null),
                        Some("score") => normalize_score(q, a).map(|s| json!(s)).unwrap_or(Value::Null),
                        Some("choice") => a["choice"].clone(),
                        _ => Value::Null,
                    };
                    summary.insert(id.clone(), v);
                }
                guard.audit.result = json!({"status":"available","answers":summary});
                guard.audit.fallback = false;
                guard.audit.reason = None;
            }
            DecisionResult::Unavailable(reason) => guard.audit.reason = Some(reason.clone()),
        }
        result
    }

    async fn request_inner(
        &self,
        input: String,
        questions: Value,
        guard: &mut AuditGuard,
        timeout_ms: Option<u64>,
    ) -> DecisionResult<Value> {
        let config = self.stored_config();
        if !config.valid() {
            return self.unavailable("决策 API 配置无效");
        }
        if input.len() > 65536 || questions.as_object().is_none_or(|q| q.is_empty() || q.len() > 1000) {
            return self.unavailable("决策请求超出上限");
        }
        let limit = self.limit_or(Duration::from_millis(timeout_ms.unwrap_or(config.timeout_ms)));
        let key_start = Instant::now();
        let gen = self.config_gen.load(std::sync::atomic::Ordering::SeqCst);
        let keys = if let Some(keys) = self.cached_keys() {
            keys
        } else if let Some(keys) = self.stale_keys_refreshing(&config) {
            keys
        } else {
            let keys = tokio::task::spawn_blocking(self.key_lookup(config.clone())).await.unwrap_or_default();
            if self.config_gen.load(std::sync::atomic::Ordering::SeqCst) == gen {
                *self.key_cache.lock().expect("key cache") = Some((gen, Instant::now(), keys.clone()));
            }
            keys
        };
        guard.audit.key_lookup_ms = key_start.elapsed().as_millis() as u64;
        if keys.is_empty() {
            return self.unavailable("未配置 key / 决策 API 未配置");
        }
        let client = match self.http_client() {
            Some(client) => client,
            None => return self.unavailable("决策连接不可用"),
        };
        let body = json!({"model":config.model,"input":input,"questions":questions}).to_string();
        let mut attempts = 0;
        let mut last_auth_code: Option<u16> = None;
        for (index, key) in keys.iter().enumerate() {
            let fingerprint = blake3::hash(key.as_bytes()).to_hex().to_string();
            let state = self.states.lock().expect("key states").get(&fingerprint).cloned().unwrap_or_default();
            let now = now_ms();
            if state.exhausted_until_ms > now || state.cooldown_until_ms > now {
                continue;
            }
            guard.audit.key_index = Some(index + 1);
            guard.audit.key_suffix = Some(key.chars().rev().take(4).collect::<String>().chars().rev().collect());
            guard.audit.rotated = attempts > 0 || index > 0;
            attempts += 1;
            let mut header = match reqwest::header::HeaderValue::from_str(key.trim()) {
                Ok(h) => h,
                Err(_) => return self.unavailable("key 无效"),
            };
            header.set_sensitive(true);
            let request = client
                .post(&config.endpoint)
                .timeout(limit)
                .header("x-goog-api-key", header)
                .header("Content-Type", "application/json")
                .body(body.clone());
            let attempt_start = Instant::now();
            let response = match request.send().await {
                Ok(r) => r,
                Err(e) => {
                    let reason = if e.is_timeout() { "调用超时 / deadline exceeded" } else { "决策连接失败" };
                    if let Some(sink) = &guard.sink {
                        let mut attempt = guard.audit.clone();
                        attempt.phase = "attempt";
                        attempt.duration_ms = attempt_start.elapsed().as_millis() as u64;
                        attempt.reason = Some(reason.into());
                        attempt.result = json!({"status":"unavailable"});
                        sink(attempt);
                    }
                    return self.unavailable(reason);
                }
            };
            let code = response.status().as_u16();
            guard.audit.http_ms = guard.audit.http_ms.saturating_add(attempt_start.elapsed().as_millis() as u64);
            // reqwest's deadline covers the body, not just the headers. The
            // synchronous audit sink may block on a database commit. Defer
            // it until after the bounded read, still exactly once on early
            // return (size limit, timeout, read error) or cancellation.
            let http_attempt = guard.sink.as_ref().map(|sink| {
                let mut audit = guard.audit.clone();
                audit.phase = "attempt";
                audit.result = json!({"http_status": code});
                audit.reason = None;
                audit.fallback = code != 200;
                AuditGuard { sink: Some(sink.clone()), start: attempt_start, audit }
            });
            if response.content_length().is_some_and(|n| n > 2 * 1024 * 1024) {
                return self.unavailable("决策响应超出上限");
            }
            let mut response = response;
            let mut bytes = Vec::new();
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        if bytes.len() + chunk.len() > 2 * 1024 * 1024 {
                            return self.unavailable("决策响应超出上限");
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        return self.unavailable(if e.is_timeout() {
                            "调用超时 / deadline exceeded"
                        } else {
                            "决策响应读取失败"
                        })
                    }
                }
            }
            drop(http_attempt);
            if code == 429 {
                let details: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                let mut daily = false;
                let mut delay_ms = 60000;
                quota_fields(&details, &mut daily, &mut delay_ms);
                let now = now_ms();
                let state = if daily {
                    KeyState { exhausted_until_ms: next_pacific_midnight_ms(now), cooldown_until_ms: 0 }
                } else {
                    KeyState { exhausted_until_ms: 0, cooldown_until_ms: now.saturating_add(delay_ms.max(1)) }
                };
                if self.remember_key_state(fingerprint, state).is_err() {
                    return self.unavailable("决策 key 状态保存失败，已回退");
                }
                // No sleeping and no extra decision questions: retry the identical batch with the next key.
                continue;
            }
            if matches!(code, 401 | 403) {
                last_auth_code = Some(code);
                let state = KeyState { exhausted_until_ms: 0, cooldown_until_ms: now_ms().saturating_add(600_000) };
                if self.remember_key_state(fingerprint, state).is_err() {
                    return self.unavailable("决策 key 状态保存失败，已回退");
                }
                // Rotate to the next configured key instead of aborting on the first invalid key.
                continue;
            }
            if !(200..300).contains(&code) {
                return self.unavailable(&format!("决策 API 请求失败（{code}）"));
            }
            let value: Value = match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(_) => return self.unavailable("决策响应格式无效"),
            };
            if value["prompt_feedback"]["block_reason"].is_string() {
                return self.unavailable("决策输入被服务拒绝");
            }
            let Some(answers) = value.get("answers").filter(|v| v.is_object()) else {
                return self.unavailable("决策响应缺少答案");
            };
            for (id, q) in questions.as_object().expect("validated questions") {
                let answer = &answers[id];
                let valid = answer["type"] == q["type"]
                    && match q["type"].as_str() {
                        Some("noul") => normalize_noul(answer).is_some(),
                        Some("score") => normalize_score(q, answer).is_some(),
                        Some("choice") => answer["choice"].as_str().is_some_and(|v| q["criteria"].get(v).is_some()),
                        _ => false,
                    };
                if !valid {
                    return self.unavailable("决策响应格式无效");
                }
            }
            *self.reason.lock().expect("decision status") = None;
            return DecisionResult::Available(answers.clone());
        }
        if let Some(code) = last_auth_code {
            return self.unavailable(&format!("key 无效（{code}）"));
        }
        self.unavailable("所有 key 均在冷却中或今日已用完，已回退")
    }
}
