//! Event replay and message content reads.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::replay::{bound_message, decimal, Dispatcher, HistoryRequest};
use crate::{Error, Result};
use harness_store::{part_packing::EventBounds, queries, Store};
use serde_json::{json, Value};

pub(super) const ROUTES: &[Route] = &[
    Route::core(
        SessionEvents,
        Read,
        handler!(|server, _, _, params| session_events(&server.dispatcher, &server.auth.store, &params)),
    )
    .parallel(),
    Route::core(
        HistorySearch,
        Read,
        handler!(|server, _, _, params| super::history::search(&server.auth.store, params)),
    )
    .parallel(),
    Route::core(
        LedgerEvidence,
        Read,
        handler!(|server, _, _, params| super::history::evidence(&server.auth.store, params)),
    )
    .parallel(),
    Route::core(ToolContent, Read, handler!(|server, _, _, params| server.dispatcher.tool_content(params))).parallel(),
    Route::core(MessageContent, Read, handler!(|server, _, _, params| server.dispatcher.message_content(params)))
        .parallel(),
];

/// The events of a session in order.
fn session_events(dispatcher: &Dispatcher, store: &Store, params: &Value) -> Result<Value> {
    let session = params["session_id"].as_str().filter(|id| *id != "global").ok_or_else(Error::invalid)?;
    let seq = |name: &str| -> Result<Option<u64>> {
        params.get(name).map(|value| value.as_str().ok_or_else(Error::invalid).and_then(decimal)).transpose()
    };
    let (after, before) = (seq("after_seq")?.unwrap_or(0), seq("before_seq")?);
    let limit = params.get("limit").map_or(Some(100), Value::as_u64);
    let limit = limit.filter(|limit| (1..=500).contains(limit)).ok_or_else(Error::invalid)? as usize;
    if params["bounded"] != true {
        return whole_events(dispatcher, store, session, after, before, limit);
    }
    let timeline_v1 = params["timeline_v1"] == true;
    let recent = timeline_v1 && params["recent"] == true;
    let child_view = match &params["view"] {
        Value::Null => false,
        view if view == "child" => true,
        _ => return Err(Error::invalid()),
    };
    if recent && (after != 0 || before.is_none_or(|seq| seq == 0)) {
        return Err(Error::invalid());
    }
    dispatcher.history_page(HistoryRequest { session, after, before, limit, timeline_v1, recent, child_view })
}

/// The form for clients that do not ask for a bounded page: every event in full, whatever the size of the reply.
fn whole_events(
    dispatcher: &Dispatcher,
    store: &Store,
    session: &str,
    after: u64,
    before: Option<u64>,
    limit: usize,
) -> Result<Value> {
    let through_seq = before.map(|seq| seq.saturating_sub(1));
    let bounds = EventBounds { after_seq: after, through_seq, ..Default::default() };
    let (through, stored) = store.read_with(|c| {
        let snapshot = c.unchecked_transaction()?;
        let through = queries::get_stream_last_seq(&snapshot, session)?;
        Ok((through, queries::list_event_range(&snapshot, session, bounds, limit as u32, true)?))
    })?;
    let through = through.ok_or_else(Error::not_found)?;
    let mut events = Vec::with_capacity(stored.len());
    for e in stored {
        let mut event = json!({
            "event_id": e.event_id, "stream_id": e.stream_id, "seq": e.seq.to_string(), "gseq": e.gseq.to_string(),
            "type": e.event_type, "event_version": e.event_version, "at_ms": e.at_ms, "run_id": e.run_id,
            "data": e.payload_json,
        });
        dispatcher.project_event(&mut event)?;
        bound_message(&mut event)?;
        events.push(event);
    }
    let next = events.last().and_then(|event| event.get("seq"));
    Ok(json!({"events": events, "through_seq": through.to_string(), "next_cursor": next}))
}
