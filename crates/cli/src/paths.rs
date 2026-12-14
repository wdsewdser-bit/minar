//! Shared home/port defaults for serve and its auto-starting local client.
pub use harness_server::harness_home;
pub fn default_port() -> Result<u16, String> {
    std::env::var("HARNESS_PORT")
        .unwrap_or_else(|_| "8787".into())
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| "HARNESS_PORT must be 1..65535".into())
}
pub fn default_url() -> Result<String, String> {
    Ok(format!("http://127.0.0.1:{}", default_port()?))
}
