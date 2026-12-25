//! `harness ops`: lists, cleans and rolls back the releases that the deployment scripts for Windows made.
//! Which releases stay and how a rollback works is only in these scripts.

use crate::{CliResult, Usage};
use std::{path::PathBuf, process::Command};

const HELP: &str = "harness ops list [--keep N]
harness ops clean [--keep N] [--yes]  (preview unless --yes)
harness ops rollback COMMIT
Options: --repo PATH (default: current checkout), --home PATH, --release-root PATH, --port PORT";

fn usage() -> Usage {
    Usage(HELP.into())
}

pub(super) fn entry(args: Vec<String>) -> CliResult {
    if !cfg!(windows) {
        return Err("harness ops works on Windows only; on this system install.sh updates and removes Minar".into());
    }
    let mut args = args.into_iter();
    let action = args.next().unwrap_or_default();
    if matches!(action.as_str(), "" | "--help" | "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let rollback = action == "rollback";
    let mut flags = Vec::new();
    let script = match action.as_str() {
        "rollback" => {
            let hash = args.next().ok_or_else(usage)?;
            if !(7..=40).contains(&hash.len()) || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err(usage().into());
            }
            flags.extend([hash, "-Rollback".into(), "-StagedRollback".into()]);
            "deploy.ps1"
        }
        "list" | "clean" => {
            flags.push("-ReleasesOnly".into());
            "disk-check.ps1"
        }
        _ => return Err(usage().into()),
    };
    let mut repo = std::env::current_dir()?;
    let mut yes = false;
    while let Some(key) = args.next() {
        if key == "--yes" && action == "clean" {
            yes = true;
            continue;
        }
        let value = args.next().ok_or_else(usage)?;
        if value.starts_with('-') {
            return Err(usage().into());
        }
        let flag = match key.as_str() {
            "--repo" => {
                repo = PathBuf::from(value);
                continue;
            }
            "--home" => "-HarnessHome",
            "--port" => "-Port",
            "--keep" if !rollback => "-KeepLatest",
            "--release-root" if rollback => "-ReleaseRoot",
            "--release-root" => "-ReleasesDir",
            _ => return Err(usage().into()),
        };
        flags.extend([flag.into(), value]);
    }
    if action == "clean" {
        flags.push("-Clean".into());
        if !yes {
            flags.push("-WhatIf".into());
        }
    }
    let script = repo.join("scripts").join(script);
    if !script.is_file() {
        return Err("Run in the minar checkout or pass --repo PATH".into());
    }
    // Inherit the console; capturing deploy.ps1 output can wait on the service forever.
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(script)
        .args(flags)
        .status()?;
    if !status.success() {
        return Err(format!("ops {action} failed: {status}").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_command_starts_no_script() {
        let wrong = [
            &["frob"][..],
            &["rollback"],
            &["rollback", "not-a-commit"],
            &["list", "--yes"],
            &["clean", "--keep"],
            &["clean", "--keep", "--yes"],
        ];
        for args in wrong {
            let error = entry(args.iter().map(|arg| (*arg).to_owned()).collect()).unwrap_err();
            if cfg!(windows) {
                assert!(error.is::<Usage>(), "{args:?}: {error}");
            } else {
                assert!(error.to_string().contains("install.sh"), "{args:?}: {error}");
            }
        }
    }
}
