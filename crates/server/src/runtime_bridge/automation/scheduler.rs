//! Claims due slots and starts their runs.

use super::*;

impl RuntimeService {
    /// Latest matching minute since the last claim, so a stalled tick or a short restart still runs it.
    /// Same bound as `is_due`: a slot more than an hour old is stale and stays skipped.
    fn last_due_cron(&self, cron: &CronExpr, slot_key: &str, now_ms: i64) -> Result<Option<i64>> {
        let last_claim: Option<i64> = self.store.read_with(|db| {
            Ok(db.query_row("SELECT CAST(value_json AS INTEGER) FROM meta WHERE key=?1", [slot_key], |r| r.get(0)).ok())
        })?;
        let mut slot = now_ms / MINUTE_MS * MINUTE_MS;
        // Without a recorded claim only the current minute counts.
        let after = last_claim.unwrap_or(slot - 1);
        while slot > after && is_due(now_ms, slot) {
            let (m, h, dom, mo, dow) = local_fields(&self.store, slot / 1000)?;
            if cron.minutes[m] && cron.hours[h] && cron.dom[dom] && cron.months[mo] && cron.dow[dow] {
                return Ok(Some(slot));
            }
            slot -= MINUTE_MS;
        }
        Ok(None)
    }

    pub(super) fn claim_generic_automation(&self, automation: &WorkflowAutomation, now_ms: i64) -> Result<bool> {
        if !automation.enabled || matches!(automation.schedule, ScheduleSpec::Manual) {
            return Ok(false);
        }
        let slot_key = format!("automation:slot:{}", automation.id);
        let slot = match &automation.schedule {
            ScheduleSpec::Hourly => auto_makefun::next_hour_ms(&self.store, now_ms)? - HOUR_MS,
            ScheduleSpec::Interval { minutes } => {
                let period = i64::from(*minutes) * MINUTE_MS;
                (now_ms / period) * period
            }
            ScheduleSpec::Cron { expr } => {
                let Ok(cron) = parse_cron(expr) else {
                    return Ok(false);
                };
                let Some(due) = self.last_due_cron(&cron, &slot_key, now_ms)? else {
                    return Ok(false);
                };
                due
            }
            ScheduleSpec::Manual => return Ok(false),
        };
        let auto_clone = automation.clone();
        let pending = self.pending_submissions.clone();
        Ok(self.store.write_with(move |tx, _| {
            let prev: Option<i64> = tx
                .query_row("SELECT CAST(value_json AS INTEGER) FROM meta WHERE key=?1", [&slot_key], |r| r.get(0))
                .ok();
            if prev.is_some_and(|p| p >= slot) {
                return Ok(false);
            }
            tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES(?1,?2)", (&slot_key, slot.to_string()))?;
            Ok(automation_running_count(tx, &pending, &auto_clone)? < usize::from(auto_clone.concurrency_limit))
        })?)
    }

    /// Tick all scheduled automations (skipping `auto-makefun` only when on its legacy `Hourly` schedule).
    pub(in crate::runtime_bridge) async fn tick_generic_automations(&self, now_ms: i64) {
        let Ok(list) = load_automations(&self.store) else {
            return;
        };
        for automation in list {
            if !automation.enabled
                || (automation.id == AUTO_MAKEFUN_ID && matches!(automation.schedule, ScheduleSpec::Hourly))
            {
                continue;
            }
            let res = async {
                if self.claim_generic_automation(&automation, now_ms)? {
                    let device = self.automation_device(&automation)?;
                    self.launch_automation(&device, &automation, None).await?;
                }
                Ok::<_, Error>(())
            }
            .await;
            if let Err(err) = res {
                record_automation_error(&self.store, &automation.id, err.message);
            }
        }
    }
}
