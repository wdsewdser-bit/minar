//! Which URLs the browser may open, and what the user approves for them.
use super::Result;
use serde_json::Value;
use std::path::Path;

/// Whether the browser may open `url` at all. Private, link-local, unspecified and cloud metadata addresses are
/// refused. A page on this machine passes, but the caller must then check that the user approved its `domain()`,
/// which includes the port. A file: URL needs a `root`, and its canonical target must lie inside it.
pub(super) fn valid_url(url: &str, root: Option<&Path>) -> Result<()> {
    if url == "about:blank" {
        return Ok(());
    }
    let u = url::Url::parse(url).map_err(|e| e.to_string())?;
    if u.scheme() == "file" {
        return check_file_url(&u, root);
    }
    if !matches!(u.scheme(), "http" | "https")
        || u.host().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return Err("Only http, https, about:blank and workspace file URLs without credentials are permitted".into());
    }
    let host = u.host().expect("checked host above");
    if !is_loopback_host(&host) && is_ssrf_host(&host) {
        let host_str = u.host_str().unwrap_or("").to_ascii_lowercase();
        return Err(format!("Blocked private, loopback, or metadata URL host: {host_str}"));
    }
    Ok(())
}

pub(super) fn is_ssrf_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_ssrf_ipv4(v4),
        std::net::IpAddr::V6(v6) => is_ssrf_ipv6(v6),
    }
}

fn is_ssrf_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || a == 0
        || ip.is_broadcast()
        || ip.is_multicast()
        || (a == 100 && (64..=127).contains(&b))
}

fn is_ssrf_ipv6(ip: std::net::Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    // NAT64 and 6to4 addresses contain the IPv4 address they lead to.
    let inner = match ip.segments() {
        [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] | [0x2002, hi, lo, ..] => {
            Some(std::net::Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)))
        }
        _ => None,
    };
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (seg0 & 0xffc0) == 0xfe80
        || (seg0 & 0xfe00) == 0xfc00
        || ip.to_ipv4_mapped().is_some()
        || ip.to_ipv4().is_some_and(is_ssrf_ipv4)
        || inner.is_some_and(is_ssrf_ipv4)
}

pub(super) fn is_loopback_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(v4) => v4.is_loopback(),
        url::Host::Ipv6(v6) => v6.is_loopback(),
        url::Host::Domain(d) => {
            let h = d.trim_end_matches('.').to_ascii_lowercase();
            h == "localhost" || h.ends_with(".localhost")
        }
    }
}

fn is_ssrf_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(v4) => is_ssrf_ipv4(*v4),
        url::Host::Ipv6(v6) => is_ssrf_ipv6(*v6),
        url::Host::Domain(d) => {
            let h = d.trim_end_matches('.').to_ascii_lowercase();
            if h.is_empty()
                || h == "localhost.localdomain"
                || h == "ip6-localhost"
                || h == "ip6-loopback"
                || h == "metadata.google.internal"
                || h.ends_with(".metadata.google.internal")
                || h == "metadata.goog"
                || h.ends_with(".metadata.goog")
            {
                return true;
            }
            if let Ok(ip) = h.parse::<std::net::IpAddr>() {
                return is_ssrf_ip(ip);
            }
            false
        }
    }
}

fn check_file_url(u: &url::Url, root: Option<&Path>) -> Result<()> {
    let root = root.ok_or("file URLs are not permitted without a workspace root")?;
    // file://host/... (UNC) is refused before any filesystem access.
    if u.host_str().is_some_and(|h| !h.is_empty()) || !u.username().is_empty() || u.password().is_some() {
        return Err("file URLs with a host are not permitted".into());
    }
    let root = std::fs::canonicalize(root).map_err(|e| format!("workspace root unavailable: {e}"))?;
    let path = u.to_file_path().map_err(|_| "invalid file URL".to_string())?;
    let target =
        std::fs::canonicalize(&path).map_err(|_| "file URL does not resolve to an existing file".to_string())?;
    if !target.starts_with(&root) {
        return Err("file URL is outside the workspace".into());
    }
    Ok(())
}

/// What the user approves for `url`: its host, and on this machine also the port, as in
/// `localhost:5173`. One dev server says nothing about the other services running here. A file has no host.
pub(super) fn domain(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    if u.host().is_some_and(|h| is_loopback_host(&h)) {
        return Some(format!("{host}:{}", u.port_or_known_default().unwrap_or(0)));
    }
    Some(host)
}

/// The domains of all `open` steps, each once; an error if one of them may not be opened at all.
pub(super) fn requested_domains(args: &Value, root: Option<&Path>) -> Result<Vec<String>> {
    let steps = args["steps"].as_array().ok_or("browser requires a steps array")?;
    if steps.is_empty() || steps.len() > 64 {
        return Err("browser requires 1..64 steps".into());
    }
    let mut domains = Vec::new();
    for s in steps {
        if s["action"] == "open" {
            let u = s["url"].as_str().ok_or("open requires url")?;
            valid_url(u, root)?;
            if let Some(d) = domain(u) {
                if !domains.contains(&d) {
                    domains.push(d);
                }
            }
        }
    }
    Ok(domains)
}

#[cfg(test)]
mod tests {
    use super::super::BrowserService;
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn public_pages_and_the_blank_page_pass() {
        for url in [
            "https://example.test/",
            "http://1.1.1.1/",
            "https://[2606:4700:4700::1111]/",
            // NAT64 (DNS64 networks) and 6to4 around a public IPv4 address
            "https://[64:ff9b::101:101]/",
            "https://[2002:101:101::1]/",
            "about:blank",
        ] {
            assert!(valid_url(url, None).is_ok(), "{url}");
        }
    }

