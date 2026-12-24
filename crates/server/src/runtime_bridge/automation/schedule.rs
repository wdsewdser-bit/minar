//! When an automation runs: cron expressions, the next run and what counts as due.

use super::*;

/// Five-field cron expression: `minute hour day-of-month month day-of-week`.
#[derive(Clone, Debug)]
pub(super) struct CronExpr {
    pub(super) minutes: [bool; 60],
    pub(super) hours: [bool; 24],
    pub(super) dom: [bool; 32],
    pub(super) months: [bool; 13],
    pub(super) dow: [bool; 7],
}

fn parse_cron_field(field: &str, min: usize, max: usize, len: usize) -> std::result::Result<Vec<bool>, ()> {
    let mut set = vec![false; len];
    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(());
        }
        let (range_part, step) = match part.split_once('/') {
            Some((lhs, rhs)) => {
                let s: usize = rhs.parse().map_err(|_| ())?;
                if s == 0 {
                    return Err(());
                }
                (lhs, s)
            }
            None => (part, 1),
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let a: usize = a.parse().map_err(|_| ())?;
            let b: usize = b.parse().map_err(|_| ())?;
            if a < min || b > max || a > b {
                return Err(());
            }
            (a, b)
        } else {
            let v: usize = range_part.parse().map_err(|_| ())?;
            if v < min || v > max {
                return Err(());
            }
            (v, if part.contains('/') { max } else { v })
        };
        let mut cur = start;
        while cur <= end {
            set[cur % len] = true;
            cur += step;
        }
    }
    if set.iter().any(|&v| v) {
        Ok(set)
    } else {
        Err(())
    }
}

pub(super) fn parse_cron(expr: &str) -> std::result::Result<CronExpr, ()> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() != 5 {
        return Err(());
    }
    let m = parse_cron_field(parts[0], 0, 59, 60)?;
    let h = parse_cron_field(parts[1], 0, 23, 24)?;
    let d = parse_cron_field(parts[2], 1, 31, 32)?;
    let mo = parse_cron_field(parts[3], 1, 12, 13)?;
    // Support 0-7 where 7 aliases Sunday (0).
    let raw_dow = parse_cron_field(parts[4], 0, 7, 8)?;
    let mut dow = [false; 7];
    for i in 0..7 {
        dow[i] = raw_dow[i];
    }
    if raw_dow[7] {
        dow[0] = true;
    }
    let mut minutes = [false; 60];
    minutes.copy_from_slice(&m);
    let mut hours = [false; 24];
    hours.copy_from_slice(&h);
    let mut dom = [false; 32];
    dom.copy_from_slice(&d);
    let mut months = [false; 13];
    months.copy_from_slice(&mo);
    Ok(CronExpr { minutes, hours, dom, months, dow })
}

/// Compute local time fields `(minute, hour, dom, month, dow)` via SQLite's localtime conversion.
pub(super) fn local_fields(store: &Store, epoch_secs: i64) -> Result<(usize, usize, usize, usize, usize)> {
    let s: String = store.read_with(move |db| {
        Ok(db
            .query_row("SELECT strftime('%M %H %d %m %w', ?1, 'unixepoch', 'localtime')", [epoch_secs], |r| r.get(0))?)
    })?;
    let mut parts = s.split_whitespace().filter_map(|p| p.parse::<usize>().ok());
    Ok((
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(1),
        parts.next().unwrap_or(1),
        parts.next().unwrap_or(0),
    ))
}

/// Compute the next scheduled timestamp in unix ms after `now_ms` (or `None` for Manual).
pub(crate) fn next_run_ms(store: &Store, schedule: &ScheduleSpec, now_ms: i64) -> Result<Option<i64>> {
    match schedule {
        ScheduleSpec::Manual => Ok(None),
        ScheduleSpec::Hourly => Ok(Some(auto_makefun::next_hour_ms(store, now_ms)?)),
        ScheduleSpec::Interval { minutes } => {
            let period = i64::from(*minutes) * MINUTE_MS;
            let next = ((now_ms / period) + 1) * period;
            Ok(Some(next))
        }
        ScheduleSpec::Cron { expr } => {
            let Ok(cron) = parse_cron(expr) else {
                return Ok(None);
            };
            // Search minute-by-minute up to 8 days ahead (fast, bounded, DST-aware).
            let start_min = (now_ms / MINUTE_MS) + 1;
            let mut probe = start_min;
            let limit = start_min + 8 * 24 * 60;
            // Read local offset once per hour boundary or query SQLite for exact local fields.
            let base_fields = local_fields(store, start_min * 60)?;
            let mut cur_min = base_fields.0;
            let mut cur_hour = base_fields.1;
            let mut cur_dom = base_fields.2;
            let mut cur_month = base_fields.3;
            let mut cur_dow = base_fields.4;
            while probe < limit {
                if cron.minutes[cur_min]
                    && cron.hours[cur_hour]
                    && cron.dom[cur_dom]
                    && cron.months[cur_month]
                    && cron.dow[cur_dow]
                {
                    return Ok(Some(probe * MINUTE_MS));
                }
                probe += 1;
                cur_min += 1;
                if cur_min >= 60 {
                    // Refresh exact calendar fields on hour wrap (handles month lengths & DST).
                    let f = local_fields(store, probe * 60)?;
                    (cur_min, cur_hour, cur_dom, cur_month, cur_dow) = f;
                }
            }
            Ok(None)
        }
    }
}

/// Fixed `due()` predicate: honors the entire current hourly slot (`[target, target + 1h)`)
/// so event-loop stalls past 5 seconds never silently skip a due run, while stale targets from
/// hours ago (e.g. after machine sleep/hibernation) do not trigger spurious catch-up runs.
/// Duplicate triggers within the slot are prevented durably by per-automation slot claims in `meta`.
pub(crate) fn is_due(now_ms: i64, target_ms: i64) -> bool {
    (0..HOUR_MS).contains(&(now_ms - target_ms))
}
