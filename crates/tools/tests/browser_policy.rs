//! Browser policy checks do not launch a browser or access the network.
use harness_tools::browser::{requested_domains, requested_domains_in, valid_url, valid_url_in, BrowserService};
use serde_json::json;
use std::time::Duration;
#[test]
fn schemes_credentials_and_domains() {
    for u in [
        "https://example.test/",
        "http://1.1.1.1/",
        "https://[2606:4700:4700::1111]/",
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
        // Loopback SSRF targets
        "http://127.0.0.1:1234/",
        "http://127.255.255.254/",
        "http://127.1/",
        "http://2130706433/",
        "http://0x7f000001/",
        "http://[::1]:8080/",
        "http://localhost/",
        "http://localhost:3000/",
        "http://sub.localhost/",
        "http://localhost./",
        // Unspecified / this-network targets
        "http://0.0.0.0/",
        "http://0.1.2.3/",
        "http://[::]/",
        // RFC1918 private networks
        "http://10.0.0.1/",
        "http://172.16.0.1/",
        "http://172.31.255.254/",
        "http://192.168.1.1/",
        // Link-local, unique-local, cloud metadata, and IPv4-mapped IPv6
        "http://169.254.169.254/latest/meta-data/",
        "http://[fe80::1]/",
        "http://[fc00::1]/",
        "http://[fd12:3456::1]/",
        "http://[::ffff:127.0.0.1]/",
        "http://[::ffff:169.254.169.254]/",
        "http://[::ffff:10.0.0.1]/",
        "http://metadata.google.internal/computeMetadata/v1/",
        "http://metadata.google.internal./",
    ] {
        assert!(valid_url(u).is_err(), "{u}");
    }
    // Without a workspace root every file: URL is refused.
    assert!(valid_url("file:///C:/secret").is_err());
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

#[test]
fn file_urls_are_confined_to_workspace() {
    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::create_dir(ws.path().join("sub")).unwrap();
    std::fs::write(ws.path().join("chart.svg"), "<svg/>").unwrap();
    std::fs::write(outside.path().join("secret.txt"), "x").unwrap();
    let root = ws.path();
    let inside = url::Url::from_file_path(root.join("chart.svg")).unwrap().to_string();
    let secret = url::Url::from_file_path(outside.path().join("secret.txt")).unwrap().to_string();
    let missing = url::Url::from_file_path(root.join("missing.svg")).unwrap().to_string();
    let base = url::Url::from_directory_path(root.join("sub")).unwrap();
    let outside_name = outside.path().file_name().unwrap().to_string_lossy().into_owned();
    let escape = base.join(&format!("../../{outside_name}/secret.txt")).unwrap().to_string();
    let encoded_escape = base.join(&format!("%2e%2e/%2e%2e/{outside_name}/secret.txt")).unwrap().to_string();
    assert!(valid_url_in(&inside, Some(root)).is_ok());
    assert!(valid_url_in(&inside, None).is_err());
    assert!(valid_url_in(&secret, Some(root)).is_err());
    assert!(valid_url_in(&escape, Some(root)).is_err(), "{escape}");
    assert!(valid_url_in(&encoded_escape, Some(root)).is_err(), "{encoded_escape}");
    assert!(valid_url_in(&missing, Some(root)).is_err());
    assert!(valid_url_in("file://server/share/chart.svg", Some(root)).is_err());
    let inside_open = json!({"steps":[{"action":"open","url":inside}]});
    assert!(requested_domains_in(&inside_open, Some(root)).unwrap().is_empty());
    let secret_open = json!({"steps":[{"action":"open","url":secret}]});
    assert!(requested_domains_in(&secret_open, Some(root)).is_err());
}

#[test]
fn explicit_local_origin_opt_in_is_scoped_and_never_allows_private_or_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let service = BrowserService::new(temp.path().join("profile"), Duration::from_secs(1));
    let session = service
        .session(true)
        .with_allowed_local_origin("http://127.0.0.1:43210")
        .with_allowed_local_origin("http://169.254.169.254")
        .with_allowed_local_origin("http://10.0.0.1:80");

    // Exact configured loopback origin is accepted by session domain check.
    assert_eq!(
        session
            .unapproved(&json!({"steps":[{"action":"open","url":"http://127.0.0.1:43210/ok"}]}))
            .unwrap(),
        vec!["127.0.0.1"]
    );
    // Different loopback port, localhost, RFC1918, and cloud metadata remain blocked.
    for blocked in [
        "http://127.0.0.1:43211/",
        "http://localhost:43210/",
        "http://169.254.169.254/latest/meta-data/",
        "http://10.0.0.1/",
        "http://metadata.google.internal/",
    ] {
        assert!(
            session
                .unapproved(&json!({"steps":[{"action":"open","url":blocked}]}))
                .is_err(),
            "{blocked} must remain blocked"
        );
    }
    assert_eq!(service.shutdown()["cleanup_complete"], true);
}
