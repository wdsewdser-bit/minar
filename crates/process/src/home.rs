//! The home directory of the user and of this Harness instance.

use std::{ffi::OsString, path::PathBuf};

/// The home directory of the user. On Unix the user database answers when `HOME` is not set.
pub fn user_home() -> Option<PathBuf> {
    user_home_in(|name| std::env::var_os(name)).or_else(std::env::home_dir)
}

/// The directory of this Harness instance: `HARNESS_HOME`, else `~/.harness`.
pub fn harness_home() -> Option<PathBuf> {
    harness_home_in(|name| std::env::var_os(name)).or_else(|| Some(user_home()?.join(".harness")))
}

/// `USERPROFILE` does not count on Unix: a WSL shell can pass on the one of Windows, and the server would then open the
/// database of the Windows user.
const HOME_VARIABLES: &[&str] = if cfg!(windows) { &["USERPROFILE", "HOME"] } else { &["HOME"] };

/// `user_home` with `var` as the environment.
pub fn user_home_in(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    HOME_VARIABLES.iter().find_map(|name| var(name).filter(|value| !value.is_empty())).map(PathBuf::from)
}

/// `harness_home` with `var` as the environment.
pub fn harness_home_in(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    match var("HARNESS_HOME").filter(|home| !home.is_empty()) {
        Some(home) => Some(home.into()),
        None => Some(user_home_in(var)?.join(".harness")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_instance_with_its_own_home_never_uses_the_one_of_the_user() {
        let home = |vars: &[(&str, &str)]| {
            harness_home_in(|name| vars.iter().find(|(key, _)| *key == name).map(|(_, value)| value.into()))
        };
        assert_eq!(home(&[("HARNESS_HOME", "own"), ("HOME", "user")]), Some("own".into()));
        assert_eq!(home(&[("HARNESS_HOME", ""), ("HOME", "user")]), Some(PathBuf::from("user").join(".harness")));
        let both = home(&[("USERPROFILE", "windows"), ("HOME", "unix")]);
        assert_eq!(both, Some(PathBuf::from(if cfg!(windows) { "windows" } else { "unix" }).join(".harness")));
        assert_eq!(home(&[]), None);
    }
}
