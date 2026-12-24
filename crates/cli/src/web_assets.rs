use std::path::{Path, PathBuf};
/// Explicit packaged assets win; developer fallback is the build's own repository, never CWD.
pub fn default_dist(exe: &Path, repo: &Path) -> PathBuf {
    let packaged = exe.parent().unwrap_or_else(|| Path::new(".")).join("web/dist");
    if packaged.join("index.html").is_file() {
        packaged
    } else {
        repo.join("web/dist")
    }
}
pub fn resolve_default_dist() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let path = default_dist(&exe, &repo);
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}
#[test]
fn default_assets_ignore_launch_directory_and_prefer_packaged_assets() {
    let root = tempfile::tempdir().unwrap();
    let exe = root.path().join("bin/harness.exe");
    let repo = root.path().join("repo");
    assert_eq!(default_dist(&exe, &repo), repo.join("web/dist"));
    std::fs::create_dir_all(exe.parent().unwrap().join("web/dist")).unwrap();
    std::fs::write(exe.parent().unwrap().join("web/dist/index.html"), "packaged").unwrap();
    assert_eq!(default_dist(&exe, &repo), exe.parent().unwrap().join("web/dist"));
}
