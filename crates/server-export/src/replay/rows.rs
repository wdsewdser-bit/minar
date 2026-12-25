//! The stored events of one page.

use super::*;
use harness_store::part_packing::{coalesce_part, slice_event, EventBounds};
use rusqlite::{named_params, Connection};

type StoreResult<T> = std::result::Result<T, StoreError>;

/// A baseline joins the parts of a message, so it may scan this many rows for each one that it sends.
const PART_SCAN_FACTOR: usize = 64;
/// The most rows that a page scans, which also bounds the sorter of the statement.
const MAX_SCAN_ROWS: usize = 8192;
/// Tool output beyond this size is left out. The client reads it when the user opens the tool call.
const TOOL_INLINE_BYTES: usize = 8 * 1024;
/// The size of the stored events in a page. The projection and the envelope may add the rest.
const STORED_BYTES: usize = PAGE_BYTES - 2048;

/// The index limits the rows before any JSON is built. A row above `:row_bytes` comes back as NULL.
const ROWS: &str = "WITH selected AS MATERIALIZED (
        SELECT gseq FROM event INDEXED BY event_stream_gseq
        WHERE stream_id IN (SELECT value FROM json_each(:streams)) AND gseq>:after
            -- A packed row has the number of its last event, so the one that holds the cut can lie behind the cut.
            AND gseq<=COALESCE((SELECT gseq FROM
                (SELECT gseq,part_boundaries IS NOT NULL AS packed FROM event WHERE gseq>:cut ORDER BY gseq LIMIT 1)
                WHERE packed),:cut)
            AND (:manage OR type<>'device.changed') AND type NOT IN (SELECT value FROM json_each(:excluded))
            AND CASE WHEN stream_id='global' THEN 1 WHEN type IN (
                    'session.created','session.changed','tier.decision','effort.changed','context.usage',
                    'permission.requested','permission.resolved','context.bridge_handoff_mode',
                    'note.recorded','pin.changed','context.activated','checkpoint.sealed') THEN NOT :older_history
                ELSE gseq>=:window END
        ORDER BY gseq LIMIT :limit
    ), projected AS (
        SELECT e.event_id,e.stream_id,e.seq,e.gseq,e.type,e.event_version,e.at_ms,e.operation_id,e.run_id,e.part_boundaries,
            CASE
            WHEN e.type='message.finalized' AND json_type(e.payload_json,'$.content_ref')='object'
            THEN json_remove(e.payload_json,'$.text')
            WHEN :timeline AND e.type='context.bridge_action' THEN '{}'
            WHEN :compact AND e.type='file.change' AND json_type(e.payload_json,'$.lines_added') IS NOT NULL
            THEN json_remove(e.payload_json,'$.workspace_id','$.call_id')
            WHEN :compact AND e.type IN ('decision.completed','file.change') THEN '{}'
            WHEN :compact AND e.type='usage.recorded' THEN
                CASE WHEN json_type(e.payload_json,'$.cache_ttl_remaining_ms') IN ('integer','real')
                THEN json_object('cache_ttl_remaining_ms',json_extract(e.payload_json,'$.cache_ttl_remaining_ms'))
                ELSE '{}' END
            WHEN :compact AND e.type='job.changed' THEN
                CASE WHEN json_type(e.payload_json,'$.background')='true'
                THEN (SELECT json_group_object(key,json(e.payload_json -> key)) FROM json_each(e.payload_json)
                    WHERE key IN ('job_id','background','kind','state','command_summary','output_summary','call_id','origin_run_id'))
                ELSE '{}' END
            WHEN :child_view AND e.type='tool.state' AND COALESCE(json_extract(e.payload_json,'$.name'),'') NOT IN ('report','prefetch')
                AND (json_type(e.payload_json,'$.output') IS NOT NULL OR json_type(e.payload_json,'$.display') IS NOT NULL
                    OR json_type(e.payload_json,'$.error') IS NOT NULL)
            THEN json_set(json_remove(e.payload_json,'$.output','$.display','$.error'),'$.replay_content_deferred',json('true'))
            WHEN (:timeline OR :compact) AND e.type='tool.state'
                AND COALESCE(json_extract(e.payload_json,'$.name'),'') NOT IN ('report','prefetch')
                AND (COALESCE(length(CAST(json_extract(e.payload_json,'$.output') AS BLOB)),0)
                    +COALESCE(length(CAST(json_extract(e.payload_json,'$.display') AS BLOB)),0)
                    +COALESCE(length(CAST(json_extract(e.payload_json,'$.error') AS BLOB)),0))>:inline_bytes
            THEN json_set(
                CASE WHEN :compact THEN json_remove(e.payload_json,'$.output','$.display','$.error','$.h_summary')
                ELSE json_remove(e.payload_json,'$.output','$.display','$.error') END,'$.replay_content_deferred',json('true'))
            WHEN :compact AND e.type='tool.state' THEN json_remove(e.payload_json,'$.h_summary')
            ELSE e.payload_json END AS data
        FROM selected JOIN event e ON e.gseq=selected.gseq
    )
    SELECT CASE WHEN length(CAST(e.data AS BLOB))+length(CAST(e.event_id AS BLOB))+length(CAST(e.stream_id AS BLOB))
            +length(CAST(e.type AS BLOB))+COALESCE(length(CAST(e.operation_id AS BLOB)),0)
            +COALESCE(length(CAST(e.run_id AS BLOB)),0)<=:row_bytes
        THEN json_object('event_id',e.event_id,'stream_id',e.stream_id,'seq',CAST(e.seq AS TEXT),'gseq',CAST(e.gseq AS TEXT),
            'type',e.type,'event_version',e.event_version,'at_ms',e.at_ms,'operation_id',e.operation_id,'run_id',e.run_id,
            'data',json(e.data)) END, e.part_boundaries, e.gseq
    FROM projected e ORDER BY e.gseq";