    #[test]
    fn other_schemes_and_credentials_are_refused() {
        for url in [
            "file:///C:/secret",
            "javascript:alert(1)",
            "data:text/html,hello",
            "chrome://settings",
            "edge://version",
            "about:config",
            "ftp://example.test",
            "https://u:p@example.test/",
        ] {
            assert!(valid_url(url, None).is_err(), "{url}");
        }
    }

    #[test]
    fn private_and_metadata_addresses_are_refused() {
        for url in [
            // unspecified, this network
            "http://0.0.0.0/",
            "http://0.0.0.0:5173/",
            "http://0.1.2.3/",
            "http://[::]/",
            // RFC1918
            "http://10.0.0.1/",
            "http://172.16.0.1/",
            "http://172.31.255.254/",
            "http://192.168.1.1/",
            // link-local, unique-local, cloud metadata, IPv4-mapped IPv6
            "http://169.254.169.254/latest/meta-data/",
            "http://[fe80::1]/",
            "http://[fc00::1]/",
            "http://[fd12:3456::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[::ffff:10.0.0.1]/",
            // NAT64 and 6to4 around a loopback or private IPv4 address
            "http://[64:ff9b::7f00:1]/",
            "http://[2002:a00:1::1]/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata.google.internal./",
            // names for this machine that are not needed
            "http://localhost.localdomain/",
            "http://ip6-localhost/",
        ] {
            assert!(valid_url(url, None).is_err(), "{url}");
        }
    }

    /// Every spelling of an address of this machine is recognised, so that the port is part of what the user approves.
    #[test]
    fn a_page_on_this_machine_is_named_by_host_and_port() {
        for (url, name) in [
            ("http://127.0.0.1:1234/", "127.0.0.1:1234"),
            ("http://127.255.255.254/", "127.255.255.254:80"),
            ("http://127.1/", "127.0.0.1:80"),
            ("http://2130706433/", "127.0.0.1:80"),
            ("http://0x7f000001/", "127.0.0.1:80"),
            ("http://[::1]:8080/", "[::1]:8080"),
            ("http://localhost/", "localhost:80"),
            ("http://localhost:3000/", "localhost:3000"),
            ("http://sub.localhost/", "sub.localhost:80"),
            ("https://app.localhost/", "app.localhost:443"),
            ("http://localhost./", "localhost.:80"),
        ] {
            assert!(valid_url(url, None).is_ok(), "{url}");
            assert_eq!(domain(url).as_deref(), Some(name), "{url}");
        }
    }

    #[test]
    fn a_domain_is_requested_once_and_only_by_open() {
        let args = json!({"steps":[
            {"action":"open","url":"https://Example.test/a"},
            {"action":"open","url":"https://example.test/b"},
            {"action":"click","element":"e1"},
        ]});
        assert_eq!(requested_domains(&args, None).unwrap(), ["example.test"]);
        for steps in [json!([]), json!(vec![json!({"action":"snapshot"}); 65])] {
            assert_eq!(
                requested_domains(&json!({ "steps": steps }), None).unwrap_err(),
                "browser requires 1..64 steps"
            );
        }
    }

    #[test]
    fn file_urls_are_confined_to_the_workspace() {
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
        assert!(valid_url(&inside, Some(root)).is_ok());
        assert!(valid_url(&inside, None).is_err());
        assert!(valid_url(&secret, Some(root)).is_err());
        assert!(valid_url(&escape, Some(root)).is_err(), "{escape}");
        assert!(valid_url(&encoded_escape, Some(root)).is_err(), "{encoded_escape}");
        assert!(valid_url(&missing, Some(root)).is_err());
        let share = valid_url("file://server/share/chart.svg", Some(root)).unwrap_err();
        assert!(share.contains("with a host"), "refused before the network is asked: {share}");
        let open = |url: &str| requested_domains(&json!({"steps":[{"action":"open","url":url}]}), Some(root));
        assert!(open(&inside).unwrap().is_empty());
        assert!(open(&secret).is_err());
    }

    #[test]
    fn a_session_approves_for_itself_and_refusals_start_no_browser() {
        let temp = tempfile::tempdir().unwrap();
        let service = BrowserService::new(temp.path().join("profile"), Duration::from_secs(1));
        let open = |url: &str| json!({"steps":[{"action":"open","url":url}]});
        assert!(service.session(false).call(open("about:blank"), None, None).is_err());
        let first = service.session(true);
        let second = service.session(true);
        for url in
            ["https://example.test/", "http://localhost:5173/app", "http://[::1]:8080/", "https://app.localhost/"]
        {
            let args = open(url);
            let asked = first.unapproved(&args).unwrap();
            assert_eq!(asked, [domain(url).unwrap()]);
            first.approve(&asked);
            assert!(first.unapproved(&args).unwrap().is_empty(), "{url}");
            assert_eq!(second.unapproved(&args).unwrap(), asked);
        }
        // Neither another port nor another name for this machine is covered.
        assert_eq!(first.unapproved(&open("http://localhost:5174/")).unwrap(), ["localhost:5174"]);
        assert_eq!(first.unapproved(&open("http://127.0.0.1:5173/")).unwrap(), ["127.0.0.1:5173"]);
        // A private address is not even offered for approval.
        assert!(first.unapproved(&open("http://10.0.0.1/")).is_err());
        assert!(first.call(open("file:///C:/secret"), None, None).is_err());
        assert_eq!(service.shutdown()["cleanup_complete"], true);
        assert!(!temp.path().join("profile").exists(), "validation must not launch Edge");
    }
}
