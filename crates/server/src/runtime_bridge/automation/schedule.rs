//! When an automation runs: cron expressions, the next run and what counts as due.

use super::*;

/// Five-field cron expression: `minute hour day-of-month month day-of-week`.
#[derive(Clone, Debug)]
pub(super) struct CronExpr {
    pub(super) minutes: [bool; 60],
    pub(super) hours: [bool; 24],
    dom: [bool; 32],
    months: [bool; 13],
    pub(super) dow: [bool; 7],
    /// Both day fields name certain days. As in every cron, a day then has to be in only one of them.
    either_day: bool,
}

/// The values of one field, by number. `N` is one more than the largest number of the field.
fn parse_cron_field<const N: usize>(field: &str, min: usize) -> std::result::Result<[bool; N], ()> {
    let max = N - 1;
    let number = |text: &str| text.parse().ok().filter(|n| (min..=max).contains(n)).ok_or(());
    let mut set = [false; N];
    for part in field.split(',') {
        let (range, step) = part.split_once('/').map_or((part, None), |(range, step)| (range, Some(step)));
        let (first, last) = match range.split_once('-') {
            _ if range == "*" => (min, max),
            Some((first, last)) => (number(first)?, number(last)?),
            None => {
                let first = number(range)?;
                // With a step it runs on to the end of the field.
                (first, if step.is_some() { max } else { first })
            }
        };
        let step: usize = step.map_or(Ok(1), str::parse).map_err(|_| ())?;
        if step == 0 || first > last {
            return Err(());
        }
        (first..=last).step_by(step).for_each(|n| set[n] = true);
    }
    Ok(set)
}

pub(super) fn parse_cron(expr: &str) -> std::result::Result<CronExpr, ()> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    let [minute, hour, dom, month, dow] = parts[..] else {
        return Err(());
    };
    // Both 0 and 7 are Sunday.
    let [sunday, days @ .., also_sunday] = parse_cron_field::<8>(dow, 0)?;
    let mut week = [sunday || also_sunday; 7];
    week[1..].copy_from_slice(&days);
    Ok(CronExpr {
        minutes: parse_cron_field(minute, 0)?,
        hours: parse_cron_field(hour, 0)?,
        dom: parse_cron_field(dom, 1)?,
        months: parse_cron_field(month, 1)?,
        dow: week,
        either_day: !dom.starts_with('*') && !dow.starts_with('*'),
    })
}

/// One minute on the calendar and the clock of this machine.
#[derive(Debug)]
pub(super) struct LocalMinute {
    pub(super) minute: usize,
    pub(super) hour: usize,
    dom: usize,
    month: usize,
    dow: usize,
}

/// Reads local time through SQLite, which knows the time zone of the machine.
struct LocalClock<'c>(rusqlite::Statement<'c>);

impl<'c> LocalClock<'c> {
    fn new(db: &'c rusqlite::Connection) -> rusqlite::Result<Self> {
        let field = |format| format!("CAST(strftime('{format}', ?1 * 60, 'unixepoch', 'localtime') AS INTEGER)");
        Ok(Self(db.prepare(&format!("SELECT {}", ["%M", "%H", "%d", "%m", "%w"].map(field).join(", ")))?))
    }

    /// `minute` counts from the Unix epoch.
    fn at(&mut self, minute: i64) -> rusqlite::Result<LocalMinute> {
        self.0.query_row([minute], |row| {
            Ok(LocalMinute {
                minute: row.get(0)?,
                hour: row.get(1)?,
                dom: row.get(2)?,
                month: row.get(3)?,
                dow: row.get(4)?,
            })
        })
    }
}

impl CronExpr {
    fn matches_day(&self, at: &LocalMinute) -> bool {
        let (dom, dow) = (self.dom[at.dom], self.dow[at.dow]);
        self.months[at.month] && if self.either_day { dom || dow } else { dom && dow }
    }

    /// The first minute after `after` that the expression names. Minutes count from the Unix epoch.
    pub(super) fn next(&self, db: &rusqlite::Connection, after: i64) -> rusqlite::Result<Option<i64>> {
        let mut clock = LocalClock::new(db)?;
        let mut at = after + 1;
        // Long enough for 29 February. A date that never comes has no next run.
        let end = at + 4 * 366 * 24 * 60;
        while at < end {
            let now = clock.at(at)?;
            let to_next_hour = 60 - now.minute;
            let skip = if !self.matches_day(&now) {
                // One hour less than to midnight, because a day has only 23 hours when the clock is put forward.
                ((23 - now.hour) * 60).saturating_sub(now.minute).max(to_next_hour)
            } else if !self.hours[now.hour] {
                to_next_hour
            } else {
                match self.minutes[now.minute..].iter().position(|named| *named) {
                    Some(wait) => return Ok(Some(at + wait as i64)),
                    None => to_next_hour,
                }
            };
            at += skip as i64;
        }
        Ok(None)
    }

