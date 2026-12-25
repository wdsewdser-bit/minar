//! Parse reset timestamps without exposing raw provider error bodies or guessing a time zone.
use chrono::{DateTime, NaiveTime, TimeZone, Utc};
use harness_types::ProviderError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How long an account that reached its limit is left alone. Stored with the account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cooldown {
    pub until: i64,
    /// The backend did not say when the limit ends.
    pub estimated: bool,
    /// How many times in a row that was so: the next estimate is longer.
    #[serde(default)]
    pub attempts: u8,
}

impl Cooldown {
    pub fn from_reset(now: i64, reset: Option<i64>, previous: Option<Self>) -> Self {
        // Requests that were already running when the account hit its limit report it once more.
        // That is still the same round: keep the cooldown, or the reset time, that it started with.
        if let (None, Some(current)) = (reset, previous.filter(|c| c.until > now)) {
            return current;
        }
        let attempts = match reset {
            Some(_) => 0,
            None => previous.filter(|c| c.estimated).map_or(1, |c| c.attempts.saturating_add(1)),
        };
        Self {
            until: reset.unwrap_or_else(|| now.saturating_add(quota_backoff_ms(attempts))),
            estimated: reset.is_none(),
            attempts,
        }
    }

    /// The error of a request that has to wait for it. `what` ends before the time.
    pub(crate) fn error(&self, what: &str, now: i64) -> ProviderError {
        let at = DateTime::from_timestamp_millis(self.until).map_or_else(|| self.until.to_string(), |t| t.to_rfc3339());
        let estimated = if self.estimated { " (local estimate)" } else { "" };
        ProviderError::RateLimited {
            message: format!("{what} {at}{estimated}"),
            retry_after_ms: Some(self.until.saturating_sub(now).max(0) as u64),
        }
    }
}

/// Unknown quota reset: 5, 10, 20, 40, then at most 60 minutes.
pub fn quota_backoff_ms(attempt: u8) -> i64 {
    (300_000_i64 << attempt.saturating_sub(1).min(4)).min(3_600_000)
}

pub fn parse_quota_reset_time(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value.trim()).ok().map(|at| at.timestamp_millis())
}

/// Adds up the `<number><unit>` pairs at the start of a text, as in `2h30m15s`, `39.5s`, `1d 2h 15m` or `: "45m".`.
/// What follows them does not matter.
pub(crate) fn parse_duration_ms(text: &str) -> Option<i64> {
    let mut rest = text.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '=' | '"' | '\''));
    let mut total = 0.0;
    while let Some((ms, after)) = leading_duration_ms(rest) {
        total += ms;
        rest = after.trim_start();
    }
    (total > 0.0 && total < i64::MAX as f64).then(|| total.ceil() as i64)
}

/// One `<number><unit>` pair in milliseconds, and the text behind it.
fn leading_duration_ms(text: &str) -> Option<(f64, &str)> {
    let (number, rest) = text.split_at(text.find(|c: char| !c.is_ascii_digit() && c != '.')?);
    let rest = rest.trim_start();
    let (unit, rest) = rest.split_at(rest.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(rest.len()));
    let unit_ms = match unit.to_ascii_lowercase().as_str() {
        "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => 1.0,
        "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
        "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
        "d" | "day" | "days" => 86_400_000.0,
        _ => return None,
    };
    Some((number.parse::<f64>().ok()? * unit_ms, rest))
}

/// Whether a message of the Claude or AGY command line says that a limit is reached.
pub(crate) fn is_rate_limit_text(text: &str) -> bool {
    const WORDS: [&str; 10] = [
        "rate limit",
        "rate_limit",
        "too many requests",
        "usage limit",
        "usage_limit",
        "quota exceeded",
        "resource_exhausted",
        "out of usage credits",
        "insufficient_quota",
        "insufficient quota",
    ];
    let text = text.to_ascii_lowercase();
    WORDS.iter().any(|word| text.contains(word))
        || (text.contains("hit your") && text.contains("limit"))
        || names_status_429(&text)
}

