use super::*;
use crate::runtime_bridge::test_support::{command, Fixture};

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_finds_a_message_and_reads_it_by_its_number() {
    let f = Fixture::new();
    let sid = f.create();
    let text = "alpha-unique-needle for the history";
    let turn = json!({ "session_id": sid, "skip_prefetch": true, "content": [{ "type": "text", "text": text }] });
    f.service.turn_send(&f.admin, command("turn", turn)).await.unwrap();
    f.finalized(&sid).await;
    let call = |input: Value| history_tool_from_store(&f.service.store, &sid, &input).unwrap();
    let found = call(json!({ "action": "search", "query": "alpha-unique-needle" }));
    let seq: u64 = found["hits"][0]["seq"].as_str().unwrap_or_else(|| panic!("no hit: {found}")).parse().unwrap();
    let read = call(json!({ "action": "read", "seq": seq, "max_bytes": 512 }));
    assert!(read["excerpt"].as_str().unwrap().contains("alpha-unique-needle"));
}
