//! Decision service configuration and warm-up routes.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use serde_json::{json, Value};

// A reader can inspect readiness, but the saved key inventory is management data.
fn scoped_state(mut state: Value, manage: bool) -> Value {
    if !manage {
        for key in state["keys"].as_array_mut().into_iter().flatten() {
            if let Some(key) = key.as_object_mut() {
                key.remove("suffix");
            }
        }
        state["saved_keys"] = json!([]);
        state["environment_keys"] = json!([]);
    }
    state
}

pub(super) const ROUTES: &[Route] = &[
    Route::runtime(
        DecisionGet,
        Read,
        handler!(|rt, device, _, _| Ok(scoped_state(rt.registry.decision_get(), device.scopes.contains(&Manage)))),
    ),
    Route::runtime(DecisionSet, Manage, handler!(|rt, device, _, params| rt.registry.decision_set(device, params))),
    Route::runtime(
        DecisionKeyDelete,
        Manage,
        handler!(|rt, device, _, params| rt.registry.decision_key_delete(device, params)),
    ),
    // The page calls it when it gets the focus (throttled); it does not wait for the connection.
    Route::runtime(
        DecisionWarm,
        Read,
        handler!(|rt, _, _, _| {
            rt.registry.decision.warm();
            Ok(json!({"ok":true}))
        }),
    ),
];

#[test]
fn decision_inventory_is_manage_only() {
    let state = json!({"configured":true,"keys":[{"suffix":"demo","status":"ready"}],
        "saved_keys":[{"key_id":"fixture","suffix":"demo"}],"environment_keys":[{"name":"fixture"}]});
    assert_eq!(scoped_state(state.clone(), true), state);
    let reader = scoped_state(state, false);
    assert_eq!(reader["configured"], true);
    assert_eq!(reader["keys"], json!([{"status":"ready"}]));
    assert_eq!(reader["saved_keys"], json!([]));
    assert_eq!(reader["environment_keys"], json!([]));
}
