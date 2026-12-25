//! How a brain is started, and where it answers.
use super::Phase;
use crate::hot_switch::Health;
use std::{path::PathBuf, time::Duration};
use tokio::time::Instant;

const HEALTH_REQUEST: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub(crate) struct Launch {
    pub(super) endpoint: String,
    pub(super) args: Vec<String>,
    pub(super) deploy_state: Option<PathBuf>,
    /// Where the brain answers /healthz; None when the port is not known.
    pub(super) health_url: Option<String>,
}

/// One real HTTP probe; only a 2xx answer counts. A deadlocked brain accepts nothing or never replies.
async fn healthz_ok(url: &str) -> bool {
    let Ok(client) = reqwest::Client::builder().no_proxy().timeout(HEALTH_REQUEST).build() else {
        return false;
    };
    matches!(client.get(url).send().await, Ok(r) if r.status().is_success())
}

/// Poll until the first answer or the deadline.
pub(super) async fn probe_healthz(url: &str, within: Duration) -> Health {
    let deadline = Instant::now() + within;
    loop {
        if healthz_ok(url).await {
            return Health::Responsive;
        }
        if Instant::now() >= deadline {
            return Health::Unresponsive;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

impl Launch {
    pub fn new(endpoint: &str, args: &[String]) -> Phase<Self> {
        // Relative data/config paths must not suddenly resolve inside the new release.
        let mut iter = args.iter();
        let mut out = Vec::new();
        let mut deploy_state = None;
        let mut port = None;
        while let Some(flag) = iter.next() {
            match flag.as_str() {
                "--save-lan" | "--web-dist" | "--keeper-ipc" => {
                    return Err(format!("{flag} is not a managed-serve option"))
                }
                "--no-open" => (),
                "--deploy-state" => {
                    let v = iter.next().ok_or("missing value for --deploy-state")?;
                    deploy_state = Some(std::path::absolute(v).map_err(|e| e.to_string())?);
                }
                "--lan" => out.push(flag.clone()),
                "--port" | "--config" | "--data-dir" | "--auth-dir" | "--host" | "--origin" | "--lan-address" => {
                    let v = iter.next().ok_or_else(|| format!("missing value for {flag}"))?;
                    let value = if matches!(flag.as_str(), "--config" | "--data-dir" | "--auth-dir") {
                        std::path::absolute(v).map_err(|e| e.to_string())?.to_string_lossy().into_owned()
                    } else {
                        v.clone()
                    };
                    if flag == "--port" {
                        port = value.parse::<u16>().ok().filter(|&p| p != 0);
                    }
                    out.extend([flag.clone(), value]);
                }
                _ => return Err(format!("unknown managed serve option {flag}")),
            }
        }
        let endpoint = if cfg!(unix) {
            std::path::absolute(endpoint).map_err(|e| e.to_string())?.to_string_lossy().into_owned()
        } else {
            endpoint.to_owned()
        };
        // `serve` always binds 127.0.0.1:{port}; `--host` only configures the HTTP Host allowlist
        // (and may contain a port such as `127.0.0.1:8787` or a hostname such as `minar.local`).
        let health_url = port.map(|port| format!("http://127.0.0.1:{port}/healthz"));
        Ok(Self { endpoint, args: out, deploy_state, health_url })
    }
}

#[cfg(test)]
mod tests {
    use super::Launch;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn health_url_uses_loopback_when_host_contains_port() {
        let launch = Launch::new("fixture", &args(&["--port", "8787", "--host", "127.0.0.1:8787"])).unwrap();
        assert_eq!(launch.health_url.as_deref(), Some("http://127.0.0.1:8787/healthz"));
        assert_eq!(launch.args, args(&["--port", "8787", "--host", "127.0.0.1:8787"]));
    }

    #[test]
    fn health_url_uses_loopback_when_host_is_domain_name() {
        let launch = Launch::new("fixture", &args(&["--port", "8787", "--host", "minar.local"])).unwrap();
        assert_eq!(launch.health_url.as_deref(), Some("http://127.0.0.1:8787/healthz"));
        assert_eq!(launch.args, args(&["--port", "8787", "--host", "minar.local"]));
    }

    #[test]
    fn health_url_ignores_multiple_hosts_and_requires_nonzero_port() {
        let multi = Launch::new(
            "fixture",
            &args(&["--port", "9000", "--host", "127.0.0.1:9000", "--host", "minar.local", "--host", "[::1]:9000"]),
        )
        .unwrap();
        assert_eq!(multi.health_url.as_deref(), Some("http://127.0.0.1:9000/healthz"));

        let no_port = Launch::new("fixture", &args(&["--host", "minar.local"])).unwrap();
        assert_eq!(no_port.health_url, None);

        let zero_port = Launch::new("fixture", &args(&["--port", "0"])).unwrap();
        assert_eq!(zero_port.health_url, None);
    }
}
