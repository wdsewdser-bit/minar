//! Shared home/port defaults for serve and its auto-starting local client.
use std::path::PathBuf;
pub fn harness_home() -> Result<PathBuf, std::io::Error> {
    if let Some(home) = std::env::var_os("HARNESS_HOME") {
        return Ok(home.into());
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|home| PathBuf::from(home).join(".harness"))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Home unavailable; set HARNESS_HOME",
            )
        })
}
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