/// Which events a page may hold, and in which form.
pub(super) struct PageQuery {
    /// The ids of the streams, as a JSON array.
    pub streams: String,
    pub after: u64,
    pub cut: u64,
    pub manage: bool,
    /// Events before this number are left out, except those that set the state of a session.
    pub window: u64,
    /// The pages before the window of a timeline. The first screen had the events that set the state.
    pub older_history: bool,
    pub timeline: bool,
    pub compact: bool,
    pub child_view: bool,
    /// Join the parts of a message. Only a baseline can: what a client has already could overlap with a joined part.
    pub merge: bool,
    /// Take a packed row apart into its events, as they were written.
    pub exact: bool,
    pub row_limit: usize,
}

#[derive(Default)]
pub(super) struct Rows {
    pub events: Vec<Value>,
    bytes: usize,
    /// The number of the last event in `events`.
    pub last: u64,
    /// The log has no more events for this subscriber up to the cut.
    pub done: bool,
    /// The next event is too large for any page.
    pub oversized: bool,
    /// The first number that is still in the log.
    pub floor: u64,
    pub read: u64,
    pub requested: u64,
    pub decoded: u64,
}

impl PageQuery {
    pub(super) fn read(&self, c: &Connection) -> StoreResult<Rows> {
        let snapshot = c.unchecked_transaction()?;
        let floor = part_packing::floor(&snapshot, self.cut + 1)?;
        let mut rows = Rows { floor, last: self.after, ..Rows::default() };
        rows.done = self.collect(&snapshot, &mut rows)? || rows.last == self.cut;
        Ok(rows)
    }

    fn scan(&self) -> usize {
        if self.merge {
            (self.row_limit * PART_SCAN_FACTOR).min(MAX_SCAN_ROWS).max(self.row_limit)
        } else {
            self.row_limit
        }
    }

    /// Fills the page. True: the statement ran dry.
    ///
    /// The statement sorts, so it builds every row that it selects before it returns the first one. A page usually needs
    /// about `row_limit` rows. So ask for twice as many first, and for more only when the parts of a message used them up.
    fn collect(&self, c: &Connection, rows: &mut Rows) -> StoreResult<bool> {
        let excluded = if self.child_view { &CHILD_VIEW_EXCLUDED_TYPES[..] } else { &[] };
        let excluded = serde_json::to_string(excluded)?;
        let mut statement = c.prepare_cached(ROWS)?;
        let scan = self.scan();
        let mut step = self.row_limit.saturating_mul(2);
        let (mut after, mut fetched) = (self.after, 0);
        while fetched < scan {
            let limit = step.min(scan - fetched);
            rows.requested += limit as u64;
            let mut found = statement.query(named_params! {
                ":streams": self.streams, ":after": after, ":cut": self.cut, ":limit": limit as u64,
                ":manage": self.manage, ":excluded": excluded, ":window": self.window, ":older_history": self.older_history,
                ":timeline": self.timeline, ":compact": self.compact, ":child_view": self.child_view,
                ":inline_bytes": TOOL_INLINE_BYTES as u64, ":row_bytes": ROW_BYTES as u64,
            })?;
            let mut count = 0;
            while let Some(row) = found.next()? {
                if !rows.add(self, row.get(0)?, row.get(1)?)? {
                    return Ok(false);
                }
                after = row.get(2)?;
                count += 1;
            }
            if count < limit {
                return Ok(true);
            }
            fetched += limit;
            step = step.saturating_mul(4);
        }
        Ok(false)
    }
}

impl Rows {
    /// Adds the events of one stored row. False: the page is full.
    fn add(&mut self, query: &PageQuery, raw: Option<String>, boundaries: Option<Vec<u8>>) -> StoreResult<bool> {
        let Some(raw) = raw.filter(|raw| raw.len() <= STORED_BYTES) else {
            self.oversized = true;
            return Ok(false);
        };
        let bounds = EventBounds { after_gseq: query.after, through_gseq: Some(query.cut), ..Default::default() };
        for event in slice_event(serde_json::from_str(&raw)?, boundaries.as_deref(), bounds, query.exact)? {
            // The budgets count the events as they were written, also when parts are joined.
            if self.read == query.scan() as u64 {
                return Ok(false);
            }
            let event = event?;
            let size = if boundaries.is_some() { serde_json::to_vec(&event)?.len() } else { raw.len() };
            if self.bytes + size > STORED_BYTES {
                return Ok(false);
            }
            let last = gseq(&event).ok_or_else(|| StoreError::InvalidArgument("invalid stored gseq".into()))?;
            let text = event["data"]["text"].as_str().map_or(0, str::len);
            if query.merge && self.events.last_mut().is_some_and(|previous| coalesce_part(previous, &event)) {
                self.bytes += text;
            } else {
                if self.events.len() >= query.row_limit {
                    return Ok(false);
                }
                self.bytes += size;
                self.events.push(event);
            }
            self.read += 1;
            self.decoded += size as u64;
            self.last = last;
        }
        Ok(true)
    }
}

pub(super) fn gseq(event: &Value) -> Option<u64> {
    event["gseq"].as_str()?.parse().ok()
}
