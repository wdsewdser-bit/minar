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

pub fn quota_reset_from_message(message: &str, now: i64) -> Option<i64> {
    let future = |at: i64| at > now;
    if let Some(obj) = message.find('{').and_then(|start| {
        serde_json::Deserializer::from_str(&message[start..])
            .into_iter::<Value>()
            .next()?
            .ok()
    }) {
        let fields = obj.get("error").unwrap_or(&obj);
        let absolute = ["resets_at", "reset_at", "resetsAt"]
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
    }
    // AGY's reset_time field and some Claude CLI errors carry an ISO time.
    for word in message.split(|c: char| c.is_whitespace() || c == '"' || c == '\'') {
        if let Some(at) = parse_quota_reset_time(word.trim_end_matches([',', '.', ')', ';']))
            .filter(|at| future(*at))
        {
            return Some(at);
        }
    }
    // Claude CLI also uses e.g. "resets 4:20am (Asia/Singapore)".
    let lower = message.to_ascii_lowercase();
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
}
