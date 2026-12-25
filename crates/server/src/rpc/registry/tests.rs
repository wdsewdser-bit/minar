//! What the table of methods promises to a client.

use super::*;
use serde_json::json;

#[tokio::test]
async fn a_server_without_a_runtime_offers_only_what_it_can_answer() {
    let (_dir, server, admin) = crate::rpc::test_support::server();
    let offered = offered(&server);
    assert!(offered.contains(&"event.subscribe") && offered.contains(&"system.health"), "{offered:?}");
    let rest = RpcMethod::ALL.iter().map(|method| method.as_str()).filter(|name| !offered.contains(name));
    let mut refused = 0;
    for method in rest.filter(|name| *name != "initialize") {
        let error = dispatch(&server, &admin, method, json!({})).await.unwrap_err();
        // The client reads both: this code with another message is an ordinary error.
        assert_eq!((error.code, error.message.as_ref()), (-32007, "CAPABILITY_UNSUPPORTED"), "{method}");
        refused += 1;
    }
    assert!(refused > 50, "{refused}");
}
