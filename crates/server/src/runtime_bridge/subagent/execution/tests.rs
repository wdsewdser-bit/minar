use super::*;
use crate::runtime_bridge::w11_review_tests::Fixture;
use std::sync::mpsc;

fn metered(f: &Fixture, parent: &str) -> Execution {
    let identity = json!({"call_id":"call","usage_request_key":"call","trigger":"manual","tier":"low",
        "provider":"test","model":"one"});
    let meter = ChildUsageMeter {
        store: f.service.store.clone(),
        parent: parent.into(),
        job: None,
        identity,
        started_at: auth::now_ms(),
    };
    Execution { meter: Some(meter), ..Execution::default() }
}

fn output(tokens: u64) -> TokenUsage {
    TokenUsage { output_tokens: tokens, ..Default::default() }
}

#[harness_fixture_test::test]
async fn a_child_keeps_streaming_while_another_write_holds_the_store() {
    let f = Fixture::new();
    let parent = f.create();
    let execution = metered(&f, &parent);
    let (release, held) = mpsc::channel::<()>();
    let (entered, ready) = mpsc::channel();
    let store = f.service.store.clone();
    let writer = std::thread::spawn(move || {
        store.write_with(move |_, _| {
            entered.send(()).unwrap();
            let _ = held.recv();
            Ok(())
        })
    });
    ready.recv().unwrap();
    let before = f.service.store.write_generation();
    let (done, observed) = mpsc::channel();
    let registry = f.service.registry.clone();
    let child = std::thread::spawn(move || {
        for tokens in 1..=50 {
            execution.observe("child", &registry, &ModelEvent::PartialUsage { usage: output(tokens) });
        }
        execution.observe("child", &registry, &ModelEvent::Usage { usage: output(60) });
        done.send(()).unwrap();
    });
    let returned = observed.recv_timeout(Duration::from_secs(30)).is_ok();
    drop(release);
    writer.join().unwrap().unwrap();
    child.join().unwrap();
    assert!(returned, "a usage event waited for the other write");
    f.service.store.flush_stream_parts().unwrap();
    let commits = f.service.store.write_generation() - before;
    assert!(commits <= 5, "{commits} commits for one request");
    assert_eq!(stored_output(&f), 60);
}

fn stored_output(f: &Fixture) -> i64 {
    f.service
        .store
        .read_with(|c| Ok(c.query_row("SELECT output_total FROM usage WHERE request_key='call'", [], |r| r.get(0))?))
        .unwrap()
}
