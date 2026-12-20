//! Parse reset timestamps without exposing raw provider error bodies or guessing a time zone.
use chrono::{DateTime, NaiveTime, TimeZone, Utc};
use serde_json::Value;

/// Unknown quota reset: 5, 10, 20, 40, then at most 60 minutes.
pub fn quota_backoff_ms(attempt: u8) -> i64 {
    (300_000_i64 << attempt.saturating_sub(1).min(4)).min(3_600_000)
}

pub fn parse_quota_reset_time(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value.trim())
        .ok()
        .map(|at| at.timestamp_millis())
}

/// Parse Go/Google duration strings like "2h30m15s", "45m", "9000s", "39.5s", "500ms", "1d 2h 15m".
pub fn parse_duration_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim().trim_matches(|c| matches!(c, '"' | '\'' | '.' | ',' | ';' | ')' | ']'));
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    let mut total_ms: f64 = 0.0;
    let mut matched_any = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let num_start = i;
        let mut seen_dot = false;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || (!seen_dot && bytes[i] == b'.')) {
            if bytes[i] == b'.' {
                seen_dot = true;
            }
            i += 1;
        }
        if i == num_start {
            break;
        }
        let value: f64 = trimmed[num_start..i].parse().ok()?;
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = trimmed[unit_start..i].to_ascii_lowercase();
        let mult_ms: f64 = match unit.as_str() {
            "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => 1.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
            "d" | "day" | "days" => 86_400_000.0,
            _ => return if matched_any { None } else { None },
        };
        total_ms += value * mult_ms;
        matched_any = true;
    }
    if !matched_any || total_ms <= 0.0 || !total_ms.is_finite() || total_ms > (i64::MAX / 2) as f64 {
        return None;
    }
    Some(total_ms.ceil() as i64)
}

fn extract_leading_duration_ms(tail: &str) -> Option<i64> {
    let s = tail.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '=' | '"' | '\''));
    if s.is_empty() {
        return None;
    }
    // Consume contiguous "<number><unit>" tokens (allowing spaces between tokens, stopping at non-unit words).
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut last_valid_end = 0usize;
    while i < bytes.len() {
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= bytes.len() || !bytes[j].is_ascii_digit() {
            break;
        }
        let num_start = j;
        let mut seen_dot = false;
        while j < bytes.len() && (bytes[j].is_ascii_digit() || (!seen_dot && bytes[j] == b'.')) {
            if bytes[j] == b'.' {
                seen_dot = true;
            }
            j += 1;
        }
        if j == num_start {
            break;
        }
        let after_num = j;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        let unit_start = j;
        while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
            j += 1;
        }
        if unit_start == j {
            break;
        }
        let unit = s[unit_start..j].to_ascii_lowercase();
        let valid_unit = matches!(
            unit.as_str(),
            "ms" | "msec" | "msecs" | "millisecond" | "milliseconds"
                | "s" | "sec" | "secs" | "second" | "seconds"
                | "m" | "min" | "mins" | "minute" | "minutes"
                | "h" | "hr" | "hrs" | "hour" | "hours"
                | "d" | "day" | "days"
        );
        if !valid_unit {
            // Undo whitespace if there was a trailing word after a valid unit.
            let _ = after_num;
            break;
        }
        last_valid_end = j;
        i = j;
    }
    if last_valid_end == 0 {
        return None;
    }
    parse_duration_ms(&s[..last_valid_end])
}

pub fn quota_reset_from_message(message: &str, now: i64) -> Option<i64> {
    let future = |at: i64| at > now;
    if let Some(obj) = message.find('{').and_then(|start| {
        serde_json::Deserializer::from_str(&message[start..])
            .into_iter::<Value>()
            .next()?
            .ok()
    }) {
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
                    if let Some(at) = meta["quotaResetTimeStamp"]
                        .as_str()
                        .and_then(parse_quota_reset_time)
                        .filter(|at| future(*at))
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
        if let Some(at) = parse_quota_reset_time(word.trim_end_matches([',', '.', ')', ';']))
            .filter(|at| future(*at))
        {
            return Some(at);
        }
    }
    // AGY / Gemini relative duration messages: "Resets in 2h30m.", "quota will reset after 45m", "quotaResetDelay: 1h5m".
    let lower = message.to_ascii_lowercase();
    for marker in ["resets in ", "reset in ", "reset after ", "resets after ", "quotaresetdelay"] {
        if let Some(pos) = lower.find(marker) {
            let tail = &message[pos + marker.len()..];
            if let Some(ms) = extract_leading_duration_ms(tail) {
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
    let clock = match clock
        .strip_suffix("am")
        .or_else(|| clock.strip_suffix("pm"))
    {
        Some(hour) if !hour.contains(':') => format!("{hour}:00{}", &clock[hour.len()..]),
        _ => clock,
    };
    let time = ["%I:%M%P", "%H:%M"]
        .iter()
        .find_map(|fmt| NaiveTime::parse_from_str(&clock, fmt).ok())?;
    use chrono::{Datelike, NaiveDate};
    let days = if date.is_empty() {
        [Some(today), today.succ_opt()]
    } else if let Ok(day) = date.parse::<chrono::Weekday>() {
        let delta = (7 + day.num_days_from_monday() - today.weekday().num_days_from_monday()) % 7;
        let first = today.checked_add_days(chrono::Days::new(delta.into()))?;
        [Some(first), first.checked_add_days(chrono::Days::new(7))]
    } else {
        [today.year(), today.year() + 1].map(|year| {
            ["%b %d %Y", "%B %d %Y"].iter().find_map(|fmt| {
                NaiveDate::parse_from_str(&format!("{date} {year}"), fmt).ok()
            })
        })
    };
    days
        .into_iter()
        .flatten()
        .find_map(|day| {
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
        assert_eq!(
            quota_reset_from_message(r#"HTTP 429 {"error":{"resets_in_seconds":300}}"#, 1000),
            Some(301_000)
        );
        assert_eq!(
            quota_reset_from_message(
                "rejected: resets 4:20am (Asia/Singapore)",
                t("2026-11-16T16:00:00Z")
            ),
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
            quota_reset_from_message(
                "rejected: resets 4am (Asia/Singapore)",
                t("2026-11-16T16:00:00Z")
            ),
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
    fn parses_agy_google_durations_and_details() {
        let t = |s| parse_quota_reset_time(s).unwrap();
        assert_eq!(parse_duration_ms("2h30m15s"), Some((2 * 3600 + 30 * 60 + 15) * 1000));
        assert_eq!(parse_duration_ms("9000s"), Some(9_000_000));
        assert_eq!(parse_duration_ms("39.5s"), Some(39_500));
        assert_eq!(parse_duration_ms("2h 15m"), Some((2 * 3600 + 15 * 60) * 1000));
        assert_eq!(parse_duration_ms("0s"), None);
        assert_eq!(parse_duration_ms("nonsense"), None);

        let body = r#"HTTP 429 {"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"reason":"QUOTA_EXHAUSTED","metadata":{"quotaResetDelay":"2h30m0s"}}]}}"#;
        assert_eq!(quota_reset_from_message(body, 1_000), Some(1_000 + (2 * 3600 + 30 * 60) * 1000));

        let body_ts = r#"{"error":{"code":429,"details":[{"metadata":{"quotaResetTimeStamp":"2026-12-20T10:00:00Z"}}]}}"#;
        assert_eq!(
            quota_reset_from_message(body_ts, t("2026-12-20T08:00:00Z")),
            Some(t("2026-12-20T10:00:00Z"))
        );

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