/// The number 429 on its own, not inside of `step 1429` or `0.429`.
fn names_status_429(text: &str) -> bool {
    text.match_indices("429").any(|(at, found)| {
        let before = text[..at].chars().next_back();
        let after = text[at + found.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit() || c == '.') && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

pub fn quota_reset_from_message(message: &str, now: i64) -> Option<i64> {
    let future = |at: i64| at > now;
    if let Some(obj) = message
        .find('{')
        .and_then(|start| serde_json::Deserializer::from_str(&message[start..]).into_iter::<Value>().next()?.ok())
    {
        let fields = obj.get("error").unwrap_or(&obj);
        let absolute = ["resets_at", "reset_at", "resetsAt", "quotaResetTimeStamp"]
            .iter()
            .find_map(|key| {
                let value = &fields[*key];
                value
                    .as_i64()
                    .and_then(|secs| secs.checked_mul(1000))
                    .or_else(|| parse_quota_reset_time(value.as_str()?))
            })
            .or_else(|| fields["reset_at_ms"].as_i64());
        if let Some(at) = absolute.filter(|at| future(*at)) {
            return Some(at);
        }
        if let Some(after) = fields["resets_in_seconds"]
            .as_i64()
            .filter(|v| *v > 0)
            .and_then(|secs| secs.checked_mul(1000))
            .and_then(|ms| now.checked_add(ms))
        {
            return Some(after);
        }
        // Google / AGY RPC error details: metadata.quotaResetTimeStamp / quotaResetDelay / retryDelay.
        if let Some(details) = fields.get("details").and_then(Value::as_array) {
            for detail in details {
                if let Some(meta) = detail.get("metadata") {
                    if let Some(at) =
                        meta["quotaResetTimeStamp"].as_str().and_then(parse_quota_reset_time).filter(|at| future(*at))
                    {
                        return Some(at);
                    }
                    if let Some(ms) = meta["quotaResetDelay"].as_str().and_then(parse_duration_ms) {
                        if let Some(at) = now.checked_add(ms).filter(|at| future(*at)) {
                            return Some(at);
                        }
                    }
                }
                if let Some(ms) = detail["retryDelay"].as_str().and_then(parse_duration_ms) {
                    if let Some(at) = now.checked_add(ms).filter(|at| future(*at)) {
                        return Some(at);
                    }
                }
            }
        }
    }
    // AGY's reset_time field and some Claude CLI errors carry an ISO time.
    for word in message.split(|c: char| c.is_whitespace() || c == '"' || c == '\'') {
        if let Some(at) = parse_quota_reset_time(word.trim_end_matches([',', '.', ')', ';'])).filter(|at| future(*at)) {
            return Some(at);
        }
    }
    // AGY / Gemini relative duration messages: "Resets in 2h30m.", "quota will reset after 45m", "quotaResetDelay:
    // 1h5m".
    let lower = message.to_ascii_lowercase();
    for marker in ["resets in ", "reset in ", "reset after ", "resets after ", "quotaresetdelay"] {
        if let Some(pos) = lower.find(marker) {
            let tail = &message[pos + marker.len()..];
            if let Some(ms) = parse_duration_ms(tail) {
                if let Some(at) = now.checked_add(ms).filter(|at| future(*at)) {
                    return Some(at);
                }
            }
        }
    }
    // Claude CLI also uses e.g. "resets 4:20am (Asia/Singapore)".
    let start = lower.find("resets")? + "resets".len();
    let tail = message[start..].trim_start();
    let tail = tail.strip_prefix("at ").unwrap_or(tail);
    let (clock, zone) = tail.split_once('(')?;
    let zone: chrono_tz::Tz = zone.split_once(')')?.0.trim().parse().ok()?;
    let today = Utc.timestamp_millis_opt(now).single()?.with_timezone(&zone).date_naive();
    // Weekly limits include a calendar date, e.g. "resets Dec 18, 3pm (Asia/Shanghai)".
    let (date, clock) = clock.trim().rsplit_once(',').unwrap_or(("", clock));
    let date = date.trim();
    let clock = clock.trim().trim_start_matches("at ").to_ascii_lowercase().replace(' ', "");
    // chrono cannot parse a time without minutes, so "4am" becomes "4:00am".
    let clock = match clock.strip_suffix("am").or_else(|| clock.strip_suffix("pm")) {
        Some(hour) if !hour.contains(':') => format!("{hour}:00{}", &clock[hour.len()..]),
        _ => clock,
    };
    let time = ["%I:%M%P", "%H:%M"].iter().find_map(|fmt| NaiveTime::parse_from_str(&clock, fmt).ok())?;
    use chrono::{Datelike, NaiveDate};
    let days = if date.is_empty() {
        [Some(today), today.succ_opt()]
    } else if let Ok(day) = date.parse::<chrono::Weekday>() {
        let delta = (7 + day.num_days_from_monday() - today.weekday().num_days_from_monday()) % 7;
        let first = today.checked_add_days(chrono::Days::new(delta.into()))?;
        [Some(first), first.checked_add_days(chrono::Days::new(7))]
    } else {
        [today.year(), today.year() + 1].map(|year| {
            ["%b %d %Y", "%B %d %Y"]
                .iter()
                .find_map(|fmt| NaiveDate::parse_from_str(&format!("{date} {year}"), fmt).ok())
        })
    };
    days.into_iter().flatten().find_map(|day| {
        zone.from_local_datetime(&day.and_time(time))
            .earliest()
            .map(|at| at.timestamp_millis())
            .filter(|at| future(*at))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_subscription_resets() {
        let t = |s| parse_quota_reset_time(s).unwrap();
        assert_eq!(quota_reset_from_message(r#"HTTP 429 {"error":{"resets_in_seconds":300}}"#, 1000), Some(301_000));
        assert_eq!(
            quota_reset_from_message("rejected: resets 4:20am (Asia/Singapore)", t("2026-11-16T16:00:00Z")),
            Some(t("2026-11-16T20:20:00Z"))
        );
        assert_eq!(
            quota_reset_from_message(
                r#"RESOURCE_EXHAUSTED (reset_time=Some("2026-11-16T20:20:00Z"))"#,
                t("2026-11-16T16:00:00Z")
            ),
            Some(t("2026-11-16T20:20:00Z"))
        );
        assert_eq!(
            quota_reset_from_message("rejected: resets 4am (Asia/Singapore)", t("2026-11-16T16:00:00Z")),
            Some(t("2026-11-16T20:00:00Z"))
        );
        assert_eq!(
            quota_reset_from_message(
                "You've hit your 5-hour limit · resets 5pm (America/New_York)",
                t("2026-11-16T16:00:00Z")
            ),
            Some(t("2026-11-16T22:00:00Z"))
        );
        assert_eq!(quota_reset_from_message("429 resets 4:20am", 0), None);
    }

    #[test]
    fn a_duration_is_the_sum_of_its_parts() {
        const MINUTE: i64 = 60_000;
        for (text, expected) in [
            ("2h30m15s", Some(150 * MINUTE + 15_000)),
            ("1d 2h 15m", Some((26 * 60 + 15) * MINUTE)),
            ("9000s", Some(9_000_000)),
            ("39.5s", Some(39_500)),
            ("1500 ms", Some(1_500)),
            (": \"45m\"}", Some(45 * MINUTE)),
            ("2 Hours and 3 more words", Some(120 * MINUTE)),
            ("0s", None),
            ("-5s", None),
            ("120", None),
            ("1.2.3s", None),
            ("99999999999999999999d", None),
            ("nonsense", None),
            ("", None),
        ] {
            assert_eq!(parse_duration_ms(text), expected, "{text:?}");
        }
    }

    #[test]
    fn a_reached_limit_is_told_from_a_number_that_contains_429() {
        for text in [
            "API Error: 429",
            "HTTP429 Too many requests",
            "RESOURCE_EXHAUSTED (code 429): Resets in 2h30m.",
            "You've hit your 5-hour limit · resets 4:20am (Asia/Singapore)",
            "You've hit your weekly limit · resets Dec 18, 3pm (Asia/Shanghai)",
            "Quota exceeded for quota metric",
        ] {
            assert!(is_rate_limit_text(text), "{text}");
        }
        for text in ["step 1429 failed", "took 0.429 s", "port 42901 is taken", "connection lost", ""] {
            assert!(!is_rate_limit_text(text), "{text}");
        }
    }

    #[test]
    fn parses_agy_google_durations_and_details() {
        let t = |s| parse_quota_reset_time(s).unwrap();

        let body = r#"HTTP 429 {"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"reason":"QUOTA_EXHAUSTED","metadata":{"quotaResetDelay":"2h30m0s"}}]}}"#;
        assert_eq!(quota_reset_from_message(body, 1_000), Some(1_000 + (2 * 3600 + 30 * 60) * 1000));

        let body_ts =
            r#"{"error":{"code":429,"details":[{"metadata":{"quotaResetTimeStamp":"2026-12-20T10:00:00Z"}}]}}"#;
        assert_eq!(quota_reset_from_message(body_ts, t("2026-12-20T08:00:00Z")), Some(t("2026-12-20T10:00:00Z")));

        let body_retry = r#"{"error":{"code":429,"details":[{"retryDelay":"120s"}]}}"#;
        assert_eq!(quota_reset_from_message(body_retry, 5_000), Some(125_000));

        assert_eq!(
            quota_reset_from_message("You have exhausted your capacity. Your quota will reset after 45m.", 10_000),
            Some(10_000 + 45 * 60 * 1000)
        );
        assert_eq!(
            quota_reset_from_message("You've reached your quota limit. Resets in 2h 15m.", 10_000),
            Some(10_000 + (2 * 3600 + 15 * 60) * 1000)
        );
    }
}
