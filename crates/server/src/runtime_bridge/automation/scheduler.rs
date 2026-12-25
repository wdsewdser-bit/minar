//! Claims due slots and starts their runs.

use super::*;

impl RuntimeService {
    /// True when a run is due and there is room for it. Without room the slot is lost, not kept for later.
    pub(super) fn claim_generic_automation(&self, automation: &WorkflowAutomation, now_ms: i64) -> Result<bool> {
        if !automation.enabled {
            return Ok(false);
        }
        let due = self
            .store
            .read_with(|db| Ok(automation.schedule.due_slot(db, claimed_slot(db, &automation.id)?, now_ms)?))?;
        let Some(slot) = due else {
            return Ok(false);
        };
        let (id, limit) = (automation.id.clone(), usize::from(automation.concurrency_limit));
        let pending = self.pending_submissions.clone();
        Ok(self
            .store
            .write_with(move |tx, _| Ok(claim_slot(tx, &id, slot)? && running_count(tx, &pending, &id)? < limit))?)
    }

    /// Keeps the reason why a scheduled run did not start. That of a refused route is kept already, with more detail.
    pub(in crate::runtime_bridge) fn automation_failed(&self, automation_id: &str, error: &Error) {
        if error.message != ROUTE_REFUSED {
            record_failed_start(&self.store, automation_id, error.message);
        }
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
            if let Err(error) = res {
                self.automation_failed(&automation.id, &error);
            }
        }
    }
}
