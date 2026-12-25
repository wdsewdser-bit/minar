//! Files that ship with the program: the web pages, the bridge scripts, the run_code runner.
//!
//! They are taken from beside the running executable, never from the current directory. `harness` starts its server
//! wherever the user happens to be, and a cloned repository could bring a `bridge/claude/main.mjs` of its own.

use crate::path_for_node;
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// The file or directory `relative` of this installation, if it is there. The path has no symbolic links and no
/// verbatim prefix, so Node accepts it.
///
/// `HARNESS_RESOURCE_DIR` comes first, then the directory of the executable, then the repository above a `target`
/// directory the executable was built into. Debug builds also know the repository they were compiled from; a release
/// build does not, because on another machine anybody could create a directory of that name.
pub fn resource(relative: &str) -> Option<PathBuf> {
    // Resolved once: moving a `current` link to a new version must not hand its scripts to the old server.
    static DIRS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    let dirs = DIRS.get_or_init(|| {
        let given = std::env::var_os("HARNESS_RESOURCE_DIR").map(PathBuf::from);
        #[allow(unused_mut)]
        let mut dirs = resource_dirs(given, std::env::current_exe().ok());
        #[cfg(debug_assertions)]
        dirs.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
        dirs
    });
    find(dirs, relative)
}

/// Where `resource` looks for the installation whose executable is `exe`.
fn resource_dirs(given: Option<PathBuf>, exe: Option<PathBuf>) -> Vec<PathBuf> {
    let exe = exe.map(|exe| without_links(&exe));
    let beside = exe.as_deref().and_then(Path::parent);
    // target/<profile>, target/<triple>/<profile> and, for test programs, target/<profile>/deps.
    let repository = beside
        .and_then(|dir| dir.ancestors().take(3).find(|dir| dir.file_name().is_some_and(|name| name == "target")))
        .and_then(Path::parent)
        .filter(|dir| dir.join("Cargo.toml").is_file());
    // An empty path would be the current directory.
    let given = given.filter(|dir| !dir.as_os_str().is_empty());
    given.into_iter().chain(beside.map(Into::into)).chain(repository.map(Into::into)).collect()
}

fn find(dirs: &[PathBuf], relative: &str) -> Option<PathBuf> {
    dirs.iter().map(|dir| dir.join(relative)).find(|path| path.exists()).map(|path| without_links(&path))
}

fn without_links(path: &Path) -> PathBuf {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    path_for_node(&resolved).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = "bridge/claude/main.mjs";

    fn put(dir: &Path, file: &str) -> PathBuf {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "").unwrap();
        without_links(&path)
    }

    #[test]
    fn an_installation_uses_its_own_files_and_no_others() {
        let root = tempfile::tempdir().unwrap();
        let exe = put(root.path(), "app/harness");
        // Neither the directory above nor any other place counts for an installed program.
        put(root.path(), SCRIPT);
        put(root.path(), "Cargo.toml");
        assert_eq!(find(&resource_dirs(None, Some(exe.clone())), SCRIPT), None);
        let own = put(root.path(), "app/bridge/claude/main.mjs");
        assert_eq!(find(&resource_dirs(None, Some(exe.clone())), SCRIPT), Some(own));
        let given = put(root.path(), "given/bridge/claude/main.mjs");
        assert_eq!(find(&resource_dirs(Some(root.path().join("given")), Some(exe.clone())), SCRIPT), Some(given));
        assert_eq!(resource_dirs(Some(PathBuf::new()), Some(exe.clone())), resource_dirs(None, Some(exe)));
    }

    #[test]
    fn a_build_uses_the_repository_above_its_target_directory() {
        let root = tempfile::tempdir().unwrap();
        let script = put(root.path(), SCRIPT);
        for exe in ["target/debug/harness", "target/x86_64-unknown-linux-gnu/dist/harness", "target/debug/deps/tests"] {
            let exe = put(root.path(), exe);
            assert_eq!(find(&resource_dirs(None, Some(exe.clone())), SCRIPT), None, "{}", exe.display());
            put(root.path(), "Cargo.toml");
            assert_eq!(find(&resource_dirs(None, Some(exe)), SCRIPT).as_ref(), Some(&script));
            std::fs::remove_file(root.path().join("Cargo.toml")).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_the_executable_leads_to_the_files_of_its_installation() {
        let root = tempfile::tempdir().unwrap();
        let exe = put(root.path(), "versions/1/harness");
        let script = put(root.path(), "versions/1/bridge/claude/main.mjs");
        std::fs::create_dir(root.path().join("bin")).unwrap();
        let link = root.path().join("bin/harness");
        std::os::unix::fs::symlink(exe, &link).unwrap();
        assert_eq!(find(&resource_dirs(None, Some(link)), SCRIPT), Some(script));
    }

    #[test]
    fn a_test_program_finds_the_files_of_the_repository() {
        assert!(resource(SCRIPT).is_some_and(|path| path.is_file()));
        assert_eq!(resource("bridge/no-such-file"), None);
    }
}
