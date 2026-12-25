//! Paths of the tools: always inside the workspace, links included.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, RwLock};

use harness_process::path_for_node;

use super::is_absent;
use crate::ToolsError;

/// Normalized path confined inside workspace root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspacePath {
    pub abs: PathBuf,
    pub display: String,
    pub key: String,
}

#[derive(Clone, Debug)]
enum PathStep {
    Segment(String),
    ParentDir,
}

fn push_steps_reversed(queue: &mut Vec<PathStep>, steps: Vec<PathStep>) {
    for step in steps.into_iter().rev() {
        queue.push(step);
    }
}

fn components_to_steps<'a>(
    comps: impl Iterator<Item = Component<'a>>,
    raw_path: &str,
) -> Result<Vec<PathStep>, ToolsError> {
    let mut steps = Vec::new();
    for comp in comps {
        match comp {
            Component::CurDir => {}
            Component::Normal(os) => {
                steps.push(PathStep::Segment(os.to_string_lossy().into_owned()));
            }
            Component::ParentDir => steps.push(PathStep::ParentDir),
            Component::RootDir | Component::Prefix(_) => {
                return Err(ToolsError::PathEscape { path: raw_path.to_owned(), root: None });
            }
        }
    }
    Ok(steps)
}

fn strip_root_prefix_preserve_steps(path: &Path, base: &Path) -> Option<Vec<PathStep>> {
    let p_comps: Vec<Component<'_>> = path.components().collect();
    let b_comps: Vec<Component<'_>> = base.components().collect();
    if p_comps.len() < b_comps.len() {
        return None;
    }
    for (pc, bc) in p_comps.iter().zip(b_comps.iter()) {
        let ps = pc.as_os_str().to_string_lossy();
        let bs = bc.as_os_str().to_string_lossy();
        let eq = if cfg!(windows) { ps.eq_ignore_ascii_case(&bs) } else { ps == bs };
        if !eq {
            return None;
        }
    }
    let mut steps = Vec::new();
    for comp in &p_comps[b_comps.len()..] {
        match comp {
            Component::CurDir => {}
            Component::Normal(os) => {
                steps.push(PathStep::Segment(os.to_string_lossy().into_owned()));
            }
            Component::ParentDir => steps.push(PathStep::ParentDir),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(steps)
}

/// Resolve user_path inside workspace_root, chasing symlinks (including multi-hop dangling links and physical '..') up to 40 hops.
pub fn resolve_workspace_path(workspace_root: &Path, user_path: &str) -> Result<WorkspacePath, ToolsError> {
    resolve_workspace_path_impl(workspace_root, user_path).map_err(|e| match e {
        ToolsError::PathEscape { path, root: None } => {
            ToolsError::PathEscape { path, root: Some(path_for_node(workspace_root).display().to_string()) }
        }
        other => other,
    })
}

pub(super) fn cached_workspace_roots(workspace_root: &Path) -> Result<(PathBuf, PathBuf), ToolsError> {
    static CACHE: LazyLock<RwLock<HashMap<PathBuf, (PathBuf, PathBuf)>>> =
        LazyLock::new(|| RwLock::new(HashMap::new()));
    if let Ok(guard) = CACHE.read() {
        if let Some(hit) = guard.get(workspace_root) {
            return Ok(hit.clone());
        }
    }
    let root_canon = path_for_node(&fs::canonicalize(workspace_root)?).into_owned();
    let root_lexical = path_for_node(&normalize_lexical(workspace_root)).into_owned();
    let pair = (root_canon, root_lexical);
    if let Ok(mut guard) = CACHE.write() {
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(workspace_root.to_path_buf(), pair.clone());
    }
    Ok(pair)
}

fn resolve_workspace_path_impl(workspace_root: &Path, user_path: &str) -> Result<WorkspacePath, ToolsError> {
    const MAX_SYMLINK_HOPS: usize = 40;

    if user_path.is_empty() || user_path.contains('\0') {
        return Err(ToolsError::InvalidArgument("path must be non-empty and free of NUL bytes".to_owned()));
    }

    let (root_canon, root_lexical) = cached_workspace_roots(workspace_root)?;
    let candidate = Path::new(user_path);

    let initial_steps: Vec<PathStep> = if candidate.is_absolute() {
        let clean_cand = path_for_node(candidate);
        if let Some(steps) = strip_root_prefix_preserve_steps(&clean_cand, &root_canon)
            .or_else(|| strip_root_prefix_preserve_steps(&clean_cand, &root_lexical))
        {
            steps
        } else {
            let norm_candidate = path_for_node(&normalize_lexical(candidate)).into_owned();
            let rel = strip_prefix_case_aware(&norm_candidate, &root_canon)
                .or_else(|()| strip_prefix_case_aware(&norm_candidate, &root_lexical))
                .map_err(|()| ToolsError::PathEscape { path: user_path.to_owned(), root: None })?;
            rel.into_iter().map(PathStep::Segment).collect()
        }
    } else {
        // Preserve ParentDir ('..') until preceding symlink components expand physically.
        components_to_steps(candidate.components(), user_path)?
    };

    let mut cur = root_canon.clone();
    let mut cur_rel: Vec<String> = Vec::new();
    let mut symlink_hops = 0usize;
    let mut queue: Vec<PathStep> = Vec::new();
    push_steps_reversed(&mut queue, initial_steps);

    while let Some(step) = queue.pop() {
        match step {
            PathStep::ParentDir => {
                if cur_rel.pop().is_none() {
                    return Err(ToolsError::PathEscape { path: user_path.to_owned(), root: None });
                }
                cur.pop();
            }
            PathStep::Segment(part) => {
                cur.push(&part);
                cur_rel.push(part);

                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        // Directory junctions of Windows are symbolic links to the standard library, cloud files are not.
                        if meta.is_symlink() {
                            symlink_hops += 1;
                            if symlink_hops > MAX_SYMLINK_HOPS {
                                return Err(ToolsError::PathEscape { path: user_path.to_owned(), root: None });
                            }
                            let link_target = fs::read_link(&cur)?;
                            cur.pop();
                            cur_rel.pop();

                            if link_target.is_absolute() {
                                let clean_target = path_for_node(&link_target);
                                let target_steps = strip_root_prefix_preserve_steps(&clean_target, &root_canon)
                                    .or_else(|| strip_root_prefix_preserve_steps(&clean_target, &root_lexical))
                                    .ok_or_else(|| ToolsError::PathEscape { path: user_path.to_owned(), root: None })?;
                                cur = root_canon.clone();
                                cur_rel.clear();
                                push_steps_reversed(&mut queue, target_steps);
                            } else {
                                let target_steps = components_to_steps(link_target.components(), user_path)?;
                                push_steps_reversed(&mut queue, target_steps);
                            }
                        } else {
                            let canon = path_for_node(&fs::canonicalize(&cur)?).into_owned();
                            let canon_rel = strip_prefix_case_aware(&canon, &root_canon)
                                .map_err(|()| ToolsError::PathEscape { path: user_path.to_owned(), root: None })?;
                            cur = canon;
                            cur_rel = canon_rel;
                        }
                    }
                    // Not there yet: a later '..' and verify_existing_ancestor still check it.
                    Err(err) if is_absent(&err) => {}
                    Err(err) => return Err(ToolsError::Io(err)),
                }
            }
        }
    }

    verify_existing_ancestor(&root_canon, &cur, user_path)?;

    let final_rel = strip_prefix_case_aware(&path_for_node(&cur), &root_canon)
        .map_err(|()| ToolsError::PathEscape { path: user_path.to_owned(), root: None })?;

    let display = if final_rel.is_empty() { ".".to_owned() } else { final_rel.join("/") };
    let key = if cfg!(windows) { display.to_ascii_lowercase() } else { display.clone() };

    Ok(WorkspacePath { abs: cur, display, key })
}

