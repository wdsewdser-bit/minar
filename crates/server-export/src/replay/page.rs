//! What a subscriber gets next.

use super::rows::{gseq, PageQuery};
use super::*;

/// The events of a page in the form for the client, and their size as a JSON array.
#[derive(Default)]
pub(super) struct Page {
    pub events: Vec<Value>,
    bytes: usize,
}

/// The messages of one poll and their size.
///
/// The size is added up from what is known about the parts. Writing a page out only to measure it costs as much as
/// sending it.
#[derive(Default)]
struct Batch {
    messages: Vec<Value>,
    bytes: usize,
}

impl Batch {
    fn size(method: &str, params: usize) -> usize {
        r#"{"jsonrpc":"2.0","method":"","params":}"#.len() + method.len() + params
    }

    fn push(&mut self, method: &str, params: Value, bytes: usize) {
        self.bytes += Self::size(method, bytes);
        self.messages.push(json!({"jsonrpc":"2.0","method":method,"params":params}));
    }

    fn push_events(&mut self, page: Page) {
        // The brackets and commas of the array are not sent.
        self.bytes += page.bytes.saturating_sub(2 + page.events.len());
        for event in page.events {
            self.push("event", event, 0);
        }
    }
}

impl Dispatcher {
    /// The next events of a subscriber, up to the cut.
    pub(super) fn page(&self, sub: &mut Subscription, pending: &mut Pending, row_limit: usize) -> Result<Page> {
        let mut streams: Vec<&str> = sub.sessions.iter().map(String::as_str).collect();
        if sub.global {
            streams.push("global");
        }
        if pending.events_done || streams.is_empty() {
            pending.events_done = true;
            pending.after = pending.cut;
            return Ok(Page::default());
        }
        let baseline = pending.mode == Mode::Baseline;
        let query = PageQuery {
            streams: serde_json::to_string(&streams)?,
            after: pending.after,
            cut: pending.cut,
            manage: sub.manage,
            window: pending.window.map_or(0, |(_, gseq)| gseq),
            older_history: sub.timeline_v1 && pending.exact_page,
            timeline: sub.timeline_v1,
            compact: sub.baseline_parts.is_some(),
            child_view: sub.child_view,
            merge: baseline,
            exact: pending.exact_page || !baseline,
            row_limit,
        };
        let rows = self.store.read_with(|c| query.read(c))?;
        if (!baseline || pending.continued_baseline) && pending.after < rows.floor.saturating_sub(1) {
            return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
        }
        sub.metrics.rows_read += rows.read;
        sub.metrics.rows_requested += rows.requested;
        sub.metrics.decoded_bytes += rows.decoded;
        if rows.oversized {
            return Err(budget());
        }
        let found = rows.events.len();
        let page = self.project_page(sub, rows.events)?;
        sub.metrics.peak_page_bytes = sub.metrics.peak_page_bytes.max(page.bytes);
        let complete = page.events.len() == found;
        pending.events_done = complete && rows.done;
        pending.after = if pending.events_done {
            pending.cut
        } else if complete {
            rows.last
        } else {
            page.events.last().and_then(gseq).ok_or_else(Error::internal)?
        };
        Ok(page)
    }

    /// The events in the form for the client, as many as fit into a page.
    fn project_page(&self, sub: &mut Subscription, stored: Vec<Value>) -> Result<Page> {
        let renamed = message_projection::renamed_messages(&self.store, &stored)?;
        let mut page = Page { events: Vec::with_capacity(stored.len()), bytes: 2 };
        for mut event in stored {
            self.project_event_with(&mut event, &renamed, &mut sub.note_seqs)?;
            let size = bound_message(&mut event)? + 1;
            if size > PAGE_BYTES - 1024 {
                return Err(budget());
            }
            // The first event always goes in. An empty page would leave the subscriber at the same place for ever.
            if !page.events.is_empty() && page.bytes + size > PAGE_BYTES - 1024 {
                break;
            }
            page.bytes += size;
            page.events.push(event);
        }
        Ok(page)
    }

    pub(super) fn advance(&self, sub: &mut Subscription) -> Result<Vec<Value>> {
        let Some(mut pending) = sub.pending.take() else {
            return Ok(Vec::new());
        };
        let page = self.page(sub, &mut pending, PAGE_ROWS)?;
        let mut batch = Batch::default();
        if pending.mode == Mode::Baseline {
            self.push_baseline(sub, &mut pending, page, &mut batch)?;
        } else {
            batch.push_events(page);
            if pending.events_done {
                push_live(sub, &mut pending, &mut batch)?;
            }
        }
        if pending.events_done && pending.live.is_empty() {
            self.finish(sub, &pending, &mut batch);
        } else {
            sub.pending = Some(pending);
        }
        debug_assert!(batch.messages.iter().map(|m| m.to_string().len()).sum::<usize>() <= batch.bytes);
        if batch.bytes > BATCH_BYTES {
            return Err(budget());
        }
        sub.metrics.peak_batch_bytes = sub.metrics.peak_batch_bytes.max(batch.bytes);
        Ok(batch.messages)
    }

