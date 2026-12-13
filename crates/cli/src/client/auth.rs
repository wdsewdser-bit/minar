//! Automatic local login or remote native pairing; persist an origin-bound credential, never read the master key.
use super::{Error, Input, Result};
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
        return Err(Error::usage(
            "--url must be an http(s) origin without credentials, path, query or fragment",
        ));
    }
    if url.scheme() == "http"
        && !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    {
        eprintln!(
            "Warning: remote HTTP exposes pairing codes and tokens; use a trusted tunnel/HTTPS."
        );
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}
pub fn transport_url(url: &str) -> String {
    // serve currently binds IPv4 loopback; the IPv6 loopback alias denotes the same local daemon.
    url.replace("[::1]", "127.0.0.1")
}
pub fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .is_some_and(|url| matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
}
pub async fn credential(url: &str, input: &mut Input, renew: bool) -> Result<String> {
    let path = token_path()?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    // Serialize first pairing, so concurrent CLI invocations cannot create duplicate devices.
    let lock_path = path.with_extension("pair-lock");
    let _lock = fs::OpenOptions::new()
        .read(true).write(true).create(true).truncate(false).open(lock_path)?;
    // A persistent lock file avoids unlink/recreate races. The OS unlocks it on exit.
    loop {
        match _lock.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    if path.exists() {
        secure_path(&path, false)?;
        match serde_json::from_str::<Credential>(&fs::read_to_string(&path)?) {
            Ok(saved) => {
                if saved.url != url && !is_loopback(url) {
                    return Err(Error::client("Saved credential belongs to another URL; use a separate HARNESS_CLI_TOKEN_FILE"));
                }
                if saved.url == url && !renew {
                    return Ok(saved.token);
                }
            }
            Err(_) if is_loopback(url) => {} // Interrupted local credential writes recover without user input.
            Err(_) => {
                return Err(Error::client(
                    "Invalid credential file; move it aside to pair again",
                ))
            }
        }
    }
    let local = is_loopback(url);
    let code = if local {
        String::new()
    } else {
        eprintln!(
            "First use: generate a device pairing code in the logged-in web UI. Device name: CLI."
        );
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
        .post(format!(
            "{}/auth/{}",
            transport_url(url),
            if local { "local/cli" } else { "pair/consume" }
        ))
        .header("Content-Type", "application/json")
        .body(if local {
            "{}".into()
        } else {
            json!({"code_or_token":code.trim(),"label":"CLI","client_kind":"native"}).to_string()
        })
        .send()
        .await
        .map_err(|_| {
            Error::client(if local {
                "Local login connection failed"
            } else {
                "Pairing connection failed"
            })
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
    let grant: serde_json::Value = serde_json::from_str(
        &response
            .text()
            .await
            .map_err(|_| Error::client("Cannot read pairing response"))?,
    )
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
    secure_path(&path, false)?;
    file.write_all(
        serde_json::to_string(&Credential {
            url: url.to_owned(),
            token: token.clone(),
        })
        .unwrap()
        .as_bytes(),
    )?;
    file.sync_all()?;
    eprintln!(
        "{}; saved CLI credential for reuse.",
        if local {
            "Logged in locally"
        } else {
            "Paired as CLI"
        }
    );
    Ok(token)
}
#[cfg(unix)]
fn secure_path(path: &Path, _directory: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}
#[cfg(windows)]
fn secure_path(path: &Path, directory: bool) -> Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, LocalFree},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            },
            GetTokenInformation, SetFileSecurityW, TokenUser, DACL_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    // 所有权限定的受保护 DACL，移除继承 / Protected owner-only DACL, no inherited grants.
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(Error::client("Cannot protect credential ACL"));
        }
        let mut needed = 0;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
        let mut data = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            data.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return Err(Error::client("Cannot protect credential ACL"));
        }
        let user = &*(data.as_ptr().cast::<TOKEN_USER>());
        let mut sid = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid) == 0 {
            return Err(Error::client("Cannot protect credential ACL"));
        }
        let mut len = 0;
        while *sid.add(len) != 0 {
            len += 1;
        }
        let sid_text = String::from_utf16_lossy(std::slice::from_raw_parts(sid, len));
        LocalFree(sid.cast());
        let rights = if directory { "OICI;FA" } else { ";FR" };
        let sddl: Vec<u16> = format!("D:P(A;{rights};;;{sid_text})")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut sd = ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut sd,
            ptr::null_mut(),
        ) == 0
        {
            return Err(Error::client("Cannot protect credential ACL"));
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = SetFileSecurityW(
            wide.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            sd,
        );
        LocalFree(sd);
        if ok == 0 {
            return Err(Error::client("Cannot protect credential ACL"));
        }
        Ok(())
    }
}
