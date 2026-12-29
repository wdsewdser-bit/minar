//! Automatic local login or remote native pairing; persist an origin-bound credential, never read the master key.
use super::{Error, Input, Result};
use harness_process::Access;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Serialize, Deserialize)]
struct Credential {
    url: String,
    token: String,
}

pub fn token_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("HARNESS_CLI_TOKEN_FILE") {
        return Ok(path.into());
    }
    Ok(crate::paths::harness_home()?.join("cli-token"))
}
pub fn normalize_url(raw: &str) -> Result<String> {
    let url = reqwest::Url::parse(raw).map_err(|_| Error::usage("Invalid --url"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::usage("--url must be an http(s) origin without credentials, path, query or fragment"));
    }
    if url.scheme() == "http" && !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) {
        eprintln!("Warning: remote HTTP exposes pairing codes and tokens; use a trusted tunnel/HTTPS.");
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}
pub fn transport_url(url: &str) -> String {
    // serve currently binds IPv4 loopback; the IPv6 loopback alias denotes the same local daemon.
    url.replace("[::1]", "127.0.0.1")
}
pub fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|url| matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
}
pub async fn credential(url: &str, input: &mut Input, renew: bool) -> Result<String> {
    let path = token_path()?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    // Serialize first pairing, so concurrent CLI invocations cannot create duplicate devices.
    let _lock = pairing_lock(&path.with_extension("pair-lock")).await?;
    if path.exists() {
        restrict(&path)?;
        match serde_json::from_str::<Credential>(&fs::read_to_string(&path)?) {
            Ok(saved) => {
                if saved.url != url && !is_loopback(url) {
                    return Err(Error::client(
                        "Saved credential belongs to another URL; use a separate HARNESS_CLI_TOKEN_FILE",
                    ));
                }
                if saved.url == url && !renew {
                    return Ok(saved.token);
                }
            }
            Err(_) if is_loopback(url) => {} // Interrupted local credential writes recover without user input.
            Err(_) => return Err(Error::client("Invalid credential file; move it aside to pair again")),
        }
    }
    let local = is_loopback(url);
    let code = if local {
        String::new()
    } else {
        eprintln!("First use: generate a device pairing code in the logged-in web UI. Device name: CLI.");
        eprint!("Pairing code: ");
        std::io::stderr().flush()?;
        tokio::select! {
            line = input.recv() => line.ok_or_else(|| Error::client("Pairing requires a one-time code on stdin"))?,
            _ = tokio::signal::ctrl_c() => return Err(Error::interrupted()),
        }
    };
    let builder = reqwest::Client::builder();
    let builder = if local { builder.no_proxy() } else { builder };
    let client = builder
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| Error::client("HTTP initialization failed"))?;
    let response = client
        .post(format!("{}/auth/{}", transport_url(url), if local { "local/cli" } else { "pair/consume" }))
        .header("Content-Type", "application/json")
        .body(if local {
            "{}".into()
        } else {
            json!({"code_or_token":code.trim(),"label":"CLI","client_kind":"native"}).to_string()
        })
        .send()
        .await
        .map_err(|_| {
            let hint =
                if local { "Start it with harness serve, or leave out --no-autostart" } else { "Check the address" };
            Error::client(format!("Cannot reach the server at {url}. {hint}"))
        })?;
    if !response.status().is_success() {
        return Err(Error::client(format!(
            "{} (HTTP {})",
            if local {
                "Local CLI login rejected; check the daemon version and loopback URL"
            } else {
                "Pairing rejected; generate a fresh one-time code"
            },
            response.status().as_u16()
        )));
    }
    let grant: serde_json::Value =
        serde_json::from_str(&response.text().await.map_err(|_| Error::client("Cannot read pairing response"))?)
            .map_err(|_| Error::client("Invalid pairing response"))?;
    let token = grant["token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::client("Native pairing did not return a token"))?
        .to_owned();
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = if path.exists() {
        // Read-only protected ACLs are intentional; remove only our obsolete credential.
        fs::remove_file(&path)?;
        options.open(&path)?
    } else {
        options.open(&path)?
    };
    // Protect the empty file before writing any secret (also on Windows).
    restrict(&path)?;
    file.write_all(
        serde_json::to_string(&Credential { url: url.to_owned(), token: token.clone() }).unwrap().as_bytes(),
    )?;
    file.sync_all()?;
    eprintln!("{}; saved CLI credential for reuse.", if local { "Logged in locally" } else { "Paired as CLI" });
    Ok(token)
}

/// Wait until no other command is signing in. One that asks for a pairing code holds the lock until it gets the code.
async fn pairing_lock(path: &Path) -> Result<fs::File> {
    use tokio::time::Instant;
    // A persistent lock file avoids unlink/recreate races. The OS unlocks it on exit.
    let lock = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    let start = Instant::now();
    let mut told = false;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
            Err(fs::TryLockError::WouldBlock) if start.elapsed() >= Duration::from_secs(60) => {
                return Err(Error::client("Another harness command is still waiting for its pairing code"));
            }
            Err(fs::TryLockError::WouldBlock) => {}
        }
        // A local sign-in takes a moment only.
        if !told && start.elapsed() >= Duration::from_secs(2) {
            told = true;
            eprintln!("Waiting for another harness command that is signing in...");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn restrict(credential: &Path) -> Result<()> {
    harness_process::restrict_to_user(credential, Access::Read)
        .map_err(|e| Error::client(format!("Cannot protect {}: {e}", credential.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_command_does_not_wait_for_ever_for_the_pairing_of_another_one() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("cli-token.pair-lock");
        let first = pairing_lock(&path).await.unwrap();
        let start = tokio::time::Instant::now();
        assert!(pairing_lock(&path).await.unwrap_err().to_string().contains("pairing code"));
        assert!(start.elapsed() < Duration::from_secs(61));
        drop(first);
        pairing_lock(&path).await.unwrap();
    }
}