    /// One chunk of a baseline: events, and after the last of them the answers that are still being written.
    fn push_baseline(
        &self,
        sub: &mut Subscription,
        pending: &mut Pending,
        page: Page,
        batch: &mut Batch,
    ) -> Result<()> {
        let Page { mut events, bytes } = page;
        if let Some(parts) = sub.baseline_parts.as_mut() {
            parts.compact(&mut events);
        }
        // A client that goes on from a checkpoint gets the live blocks anew, so they wait for a chunk without one.
        let checkpoint = sub.baseline_resumable && !events.is_empty();
        let mut size = bytes + 2;
        let mut live = Vec::new();
        if pending.events_done && !checkpoint {
            while pending.live.front().is_some_and(|frame| size + frame.encoded < PAGE_BYTES - 1024) {
                let frame = pending.live.pop_front().expect("live front");
                size += frame.encoded + 1;
                live.push(serde_json::to_value(&frame.block)?);
                sub.remember_live(frame);
            }
        }
        let complete = pending.events_done && pending.live.is_empty();
        if events.is_empty() && live.is_empty() && !pending.empty_baseline && !complete {
            return Ok(());
        }
        let mut chunk = json!({
            "subscription_key": sub.key, "cut_gseq": pending.cut.to_string(), "chunk_index": pending.part.to_string(),
            "complete": complete, "timeline": null, "live_blocks": null,
        });
        if let Some((seq, _)) = pending.window {
            chunk["history_before_seq"] = json!(seq.to_string());
        }
        if checkpoint {
            chunk["baseline_checkpoint"] = json!(self.checkpoint(&sub.key, pending)?);
        }
        size += chunk.to_string().len();
        chunk["timeline"] = Value::Array(events);
        chunk["live_blocks"] = Value::Array(live);
        batch.push("subscription.snapshot", chunk, size);
        pending.part += 1;
        pending.empty_baseline = false;
        Ok(())
    }

    /// Everything up to the cut is sent.
    fn finish(&self, sub: &mut Subscription, pending: &Pending, batch: &mut Batch) {
        {
            let state = self.state.lock().expect("dispatcher");
            sub.live_bases.retain(|id, _| state.live.contains_key(id));
        }
        let method = match pending.mode {
            Mode::Baseline | Mode::Resume => Some("subscription.synced"),
            Mode::Tail => (pending.cut != sub.through).then_some("subscription.watermark"),
        };
        if let Some(method) = method {
            let params = json!({"subscription_key":sub.key,"gseq":pending.cut.to_string(),"log_epoch":self.log_epoch});
            let bytes = params.to_string().len();
            batch.push(method, params, bytes);
        }
        sub.through = pending.cut;
        sub.baseline_parts = None;
        sub.note_seqs = None;
    }

    pub fn poll(&self, sub: &mut Subscription) -> Result<Vec<Value>> {
        if sub.pending.is_none() {
            let (cut, floor) = self.cut(false)?;
            if sub.through < floor.saturating_sub(1) {
                return Err(Error::rpc(-32012, "CURSOR_EXPIRED"));
            }
            if cut < sub.through {
                return Err(Error::rpc(-32011, "RESET_REQUIRED"));
            }
            let live = Self::freeze_live(&self.state.lock().expect("dispatcher"), sub, true)?;
            sub.pending = Some(Pending { live, ..Pending::new(Mode::Tail, sub.through, cut) });
        }
        self.advance(sub)
    }
}

/// The answers that are still being written, as whole blocks or as what was added to them.
fn push_live(sub: &mut Subscription, pending: &mut Pending, batch: &mut Batch) -> Result<()> {
    while let Some(frame) = pending.live.front() {
        let known = sub.live_bases.get(&frame.message_id).filter(|_| sub.live_deltas && pending.mode == Mode::Tail);
        let (method, params, bytes) = match known.and_then(|base| frame.delta(base)) {
            Some(delta) => {
                let bytes = serde_json::to_vec(&delta)?.len();
                ("stream.delta", serde_json::to_value(delta)?, bytes)
            }
            None => ("stream.snapshot", serde_json::to_value(&frame.block)?, frame.encoded),
        };
        if batch.bytes + Batch::size(method, bytes) > BATCH_BYTES - 1024 {
            break;
        }
        batch.push(method, params, bytes);
        let frame = pending.live.pop_front().expect("live front");
        sub.remember_live(frame);
    }
    Ok(())
}
