//! An optional per-brain web overlay. A full launch always starts with the
//! immutable release's own web/dist, even when rolling back to a used release.
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct WebOverlay {
    pub id: String,
    pub root: PathBuf,
}

impl WebOverlay {
    pub fn new(home: &Path, port: u16) -> crate::Result<Self> {
        let mut bytes = [0u8; 16];
        getrandom::getrandom(&mut bytes).map_err(|_| crate::Error::internal())?;
        let id = format!("{:032x}", u128::from_le_bytes(bytes));
        let root = home.join("web-only").join(port.to_string()).join(&id);
        Ok(Self { id, root })
    }

    /// The build that the overlay points to. Reads files: only on a blocking thread.
    pub fn current_dist(&self) -> Option<PathBuf> {
        let pointer = std::fs::read_to_string(self.root.join("current")).ok()?;
        let commit = pointer.trim();
        if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let dist = self.root.join("builds").join(commit);
        dist.join("index.html").is_file().then_some(dist)
    }
}

/// The commit that a build was made from. Reads a file: only on a blocking thread.
pub fn build_commit(dist: &Path) -> Option<String> {
    let marker = std::fs::read(dist.join("build-info.json")).ok()?;
    let parsed: serde_json::Value = serde_json::from_slice(&marker).ok()?;
    Some(parsed["web_commit"].as_str()?.to_owned())
}

/// Resolve only inside the chosen tree (including gzip lookups by the caller).
pub async fn asset_in(dist: &Path, rel: &Path) -> Option<(PathBuf, PathBuf)> {
    let base = tokio::fs::canonicalize(dist).await.ok()?;
    let candidate = tokio::fs::canonicalize(base.join(rel)).await.ok()?;
    if !candidate.starts_with(&base) || !tokio::fs::metadata(&candidate).await.ok()?.is_file() {
        return None;
    }
    Some((base, candidate))
}
