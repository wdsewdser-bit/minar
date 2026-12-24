use harness_tools::files::{grep_workspace, GrepOptions};
#[test]
fn helper_481_is_context_not_an_off_by_one_hit() {
    let d = tempfile::tempdir().unwrap();
    let content = (1..=600)
        .map(|n| {
            if n == 480 {
                "pub fn settle_timeout_window(ms:u64)->u64 {ms}\n".into()
            } else {
                format!("pub fn helper_{n}(x:u64)->u64 {{x}}\n")
            }
        })
        .collect::<String>();
    std::fs::write(d.path().join("scheduler.rs"), content).unwrap();
    let r = grep_workspace(d.path(), "settle_timeout_window", GrepOptions { context_lines: 1, ..Default::default() })
        .unwrap();
    assert_eq!(r.matches.len(), 1);
    assert_eq!(r.matches[0].line, 480);
    assert!(r.matches[0].text.contains("settle_timeout_window"));
    assert_eq!(r.matches[0].after[0].line, 481);
    assert!(r.matches[0].after[0].text.contains("helper_481"));
    let json = serde_json::to_value(r).unwrap();
    assert_eq!(json["matches"][0]["line"], 480);
    assert_eq!(json["matches"][0]["after"][0]["line"], 481);
}