fn verify_existing_ancestor(root_canon: &Path, abs: &Path, raw_user_path: &str) -> Result<(), ToolsError> {
    let mut probe = abs.to_path_buf();
    let meta = loop {
        match fs::symlink_metadata(&probe) {
            Ok(m) => break Some(m),
            Err(err) if is_absent(&err) => {
                if !probe.pop() {
                    break None;
                }
            }
            Err(_) => {
                return Err(ToolsError::PathEscape { path: raw_user_path.to_owned(), root: None });
            }
        }
    };
    if let Some(m) = meta {
        if m.is_symlink() {
            return Err(ToolsError::PathEscape { path: raw_user_path.to_owned(), root: None });
        }
        let canon = path_for_node(&fs::canonicalize(&probe)?).into_owned();
        if strip_prefix_case_aware(&canon, root_canon).is_err() {
            return Err(ToolsError::PathEscape { path: raw_user_path.to_owned(), root: None });
        }
    }
    Ok(())
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

pub(super) fn strip_prefix_case_aware(path: &Path, base: &Path) -> Result<Vec<String>, ()> {
    let p_comps: Vec<Component<'_>> = path.components().collect();
    let b_comps: Vec<Component<'_>> = base.components().collect();
    if p_comps.len() < b_comps.len() {
        return Err(());
    }
    for (pc, bc) in p_comps.iter().zip(b_comps.iter()) {
        let ps = pc.as_os_str().to_string_lossy();
        let bs = bc.as_os_str().to_string_lossy();
        let eq = if cfg!(windows) { ps.eq_ignore_ascii_case(&bs) } else { ps == bs };
        if !eq {
            return Err(());
        }
    }
    let mut rel = Vec::new();
    for comp in &p_comps[b_comps.len()..] {
        match comp {
            Component::Normal(s) => rel.push(s.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return Err(()),
        }
    }
    Ok(rel)
}
