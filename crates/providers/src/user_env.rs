//! API keys in environment variables.
//!
//! A process has the variables from the time of its start. Windows also keeps those of the user in the registry, where a key
//! counts that was saved or deleted since then. Other systems have no such place.

use std::{env, io};

/// Why a key is still there.
#[derive(Debug, thiserror::Error)]
pub enum DeleteKeyError {
    #[error("{0:?} is not the name of a variable")]
    Name(String),
    /// Whoever started Harness set it. It would be back after the next start.
    #[error("{0} is set in the environment that Harness was started with")]
    Inherited(String),
    #[error("{0} cannot be deleted: {1}")]
    System(String, io::Error),
}

/// The key in a variable: the one that the user has saved, else the one from the start of this process.
pub fn key(name: &str) -> Option<String> {
    THE_USER.key(name)
}

/// The variables `prefix`, `prefix_2` ... `prefix_32` that hold a key.
pub fn key_names(prefix: &str) -> Vec<String> {
    numbered(prefix).into_iter().filter(|name| key(name).is_some()).collect()
}

/// Deletes a key that the user has saved, for this process too.
pub fn delete_key(name: &str) -> Result<(), DeleteKeyError> {
    THE_USER.delete_key(name)
}

/// The keys that the user has saved in the variables of [`key_names`].
pub(crate) fn saved_keys(prefix: &str) -> Vec<String> {
    numbered(prefix).into_iter().filter_map(|name| THE_USER.get(&name)).collect()
}

/// The keys that this process has in the variables of [`key_names`].
pub(crate) fn process_keys(prefix: &str) -> Vec<String> {
    numbered(prefix).into_iter().filter_map(|name| of_the_process(&name)).collect()
}

fn numbered(prefix: &str) -> Vec<String> {
    if prefix.is_empty() {
        return Vec::new();
    }
    std::iter::once(prefix.to_owned()).chain((2..=32).map(|i| format!("{prefix}_{i}"))).collect()
}

fn of_the_process(name: &str) -> Option<String> {
    env::var(name).ok().filter(|key| !key.trim().is_empty())
}

