//! Writes the commit the program is built from to `OUT_DIR/build_commit.txt`.

use std::path::{Path, PathBuf};

/// Parts of a crate that do not end up in the program.
const NOT_BUILT: [&str; 3] = ["tests", "benches", "examples"];

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git").current_dir(root).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The files the program is made of, relative to the repository.
fn sources(root: &Path) -> Vec<String> {
    let names = |dir: PathBuf| {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries.map(|entry| entry.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>()
    };
    let mut paths = vec!["Cargo.toml".to_owned(), "Cargo.lock".to_owned()];
    for name in names(root.join("crates")) {
        let parts =
            names(root.join("crates").join(&name)).into_iter().filter(|part| !NOT_BUILT.contains(&part.as_str()));
        paths.extend(parts.map(|part| format!("crates/{name}/{part}")));
    }
    paths
}

/// HEAD, with `-dirty` when the sources differ from it. Cargo asks again when one of them or HEAD changes.
fn stamp(root: &Path) -> String {
    let sources = sources(root);
    for path in &sources {
        println!("cargo:rerun-if-changed={}", root.join(path).display());
    }
    // A commit shows in the reflog or in the file of the branch. A file that is not there must not
    // be named: cargo would run this script and link the program again in every build.
    let branch = git(root, &["symbolic-ref", "-q", "HEAD"]);
    for name in ["HEAD", "logs/HEAD", "packed-refs"].into_iter().chain(branch.as_deref()) {
        let path = git(root, &["rev-parse", "--git-path", name]).map(|path| root.join(path));
        if let Some(path) = path.filter(|path| path.exists()) {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    let Some(commit) = git(root, &["rev-parse", "HEAD"]) else { return "unknown".into() };
    let mut status = vec!["--no-optional-locks", "status", "--porcelain", "--untracked-files=no", "--"];
    status.extend(sources.iter().map(String::as_str));
    let dirty = git(root, &status).is_some_and(|changes| !changes.is_empty());
    if dirty {
        format!("{commit}-dirty")
    } else {
        commit
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=HARNESS_BUILD_COMMIT_OVERRIDE");
    println!("cargo:rerun-if-changed=build.rs");
    let given = std::env::var("HARNESS_BUILD_COMMIT_OVERRIDE").unwrap_or_default();
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR")).join("../..");
    let stamp = if given.trim().is_empty() { stamp(&root) } else { given.trim().to_owned() };
    let file = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("build_commit.txt");
    std::fs::write(file, stamp).expect("write build_commit.txt");
}
