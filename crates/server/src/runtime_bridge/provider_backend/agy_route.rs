//! Which AGY path answered last: the gateway or the native window. A change needs the history once more.

use super::*;

pub(super) fn agy_route_key(session_id: &str) -> String {
    format!("agy_route:{session_id}")
}

pub(super) struct LastAgyRoute {
    pub(super) route: Option<&'static str>,
    recorded: bool,
}

impl LastAgyRoute {
    /// Remember the route of the step that starts now. The steps of a turn share one, so this writes once.
    pub(super) async fn persist(self, store: Option<&Store>, session_id: &str, route: &'static str) {
        let Some(store) = store.filter(|_| !self.recorded || self.route != Some(route)) else {
            return;
        };
        let key = agy_route_key(session_id);
        let saved = persistence::write_in_order(store, move |tx| harness_store::meta::set(tx, &key, route));
        if let Err(error) = saved.await {
            eprintln!("could not record the AGY route of session {session_id}: {error}");
        }
    }
}

/// The route that served the last AGY step: the recorded one, or what the last answer looks like.
pub(super) fn load_agy_last_route(
    store: Option<&Store>,
    session_id: &str,
    messages: &[Message],
) -> std::result::Result<LastAgyRoute, harness_store::StoreError> {
    if let Some(store) = store {
        let recorded: Option<String> = store.read_with(|c| harness_store::meta::get(c, &agy_route_key(session_id)))?;
        match recorded.as_deref() {
            Some("agy_gateway") => return Ok(LastAgyRoute { route: Some("agy_gateway"), recorded: true }),
            Some("agy_native") => return Ok(LastAgyRoute { route: Some("agy_native"), recorded: true }),
            _ => {}
        }
    }
    let route = messages.iter().rev().find(|m| m.role == Role::Assistant).and_then(|m| {
        if m.native_items.iter().any(|i| {
            i.backend == harness_providers::gemini_native::GEMINI_NATIVE_BACKEND
                || (i.kind == "request_backend"
                    && i.payload.get("route").and_then(Value::as_str) == Some("agy_gateway"))
        }) {
            Some("agy_gateway")
        } else if matches!(&m.source, Provenance::Model { provider_id, .. } if provider_id.as_str() == "agy") {
            Some("agy_native")
        } else {
            None
        }
    });
    Ok(LastAgyRoute { route, recorded: false })
}