/// Where the variables of the user are saved: a key below `HKEY_CURRENT_USER`. A test has one of its own.
struct Saved(#[cfg_attr(not(windows), allow(dead_code))] &'static str);

const THE_USER: Saved = Saved("Environment");

impl Saved {
    fn key(&self, name: &str) -> Option<String> {
        self.get(name).or_else(|| of_the_process(name))
    }

    fn delete_key(&self, name: &str) -> Result<(), DeleteKeyError> {
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return Err(DeleteKeyError::Name(name.into()));
        }
        if self.delete(name).map_err(|e| DeleteKeyError::System(name.into(), e))? {
            // Here other threads can read variables meanwhile. On Unix they must not, but nothing is saved there.
            #[cfg(windows)]
            env::remove_var(name);
        } else if of_the_process(name).is_some() {
            return Err(DeleteKeyError::Inherited(name.into()));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
impl Saved {
    fn get(&self, _: &str) -> Option<String> {
        None
    }

    fn delete(&self, _: &str) -> io::Result<bool> {
        Ok(false)
    }
}

#[cfg(windows)]
mod registry {
    use std::{io, ptr::null_mut};

    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS},
        System::Registry::{RegDeleteKeyValueW, RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ},
        UI::WindowsAndMessaging::{SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE},
    };

    use super::{Saved, THE_USER};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    impl Saved {
        pub(super) fn get(&self, name: &str) -> Option<String> {
            let (path, name) = (wide(self.0), wide(name));
            let mut text = vec![0u16; 256];
            loop {
                let mut bytes = (text.len() * 2) as u32;
                // Values with other variables in them are expanded.
                // SAFETY: the names end with a zero and `text` has room for `bytes` bytes.
                let result = unsafe {
                    RegGetValueW(
                        HKEY_CURRENT_USER,
                        path.as_ptr(),
                        name.as_ptr(),
                        RRF_RT_REG_SZ,
                        null_mut(),
                        text.as_mut_ptr().cast(),
                        &mut bytes,
                    )
                };
                match result {
                    ERROR_SUCCESS => break,
                    ERROR_MORE_DATA => text.resize(text.len().max(bytes as usize / 2) * 2, 0),
                    _ => return None,
                }
            }
            let text = String::from_utf16_lossy(text.split(|unit| *unit == 0).next()?);
            Some(text).filter(|text| !text.trim().is_empty())
        }

        /// Whether the variable was there.
        pub(super) fn delete(&self, name: &str) -> io::Result<bool> {
            // SAFETY: the names end with a zero.
            match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(self.0).as_ptr(), wide(name).as_ptr()) } {
                ERROR_SUCCESS if self.0 == THE_USER.0 => tell_other_programs(),
                ERROR_SUCCESS => {}
                ERROR_FILE_NOT_FOUND => return Ok(false),
                error => return Err(io::Error::from_raw_os_error(error as i32)),
            }
            Ok(true)
        }
    }

    /// Explorer reads the variables again, so that the programs it starts from now on have the new ones.
    fn tell_other_programs() {
        let area = wide("Environment");
        // SAFETY: `area` ends with a zero and lives until every window has answered or its second is over.
        unsafe {
            let area = area.as_ptr() as isize;
            SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, area, SMTO_ABORTIFHUNG, 1000, null_mut());
        }
    }

    #[cfg(test)]
    impl Saved {
        pub(super) fn set(&self, name: &str, text: &str, kind: u32) {
            use windows_sys::Win32::System::Registry::RegSetKeyValueW;
            let value = wide(text);
            let (path, name) = (wide(self.0), wide(name));
            // SAFETY: the names and the value end with a zero.
            let result = unsafe {
                let bytes = (value.len() * 2) as u32;
                RegSetKeyValueW(HKEY_CURRENT_USER, path.as_ptr(), name.as_ptr(), kind, value.as_ptr().cast(), bytes)
            };
            assert_eq!(result, ERROR_SUCCESS);
        }

        pub(super) fn remove_all(&self) {
            use windows_sys::Win32::System::Registry::RegDeleteTreeW;
            // SAFETY: the name ends with a zero.
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(self.0).as_ptr()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_of_the_process_counts_when_the_user_has_saved_none() {
        const NAME: &str = "HARNESS_USER_ENV_TEST_INHERITED";
        env::set_var(NAME, "inherited");
        env::set_var(format!("{NAME}_3"), "third");
        env::set_var(format!("{NAME}_4"), "  ");
        assert_eq!(key(NAME).as_deref(), Some("inherited"));
        assert_eq!(key_names(NAME), [NAME, "HARNESS_USER_ENV_TEST_INHERITED_3"]);
        assert_eq!((process_keys(NAME), saved_keys(NAME)), (vec!["inherited".into(), "third".into()], Vec::new()));
        assert!(key_names("").is_empty() && key("").is_none());

        let error = delete_key(NAME).unwrap_err();
        assert!(matches!(&error, DeleteKeyError::Inherited(name) if name == NAME), "{error}");
        assert_eq!(env::var(NAME).as_deref(), Ok("inherited"));
        assert!(delete_key("HARNESS_USER_ENV_TEST_ABSENT").is_ok());
        assert!(matches!(delete_key("A=B"), Err(DeleteKeyError::Name(_))));
    }

    #[cfg(windows)]
    #[test]
    fn a_saved_key_wins_over_the_inherited_one_until_it_is_deleted() {
        use windows_sys::Win32::System::Registry::{REG_EXPAND_SZ, REG_SZ};
        const NAME: &str = "HARNESS_USER_ENV_TEST_SAVED";
        let path = format!("Software\\Harness-test-{}", std::process::id());
        struct Remove(Saved);
        impl Drop for Remove {
            fn drop(&mut self) {
                self.0.remove_all();
            }
        }
        let user = Remove(Saved(path.leak()));
        env::set_var(NAME, "inherited");
        assert_eq!(user.0.key(NAME).as_deref(), Some("inherited"));
        let long = "k".repeat(3000);
        for saved in ["first", "second", &long] {
            user.0.set(NAME, saved, REG_SZ);
            assert_eq!(user.0.key(NAME).as_deref(), Some(saved));
        }
        env::set_var("HARNESS_USER_ENV_TEST_PART", "part");
        user.0.set(NAME, "a %HARNESS_USER_ENV_TEST_PART%", REG_EXPAND_SZ);
        assert_eq!(user.0.key(NAME).as_deref(), Some("a part"));

        user.0.delete_key(NAME).unwrap();
        assert_eq!(user.0.key(NAME), None, "neither in the registry nor in this process");
    }
}
