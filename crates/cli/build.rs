use std::path::PathBuf;

fn git(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn write_if_changed(path: &PathBuf, content: &str) {
    if std::fs::read_to_string(path).ok().as_deref() == Some(content) {
        return;
    }
    std::fs::write(path, content).expect("write build_commit.txt");
}

fn main() {
    println!("cargo:rerun-if-env-changed=HARNESS_BUILD_COMMIT_OVERRIDE");
    println!("cargo:rerun-if-changed=build.rs");

    let out_file =
        PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("build_commit.txt");

    if let Ok(override_commit) = std::env::var("HARNESS_BUILD_COMMIT_OVERRIDE") {
        let trimmed = override_commit.trim();
        if !trimmed.is_empty() {
            write_if_changed(&out_file, trimmed);
            return;
        }
    }

    let mut revision = git(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".into());
    if git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty()) {
        revision.push_str("-dirty");
    }
    write_if_changed(&out_file, &revision);
    for name in [Some("HEAD".to_owned()), git(&["symbolic-ref", "-q", "HEAD"])]
        .into_iter()
        .flatten()
    {
        if let Some(p) = git(&["rev-parse", "--git-path", &name]) {
            let path = PathBuf::from(p);
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}
