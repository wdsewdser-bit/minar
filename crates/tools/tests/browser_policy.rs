//! Browser policy checks do not launch a browser or access the network.
use harness_tools::browser::{requested_domains, valid_url, BrowserService};
use serde_json::json;
use std::time::Duration;
#[test]
fn schemes_credentials_and_domains() {
    for u in [
        "http://127.0.0.1:1234/",
        "https://example.test/",
        "about:blank",
    ] {
        assert!(valid_url(u).is_ok(), "{u}");
    }
    for u in [
        "file:///C:/secret",
        "javascript:alert(1)",
        "data:text/html,hello",
        "chrome://settings",
        "edge://version",
        "about:config",
        "ftp://example.test",
        "https://u:p@example.test/",
    ] {
        assert!(valid_url(u).is_err(), "{u}");
    }
    assert_eq!(requested_domains(&json!({"steps":[{"action":"open","url":"https://Example.test/a"},{"action":"open","url":"https://example.test/b"},{"action":"click","element":"e1"}]})).unwrap(),vec!["example.test"]);
    let temp = tempfile::tempdir().unwrap();
    let service = BrowserService::new(temp.path().join("profile"), Duration::from_secs(1));
    let disabled = service.session(false);
    assert!(disabled
        .call(
            json!({"steps":[{"action":"open","url":"about:blank"}]}),
            None,
            None
        )
        .is_err());
    let first = service.session(true);
    let second = service.session(true);
    let args = json!({"steps":[{"action":"open","url":"https://example.test/"}]});
    first.approve(&first.unapproved(&args).unwrap());
    assert!(first.unapproved(&args).unwrap().is_empty());
    assert_eq!(second.unapproved(&args).unwrap(), vec!["example.test"]);
    assert!(first
        .call(
            json!({"steps":[{"action":"open","url":"file:///C:/secret"}]}),
            None,
            None
        )
        .is_err());
    assert_eq!(service.shutdown()["cleanup_complete"], true);
    assert!(
        !temp.path().join("profile").exists(),
        "validation must not launch Edge"
    );
}
