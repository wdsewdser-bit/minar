//! The files the session worked on last.

use harness_context::HotFileEntry;

use super::TowerEngine;

/// Paths with equal keys are one hot file. The live merge, event replay and the `file_workset` rows share it.
pub(crate) fn hot_file_path_key(path_display: &str) -> String {
    path_key(path_display, cfg!(windows))
}

/// Elsewhere `Makefile` and `makefile` are two files.
fn path_key(path: &str, ignore_case: bool) -> String {
    let path = path.replace('\\', "/");
    if ignore_case {
        path.to_lowercase()
    } else {
        path
    }
}

impl TowerEngine {
    /// Adds or updates a file and keeps its pin. The only place that merges: table row and event take the returned entry
    /// as it is.
    pub fn merge_hot_file_entry(hot_files: &mut Vec<HotFileEntry>, mut file: HotFileEntry) -> HotFileEntry {
        let target_key = hot_file_path_key(&file.path_display);
        if let Some(existing) = hot_files.iter_mut().find(|f| hot_file_path_key(&f.path_display) == target_key) {
            file.is_pinned = file.is_pinned || existing.is_pinned;
            *existing = file.clone();
            file
        } else {
            hot_files.push(file.clone());
            file
        }
    }

    /// Replay-only: adopt the event payload verbatim; the live actor already performed the merge.
    pub fn apply_hot_file_event(hot_files: &mut Vec<HotFileEntry>, file: HotFileEntry) {
        let target_key = hot_file_path_key(&file.path_display);
        if let Some(existing) = hot_files.iter_mut().find(|f| hot_file_path_key(&f.path_display) == target_key) {
            *existing = file;
        } else {
            hot_files.push(file);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_windows_treats_names_that_differ_in_case_as_one_file() {
        assert_eq!(path_key("Src\\Makefile", true), path_key("src/makefile", true));
        assert_ne!(path_key("Makefile", false), path_key("makefile", false));
        assert_eq!(path_key("src\\Makefile", false), "src/Makefile");
    }
}
