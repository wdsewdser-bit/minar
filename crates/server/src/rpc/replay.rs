//! Event replay and message content reads.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::{Error, Result};
use serde_json::{json, Value};

pub(super) const ROUTES: &[Route] = &[
    Route::core(
        SessionEvents,
        Read,
        handler!(|server, _, _, params| {
            let session = params
                .get("session_id")
                .and_then(Value::as_str)
                .ok_or_else(Error::invalid)?;
            if session == "global" {
                return Err(Error::invalid());
            }
            let after = params
                .get("after_seq")
                .map(|v| {
                    v.as_str()
                        .ok_or_else(Error::invalid)
                        .and_then(crate::replay::decimal)
                })
                .transpose()?
                .unwrap_or(0);
            let before = params
                .get("before_seq")
                .map(|v| {
                    v.as_str()
                        .ok_or_else(Error::invalid)
                        .and_then(crate::replay::decimal)
                })
                .transpose()?;
            let limit = params
                .get("limit")
                .map(|v| v.as_u64().ok_or_else(Error::invalid))
                .transpose()?
                .unwrap_or(100);
            if limit == 0 || limit > 500 {
                return Err(Error::invalid());
            }
            if params.get("bounded") == Some(&Value::Bool(true)) {
                let timeline_v1 = params["timeline_v1"] == true;
                let recent = timeline_v1 && params["recent"] == true;
                // 可选 view:"child"；旧客户端不传时行为不变 / Optional view:"child"; absent keeps old behaviour.
                let child_view = match params.get("view") {
                    None | Some(Value::Null) => false,
                    Some(Value::String(v)) if v == "child" => true,
                    Some(_) => return Err(Error::invalid()),
                };
                if recent && (after != 0 || before.is_none_or(|seq| seq == 0)) { return Err(Error::invalid()); }
                return server.dispatcher.history_page_with_window(session, after, before, limit as usize, timeline_v1, recent, child_view);
            }
            let bounds = harness_store::part_compaction::EventBounds {
                after_seq: after, through_seq: before.map(|n| n.saturating_sub(1)), ..Default::default()
            };
            let (through,events) = server.auth.store.read_with(|c| {
                let snapshot = c.unchecked_transaction()?;
                let through = harness_store::queries::get_stream_last_seq(&snapshot,session)?;
                let events = harness_store::queries::list_event_range(&snapshot,session,bounds,limit as u32,true)?;
                Ok((through,events))
            })?;
            let through = through.ok_or_else(Error::not_found)?;
            let events:Vec<_>=events.into_iter().map(|e|{let mut event=json!({"event_id":e.event_id,"stream_id":e.stream_id,"seq":e.seq.to_string(),"gseq":e.gseq.to_string(),"type":e.event_type,"event_version":e.event_version,"at_ms":e.at_ms,"run_id":e.run_id,"data":e.payload_json});server.dispatcher.project_event(&mut event)?;crate::replay::bound_message(&mut event)?;Ok(event)}).collect::<Result<Vec<_>>>()?;
            Ok(
                json!({"events":events,"through_seq":through.to_string(),"next_cursor":events.last().and_then(|e|e.get("seq"))}),
            )
        }),
    ),
    Route::core(
        HistorySearch,
        Read,
        handler!(|server, _, _, params| super::history::search(&server.auth.store, params)),
    ),
    Route::core(
        LedgerEvidence,
        Read,
        handler!(|server, _, _, params| super::history::evidence(&server.auth.store, params)),
    ),
    Route::core(
        ToolContent,
        Read,
        handler!(|server, _, _, params| server.dispatcher.tool_content(params)),
    ),
    Route::core(
        MessageContent,
        Read,
        handler!(|server, _, _, params| server.dispatcher.message_content(params)),
    ),
];
