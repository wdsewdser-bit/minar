#![cfg(unix)]

// The direct Unix path in main does not implement the Windows Job registry.
// Preserve the baseline shell behavior when a background process redirects its stdio.
#[test]
fn redirected_background_outlives_the_shell() {
    use std::{fs, thread, time::{Duration, Instant}};
    let root = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(root.path().join("data"))).unwrap();
    let mut gateway = harness_tools::ToolGateway::new(root.path(), store, harness_types::HarnessFeatures::default());
    let outcome = gateway.bash(
        "(i=0; while [ ! -e release ] && [ $i -lt 100 ]; do i=$((i+1)); sleep 0.02; done; [ ! -e release ] || touch survived) </dev/null >/dev/null 2>&1 & echo ready",
        harness_tools::BashOptions { timeout_ms: Some(2000), ..Default::default() },
    ).unwrap();
    assert_eq!(outcome.exit_code, Some(0));
    fs::write(root.path().join("release"), []).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !root.path().join("survived").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
}