    /// The last minute in `(after, now]` that the expression names, unless it is no longer due.
    pub(super) fn last_due(&self, db: &rusqlite::Connection, after: i64, now: i64) -> rusqlite::Result<Option<i64>> {
        let mut clock = LocalClock::new(db)?;
        let due = |at: &i64| *at > after && is_due(now * MINUTE_MS, at * MINUTE_MS);
        for at in (0..).map(|back| now - back).take_while(due) {
            let then = clock.at(at)?;
            if self.minutes[then.minute] && self.hours[then.hour] && self.matches_day(&then) {
                return Ok(Some(at));
            }
        }
        Ok(None)
    }
}

impl ScheduleSpec {
    /// The next run after `now_ms`. A manual automation has none.
    pub(super) fn next_run(&self, db: &rusqlite::Connection, now_ms: i64) -> rusqlite::Result<Option<i64>> {
        match self {
            Self::Manual => Ok(None),
            Self::Hourly => next_hour_ms(db, now_ms).map(Some),
            Self::Interval { minutes } => interval(db, *minutes, now_ms).map(|(_, end)| Some(end)),
            Self::Cron { expr } => match parse_cron(expr) {
                Ok(cron) => Ok(cron.next(db, now_ms / MINUTE_MS)?.map(|minute| minute * MINUTE_MS)),
                Err(()) => Ok(None),
            },
        }
    }

    /// The start of the slot around `now_ms`. When it is claimed, `next_run` is the next one to run.
    pub(super) fn current_slot(&self, db: &rusqlite::Connection, now_ms: i64) -> rusqlite::Result<Option<i64>> {
        match self {
            Self::Manual => Ok(None),
            Self::Hourly => Ok(Some(next_hour_ms(db, now_ms)? - HOUR_MS)),
            Self::Interval { minutes } => interval(db, *minutes, now_ms).map(|(start, _)| Some(start)),
            Self::Cron { .. } => Ok(Some(now_ms / MINUTE_MS * MINUTE_MS)),
        }
    }

    /// The slot to run at `now_ms`, if one is due since the `claimed` one. A late tick still finds it.
    pub(super) fn due_slot(
        &self,
        db: &rusqlite::Connection,
        claimed: Option<i64>,
        now_ms: i64,
    ) -> rusqlite::Result<Option<i64>> {
        let Self::Cron { expr } = self else {
            let slot = self.current_slot(db, now_ms)?;
            return Ok(slot.filter(|slot| claimed.is_none_or(|claimed| claimed < *slot)));
        };
        let Ok(cron) = parse_cron(expr) else {
            return Ok(None);
        };
        let now = now_ms / MINUTE_MS;
        // Without a recorded claim only the current minute counts.
        let after = claimed.map_or(now - 1, |ms| ms.div_euclid(MINUTE_MS));
        Ok(cron.last_due(db, after, now)?.map(|minute| minute * MINUTE_MS))
    }
}

const DAY_MINUTES: i64 = 24 * 60;

/// Start and end of the interval around `now_ms`. Whole days begin at midnight on the local clock, all others count from
/// the Unix epoch.
fn interval(db: &rusqlite::Connection, minutes: u32, now_ms: i64) -> rusqlite::Result<(i64, i64)> {
    let minutes = i64::from(minutes);
    if minutes % DAY_MINUTES != 0 {
        let length = minutes * MINUTE_MS;
        let start = now_ms / length * length;
        return Ok((start, start + length));
    }
    let days = minutes / DAY_MINUTES;
    let today = "SELECT unixepoch(?1, 'unixepoch', 'localtime', 'start of day') / 86400";
    let today: i64 = db.query_row(today, [now_ms / 1000], |r| r.get(0))?;
    let first = today / days * days;
    let midnight = |day: i64| -> rusqlite::Result<i64> {
        let sql = "SELECT unixepoch(date(?1 * 86400, 'unixepoch'), 'utc') * 1000";
        db.query_row(sql, [day], |r| r.get(0))
    };
    Ok((midnight(first)?, midnight(first + days)?))
}

/// The next full hour on the local clock, which some time zones shift by less than an hour.
pub(in crate::runtime_bridge) fn next_hour_ms(db: &rusqlite::Connection, now_ms: i64) -> rusqlite::Result<i64> {
    let local: i64 = db.query_row("SELECT unixepoch(?1,'unixepoch','localtime')", [now_ms / 1000], |r| r.get(0))?;
    Ok(now_ms + HOUR_MS - (local * 1000 + now_ms % 1000).rem_euclid(HOUR_MS))
}

/// Fixed `due()` predicate: honors the entire current hourly slot (`[target, target + 1h)`)
/// so event-loop stalls past 5 seconds never silently skip a due run, while stale targets from
/// hours ago (e.g. after machine sleep/hibernation) do not trigger spurious catch-up runs.
/// Duplicate triggers within the slot are prevented durably by per-automation slot claims in `meta`.
pub(crate) fn is_due(now_ms: i64, target_ms: i64) -> bool {
    (0..HOUR_MS).contains(&(now_ms - target_ms))
}
