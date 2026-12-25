//! Pages of the past of one session.

use super::*;

/// Which events of a session [`Dispatcher::history_page`] reads, and in which form.
#[derive(Clone, Copy, Default)]
pub struct HistoryRequest<'a> {
    pub session: &'a str,
    /// Session numbers, both exclusive.
    pub after: u64,
    pub before: Option<u64>,
    pub limit: usize,
    pub timeline_v1: bool,
    /// Start at the last turns before `before` instead of at `after`.
    pub recent: bool,
    /// The view of a subagent's session: event types it does not draw are left out, tool output is read on demand.
    pub child_view: bool,
}

impl Dispatcher {
    /// A read-only timeline page with the same byte budget and projections as baseline replay.
    pub fn history_page(&self, request: HistoryRequest<'_>) -> Result<Value> {
        let HistoryRequest { session, after, before, limit, timeline_v1, recent, child_view } = request;
        let (through, after, cut, earlier) = self
            .store
            .read_with(|c| {
                let snapshot = c.unchecked_transaction()?;
                let Some(through) = harness_store::queries::get_stream_last_seq(&snapshot, session)? else {
                    return Ok(None);
                };
                let cut =
                    part_packing::gseq_at_seq(&snapshot, session, before.map_or(through, |n| n.saturating_sub(1)))?;
                let window = if recent {
                    part_packing::recent_window(&snapshot, session, cut, false, RECENT_TURNS)?
                } else {
                    None
                };
                let after = window.map_or(after, |(seq, _)| seq - 1);
                Ok(Some((
                    through,
                    part_packing::gseq_at_seq(&snapshot, session, after)?,
                    cut,
                    window.map(|(seq, _)| seq),
                )))
            })?
            .ok_or_else(Error::not_found)?;
        let mut sub = Subscription {
            sessions: BTreeSet::from([session.to_owned()]),
            global: false,
            manage: true,
            key: String::new(),
            through: after,
            live_deltas: false,
            timeline_v1,
            baseline_resumable: false,
            child_view,
            baseline_parts: None,
            live_bases: BTreeMap::new(),
            pending: None,
            note_seqs: None,
            metrics: ReplayMetrics::default(),
        };
        let mut page = Pending {
            cut,
            after,
            mode: Mode::Baseline,
            exact_page: true,
            window: None,
            events_done: after >= cut,
            live: VecDeque::new(),
            part: 0,
            empty_baseline: false,
            continued_baseline: false,
        };
        let events = self.page(&mut sub, &mut page, limit.min(HISTORY_PAGE_ROWS))?;
        let next = if page.events_done { None } else { events.last().and_then(|e| e.get("seq")) };
        let mut result = json!({"events": events, "through_seq": through.to_string(), "next_cursor": next});
        if recent {
            result["history_before_seq"] = json!(earlier.map(|seq| seq.to_string()));
        }
        Ok(result)
    }
}
