//! How long the headers of a refusal ask to wait.

use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds in `retry-after-ms` or `retry-after` (seconds, also with a fraction, or an HTTP date).
/// Parse `retry-after-ms` or `retry-after` (numeric seconds or IMF-fixdate HTTP date) into milliseconds.
pub fn parse_retry_after_ms(
    retry_after: Option<&str>,
    retry_after_ms_header: Option<&str>,
    now: SystemTime,
) -> Option<u64> {
    if let Some(raw_ms) = retry_after_ms_header.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(ms) = raw_ms.parse::<f64>() {
            if ms.is_finite() && ms >= 0.0 {
                return Some(ms.ceil() as u64);
            }
        }
    }

    let raw = retry_after.map(str::trim).filter(|s| !s.is_empty())?;
    if let Ok(secs) = raw.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some((secs * 1000.0).ceil() as u64);
        }
    }

    if let Some(target_unix_secs) = parse_imf_fixdate_unix_secs(raw) {
        let now_secs = now.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let delta = (target_unix_secs - now_secs).max(0) as u64;
        return Some(delta.saturating_mul(1000));
    }

    None
}

fn parse_imf_fixdate_unix_secs(raw: &str) -> Option<i64> {
    let (_, rest) = raw.split_once(',')?;
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 5 || !parts[4].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month: i64 = match parts[1] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let hms: Vec<&str> = parts[3].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: i64 = hms[0].parse().ok()?;
    let min: i64 = hms[1].parse().ok()?;
    let sec: i64 = hms[2].parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3_600 + min * 60 + sec)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
