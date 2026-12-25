//! What a command did to the workspace and what a test run in it counted (feature `receipt_facts`).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::exec::combine_streams;
use crate::files::{compute_blake3, is_skipped_dir};
use crate::output_summary::parse_pytest_detailed;
use crate::ToolsError;

/// A file that a command created, changed or removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChangeFact {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_blake3: Option<String>,
}

/// The source files of a workspace: path with "/" and hash of the content.
pub(crate) type WorkspaceSnapshot = BTreeMap<String, String>;

/// Takes the snapshots before and after a command; the second one reads only the files that look changed.
#[derive(Default)]
pub struct WorkspaceScan {
    hashes: BTreeMap<String, (u64, SystemTime, Option<SystemTime>, String)>,
}

impl WorkspaceScan {
    pub fn snapshot(&mut self, root: &Path) -> Result<WorkspaceSnapshot, ToolsError> {
        let mut files = WorkspaceSnapshot::new();
        self.add_dir(root, "", &mut files)?;
        Ok(files)
    }

    fn add_dir(&mut self, dir: &Path, prefix: &str, files: &mut WorkspaceSnapshot) -> Result<(), ToolsError> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_generated(&name) {
                continue;
            }
            let path = format!("{prefix}{name}");
            let meta = entry.metadata()?;
            if meta.is_dir() {
                self.add_dir(&entry.path(), &format!("{path}/"), files)?;
            } else if meta.is_file() {
                let changed = meta.modified().ok();
                let created = meta.created().ok();
                if let Some((size, stamp, birth, hash)) = self.hashes.get(&path) {
                    if *size == meta.len() && Some(*stamp) == changed && *birth == created {
                        files.insert(path, hash.clone());
                        continue;
                    }
                }
                let hash = compute_blake3(&fs::read(entry.path())?).0;
                if let Some(stamp) = changed {
                    self.hashes.insert(path.clone(), (meta.len(), stamp, created, hash.clone()));
                }
                files.insert(path, hash);
            }
        }
        Ok(())
    }
}

/// Caches, build output and other by-products say nothing about the work itself.
fn is_generated(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    is_skipped_dir(&name)
        || matches!(name.as_str(), ".pytest_cache" | "__pycache__" | "venv" | ".mypy_cache" | ".ruff_cache" | ".tox")
        || [".pyc", ".pyo", ".tmp", ".coverage"].iter().any(|end| name.ends_with(end))
}

pub fn changed_files(before: &WorkspaceSnapshot, after: &WorkspaceSnapshot) -> Vec<FileChangeFact> {
    let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    paths
        .into_iter()
        .filter(|path| before.get(*path) != after.get(*path))
        .map(|path| FileChangeFact {
            path: path.clone(),
            before_blake3: before.get(path).cloned(),
            after_blake3: after.get(path).cloned(),
        })
        .collect()
}

/// Adds `receipt_facts` to the result of a command. The counts come from the whole output, which the result itself
/// may show in part only.
pub(crate) fn project_receipt_facts_for_tool<'a>(tool: &str, raw: &Value, current: Cow<'a, Value>) -> Cow<'a, Value> {
    if !matches!(tool, "bash" | "h.bash") || !raw.is_object() {
        return current;
    }
    let output = match (raw["stdout"].as_str(), raw["stderr"].as_str()) {
        (Some(out), Some(err)) => Cow::Owned(combine_streams(out, err)),
        _ => Cow::Borrowed(raw["output"].as_str().unwrap_or_default()),
    };
    let exit_code = raw["exit_code"].as_i64().map(|code| code as i32);
    let mut run = json!({ "status": raw["status"], "exit_code": exit_code });
    if let Some(tests) = parse_pytest_detailed(&output, exit_code, false) {
        run["counts"] = json!(tests.counts);
    }
    let mut facts = json!({ "verified_coverage": [run] });
    let mut owned = current.into_owned();
    if let Some(result) = owned.as_object_mut() {
        if let Some(changes) = result.remove("file_changes") {
            facts["file_changes"] = changes;
        }
        result.insert("receipt_facts".to_owned(), facts);
    }
    Cow::Owned(owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_told_the_source_files_it_changed_and_not_its_by_products() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("src/changed.py", "one");
        write("src/removed.py", "gone");
        write("src/same.py", "same");
        let mut scan = WorkspaceScan::default();
        let before = scan.snapshot(dir.path()).unwrap();
        write("src/changed.py", "two!");
        write("src/new.py", "new");
        write(".pytest_cache/CACHEDIR.TAG", "cache");
        write("src/__pycache__/changed.pyc", "code");
        fs::remove_file(dir.path().join("src/removed.py")).unwrap();
        let after = scan.snapshot(dir.path()).unwrap();

        let hash = |text: &str| Some(compute_blake3(text.as_bytes()).0);
        let change = |path: &str, before_blake3, after_blake3| FileChangeFact {
            path: path.to_owned(),
            before_blake3,
            after_blake3,
        };
        assert_eq!(
            changed_files(&before, &after),
            [
                change("src/changed.py", hash("one"), hash("two!")),
                change("src/new.py", None, hash("new")),
                change("src/removed.py", hash("gone"), None),
            ]
        );

        // A file with the same size and the same times is not read again.
        let same = dir.path().join("src/same.py");
        let time = fs::metadata(&same).unwrap().modified().unwrap();
        write("src/same.py", "emas");
        fs::File::options().write(true).open(&same).unwrap().set_modified(time).unwrap();
        assert_eq!(scan.snapshot(dir.path()).unwrap(), after);
    }
}
