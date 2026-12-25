//! The Node.js that runs the bridges and the runners.

use std::{ffi::OsString, path::PathBuf};

/// `HARNESS_NODE_BIN`, else `node` on `PATH`.
pub fn node_bin() -> PathBuf {
    node_bin_in(std::env::var_os("HARNESS_NODE_BIN"))
}

fn node_bin_in(given: Option<OsString>) -> PathBuf {
    let given = given.filter(|bin| !bin.to_string_lossy().trim().is_empty());
    match given.as_ref().and_then(|bin| bin.to_str()) {
        Some(bin) => bin.trim().into(),
        None => given.unwrap_or_else(|| "node".into()).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_given_program_replaces_the_one_on_the_path() {
        for (given, expected) in
            [(None, "node"), (Some("  "), "node"), (Some(" /opt/node/bin/node "), "/opt/node/bin/node")]
        {
            assert_eq!(node_bin_in(given.map(Into::into)), PathBuf::from(expected));
        }
    }
}
