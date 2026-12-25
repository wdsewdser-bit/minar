//! Opens a page in the default browser of the user.

use std::{io, process::Stdio};

/// The page of this computer that signs in with a one-time token.
pub fn local_url(port: u16, token: &str) -> io::Result<String> {
    if port == 0 || token.len() != 64 || !token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid local login"));
    }
    Ok(format!("http://127.0.0.1:{port}/#local={token}"))
}

/// Hands `url` to the default browser: one argument of a program, never through a shell.
/// Only https pages and pages of this computer are opened.
pub fn open(url: &str) -> io::Result<()> {
    let url = openable(url)?;
    let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let system = System {
        name: std::env::consts::OS,
        wsl: set("WSL_DISTRO_NAME"),
        display: set("DISPLAY") || set("WAYLAND_DISPLAY"),
    };
    let mut failure = io::Error::new(io::ErrorKind::NotFound, "no graphical session");
    for (program, args) in launchers(&system, &url) {
        let started = harness_process::command(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match started {
            Ok(mut child) => {
                // On Unix a child nobody waits for stays a zombie as long as the server runs.
                std::thread::spawn(move || child.wait());
                return Ok(());
            }
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

fn openable(url: &str) -> io::Result<String> {
    let refused = || io::Error::new(io::ErrorKind::InvalidInput, "not a page to open in a browser");
    let parsed = reqwest::Url::parse(url).map_err(|_| refused())?;
    let this_computer = parsed.scheme() == "http" && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"));
    if parsed.scheme() == "https" || this_computer {
        Ok(parsed.into())
    } else {
        Err(refused())
    }
}

struct System {
    name: &'static str,
    wsl: bool,
    display: bool,
}

/// Programs that open `url`, best first; none on a server without a screen.
fn launchers(system: &System, url: &str) -> Vec<(&'static str, Vec<String>)> {
    let page = || vec![url.to_owned()];
    // explorer.exe would take an address with a fragment for a folder.
    let windows = || ("rundll32.exe", vec!["url.dll,FileProtocolHandler".to_owned(), url.to_owned()]);
    match system.name {
        "windows" => vec![windows()],
        "macos" => vec![("open", page())],
        _ => {
            let mut programs = Vec::new();
            // In WSL the browser of the user runs on the Windows side.
            if system.wsl {
                programs.extend([("wslview", page()), windows()]);
            }
            if system.display {
                programs.push(("xdg-open", page()));
            }
            programs
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_local_page_takes_only_a_port_and_a_token() {
        let token = "a".repeat(64);
        assert_eq!(local_url(8787, &token).unwrap(), format!("http://127.0.0.1:8787/#local={token}"));
        for bad in ["&calc".to_owned(), "a".repeat(63), format!("{}&", "a".repeat(63))] {
            assert!(local_url(8787, &bad).is_err());
        }
        assert!(local_url(0, &token).is_err());
    }

    #[test]
    fn only_https_pages_and_pages_of_this_computer_are_opened() {
        let local = local_url(8787, &"b".repeat(64)).unwrap();
        assert_eq!(openable(&local).unwrap(), local);
        let sign_in = "https://auth.example.com/authorize?client=a&scope=b%20c";
        assert_eq!(openable(sign_in).unwrap(), sign_in);
        for bad in ["http://example.com/", "file:///etc/passwd", "calc.exe", "javascript:alert(1)", ""] {
            assert!(openable(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_system_uses_its_own_way_to_the_default_browser() {
        let programs = |name, wsl, display| {
            let system = System { name, wsl, display };
            let found = launchers(&system, "https://example.com/?a=1&b=2");
            assert!(found.iter().all(|(_, args)| args.last().unwrap() == "https://example.com/?a=1&b=2"));
            found.into_iter().map(|(program, _)| program).collect::<Vec<_>>()
        };
        assert_eq!(programs("windows", false, false), ["rundll32.exe"]);
        assert_eq!(programs("macos", false, false), ["open"]);
        assert_eq!(programs("linux", false, true), ["xdg-open"]);
        assert_eq!(programs("linux", true, false), ["wslview", "rundll32.exe"]);
        assert!(programs("linux", false, false).is_empty());
    }
}
