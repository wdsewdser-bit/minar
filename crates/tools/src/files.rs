//! 工作区文件读写、搜索（h.read / h.grep / h.edit / h.write）、BLAKE3 修订校验与 similar 内存 Diff。
//! Workspace file ops (h.read / h.grep / h.edit / h.write), BLAKE3 rev CAS, and similar in-memory diff.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock, Weak};

use harness_types::RejectionCode;
use ignore::WalkBuilder;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use similar::TextDiff;

use crate::journal::ChangeOperation;
use crate::{CancelToken, ToolsError};

fn check_cancelled(cancel: Option<&CancelToken>, context: &str) -> Result<(), ToolsError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(ToolsError::Cancelled(format!("CANCELLED: {context}")));
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static TEST_CANCEL_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&str)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn fire_test_cancel_hook(stage: &str) {
    TEST_CANCEL_HOOK.with(|slot| {
        if let Some(cb) = slot.borrow_mut().as_mut() {
            cb(stage);
        }
    });
}

#[cfg(not(test))]
#[inline]
fn fire_test_cancel_hook(_stage: &str) {}

static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(1);
type PathWriteLocks = Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>;
static PATH_WRITE_LOCKS: LazyLock<PathWriteLocks> = LazyLock::new(Mutex::default);

fn canonical_lock_parent(path: &Path) -> std::io::Result<PathBuf> {
    let path = if path.as_os_str().is_empty() { Path::new(".") } else { path };
    match fs::canonicalize(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match (path.parent(), path.file_name()) {
                (Some(parent), Some(leaf)) => Ok(canonical_lock_parent(parent)?.join(leaf)),
                _ => Err(error),
            }
        }
        result => result,
    }
}

/// Take this lock across a pathname's revision check and mutation. Do not nest it
/// around helpers such as atomic_write_bytes_cas that already take the same lock.
pub fn file_write_lock(path: &Path) -> Result<Arc<Mutex<()>>, ToolsError> {
    let parent = path.parent().ok_or_else(|| {
        ToolsError::InvalidArgument(format!("path {} has no parent directory", path.display()))
    })?;
    let key = canonical_lock_parent(parent)?.join(path.file_name().ok_or_else(|| {
        ToolsError::InvalidArgument(format!("path {} has no file name", path.display()))
    })?);
    #[cfg(windows)]
    let key = PathBuf::from(key.to_string_lossy().to_lowercase());
    let mut locks = PATH_WRITE_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, lock| lock.strong_count() != 0);
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) { return Ok(lock); }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    Ok(lock)
}
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_GLOB_EXPANSIONS: usize = 256;

/// 规范化后的工作区受控路径 / Normalized path confined inside workspace root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspacePath {
    pub abs: PathBuf,
    pub display: String,
    pub key: String,
}

/// 计算原始字节的 BLAKE3 全哈希（64 位十六进制）与短修订号（前 8 位）。
/// Compute full 64-char hex BLAKE3 digest and 8-char short revision (rev_short).
pub fn compute_blake3(bytes: &[u8]) -> (String, String) {
    let full = blake3::hash(bytes).to_hex().to_string();
    let short = full[..8].to_owned();
    (full, short)
}

/// 剥离 Windows "\\?\" Verbatim 前缀，保持跨形式绝对路径可比性。
/// Strip Windows "\\?\" verbatim prefixes so canonical and standard paths compare uniformly.
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    for unc_prefix in [r"\\?\UNC\", r"\??\UNC\"] {
        if let Some(rest) = s.strip_prefix(unc_prefix) {
            return PathBuf::from(format!(r"\\{rest}"));
        }
    }
    for prefix in [r"\\?\", r"\??\"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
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
                return Err(ToolsError::PathEscape {
                    path: raw_path.to_owned(),
                    root: None,
                });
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
        let eq = if cfg!(windows) {
            ps.eq_ignore_ascii_case(&bs)
        } else {
            ps == bs
        };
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

/// 将路径解析并限制在 workspace_root 之内，逐组件与逐跳追踪软链（含多跳悬挂软链与软链前后 '..' 真实解析）。
/// Resolve user_path inside workspace_root, chasing symlinks (including multi-hop dangling links and physical '..') up to 40 hops.
pub fn resolve_workspace_path(
    workspace_root: &Path,
    user_path: &str,
) -> Result<WorkspacePath, ToolsError> {
    resolve_workspace_path_impl(workspace_root, user_path).map_err(|e| match e {
        ToolsError::PathEscape { path, root: None } => ToolsError::PathEscape {
            path,
            root: Some(strip_verbatim_prefix(workspace_root).display().to_string()),
        },
        other => other,
    })
}

fn cached_workspace_roots(workspace_root: &Path) -> Result<(PathBuf, PathBuf), ToolsError> {
    static CACHE: LazyLock<RwLock<HashMap<PathBuf, (PathBuf, PathBuf)>>> =
        LazyLock::new(|| RwLock::new(HashMap::new()));
    if let Ok(guard) = CACHE.read() {
        if let Some(hit) = guard.get(workspace_root) {
            return Ok(hit.clone());
        }
    }
    let root_canon = strip_verbatim_prefix(&fs::canonicalize(workspace_root)?);
    let root_lexical = strip_verbatim_prefix(&normalize_lexical(workspace_root));
    let pair = (root_canon, root_lexical);
    if let Ok(mut guard) = CACHE.write() {
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(workspace_root.to_path_buf(), pair.clone());
    }
    Ok(pair)
}

fn resolve_workspace_path_impl(
    workspace_root: &Path,
    user_path: &str,
) -> Result<WorkspacePath, ToolsError> {
    const MAX_SYMLINK_HOPS: usize = 40;

    if user_path.is_empty() || user_path.contains('\0') {
        return Err(ToolsError::InvalidArgument(
            "path must be non-empty and free of NUL bytes".to_owned(),
        ));
    }

    let (root_canon, root_lexical) = cached_workspace_roots(workspace_root)?;
    let candidate = Path::new(user_path);

    let initial_steps: Vec<PathStep> = if candidate.is_absolute() {
        let clean_cand = strip_verbatim_prefix(candidate);
        if let Some(steps) = strip_root_prefix_preserve_steps(&clean_cand, &root_canon)
            .or_else(|| strip_root_prefix_preserve_steps(&clean_cand, &root_lexical))
        {
            steps
        } else {
            let norm_candidate = strip_verbatim_prefix(&normalize_lexical(candidate));
            let rel = strip_prefix_case_aware(&norm_candidate, &root_canon)
                .or_else(|()| strip_prefix_case_aware(&norm_candidate, &root_lexical))
                .map_err(|()| ToolsError::PathEscape {
                    path: user_path.to_owned(),
                    root: None,
                })?;
            rel.into_iter().map(PathStep::Segment).collect()
        }
    } else {
        // 相对路径保留 ParentDir('..')，等待前序软链组件展开后再按真实路径弹栈。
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
                    return Err(ToolsError::PathEscape {
                        path: user_path.to_owned(),
                        root: None,
                    });
                }
                cur.pop();
            }
            PathStep::Segment(part) => {
                cur.push(&part);
                cur_rel.push(part);

                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        #[cfg(windows)]
                        let junction = is_directory_link(&cur, &meta);
                        #[cfg(not(windows))]
                        let junction = false;
                        if junction || is_reparse_or_symlink(&meta) {
                            symlink_hops += 1;
                            if symlink_hops > MAX_SYMLINK_HOPS {
                                return Err(ToolsError::PathEscape {
                                    path: user_path.to_owned(),
                                    root: None,
                                });
                            }
                            let link_target = fs::read_link(&cur)?;
                            cur.pop();
                            cur_rel.pop();

                            if link_target.is_absolute() {
                                let clean_target = strip_verbatim_prefix(&link_target);
                                let target_steps =
                                    strip_root_prefix_preserve_steps(&clean_target, &root_canon)
                                        .or_else(|| {
                                            strip_root_prefix_preserve_steps(
                                                &clean_target,
                                                &root_lexical,
                                            )
                                        })
                                        .ok_or_else(|| ToolsError::PathEscape {
                                            path: user_path.to_owned(),
                                            root: None,
                                        })?;
                                cur = root_canon.clone();
                                cur_rel.clear();
                                push_steps_reversed(&mut queue, target_steps);
                            } else {
                                let target_steps =
                                    components_to_steps(link_target.components(), user_path)?;
                                push_steps_reversed(&mut queue, target_steps);
                            }
                        } else {
                            let canon = strip_verbatim_prefix(&fs::canonicalize(&cur)?);
                            let canon_rel = strip_prefix_case_aware(&canon, &root_canon)
                                .map_err(|()| ToolsError::PathEscape {
                                    path: user_path.to_owned(),
                                    root: None,
                                })?;
                            cur = canon;
                            cur_rel = canon_rel;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        // 尚未存在的末端组件：仍保持在后续 '..' / verify_existing_ancestor 控制下。
                    }
                    Err(err) => return Err(ToolsError::Io(err)),
                }
            }
        }
    }

    verify_existing_ancestor(&root_canon, &cur, user_path)?;

    let final_rel = strip_prefix_case_aware(&strip_verbatim_prefix(&cur), &root_canon)
        .map_err(|()| ToolsError::PathEscape {
            path: user_path.to_owned(),
            root: None,
        })?;

    let display = if final_rel.is_empty() {
        ".".to_owned()
    } else {
        final_rel.join("/")
    };
    let key = if cfg!(windows) {
        display.to_ascii_lowercase()
    } else {
        display.clone()
    };

    Ok(WorkspacePath {
        abs: cur,
        display,
        key,
    })
}
#[cfg(windows)]
fn is_directory_link(path: &Path, meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // A junction has a link target; cloud placeholders do not.
    meta.is_dir() && meta.file_attributes() & 0x400 != 0 && fs::read_link(path).is_ok()
}

pub(crate) fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    // Directory junctions are handled separately; a reparse attribute alone is not a link.
    meta.file_type().is_symlink()
}

fn verify_existing_ancestor(
    root_canon: &Path,
    abs: &Path,
    raw_user_path: &str,
) -> Result<(), ToolsError> {
    let mut probe = abs.to_path_buf();
    let meta = loop {
        match fs::symlink_metadata(&probe) {
            Ok(m) => break Some(m),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if !probe.pop() {
                    break None;
                }
            }
            Err(_) => {
                return Err(ToolsError::PathEscape {
                    path: raw_user_path.to_owned(),
                    root: None,
                });
            }
        }
    };
    if let Some(m) = meta {
        if is_reparse_or_symlink(&m) {
            return Err(ToolsError::PathEscape {
                path: raw_user_path.to_owned(),
                root: None,
            });
        }
        let canon = strip_verbatim_prefix(&fs::canonicalize(&probe)?);
        if strip_prefix_case_aware(&canon, root_canon).is_err() {
            return Err(ToolsError::PathEscape {
                path: raw_user_path.to_owned(),
                root: None,
            });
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

fn strip_prefix_case_aware(path: &Path, base: &Path) -> Result<Vec<String>, ()> {
    let p_comps: Vec<Component<'_>> = path.components().collect();
    let b_comps: Vec<Component<'_>> = base.components().collect();
    if p_comps.len() < b_comps.len() {
        return Err(());
    }
    for (pc, bc) in p_comps.iter().zip(b_comps.iter()) {
        let ps = pc.as_os_str().to_string_lossy();
        let bs = bc.as_os_str().to_string_lossy();
        let eq = if cfg!(windows) {
            ps.eq_ignore_ascii_case(&bs)
        } else {
            ps == bs
        };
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

/// h.read 调用参数 / Parameters for h.read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadOptions {
    #[serde(default)]
    pub start: Option<usize>,
    #[serde(default)]
    pub end: Option<usize>,
    #[serde(default)]
    pub outline_only: bool,
}

/// 大纲模式单条符号摘要 / Single symbol outline entry when outline_only is true.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineEntry {
    pub line: usize,
    pub text: String,
}

/// h.read 返回结构（携带 BLAKE3 完整摘要与前 8 位短修订号）。
/// Result of h.read carrying full BLAKE3 digest and 8-char rev_short.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResult {
    pub path: String,
    pub rev_short: String,
    pub blake3: String,
    pub bytes: u64,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub content: String,
    pub numbered_content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outline: Vec<OutlineEntry>,
}

// Hash whole buffered reads, not individual lines (a log may have millions).
struct HashReader {
    file: fs::File,
    hash: blake3::Hasher,
    bytes: u64,
}
impl HashReader {
    fn open(path: &Path) -> io::Result<BufReader<Self>> {
        Ok(BufReader::with_capacity(
            64 * 1024,
            Self { file: fs::File::open(path)?, hash: blake3::Hasher::new(), bytes: 0 },
        ))
    }
}
// Only a non-UTF-8 file needs a second pass. Rewind the same handle, retaining
// the hash of the original bytes, not the transcoded text used for line numbers.
fn decode_again(reader: &mut BufReader<HashReader>) -> Result<io::Cursor<Vec<u8>>, ToolsError> {
    use std::io::Seek;
    let inner = reader.get_mut();
    inner.file.rewind()?;
    inner.hash.reset();
    inner.bytes = 0;
    let mut bytes = Vec::new();
    inner.read_to_end(&mut bytes)?;
    let (text, _) = crate::text_codec::decode(&bytes)?;
    Ok(io::Cursor::new(text.into_bytes()))
}

fn decode_plain_again(reader: &mut BufReader<fs::File>) -> Result<io::Cursor<Vec<u8>>, ToolsError> {
    use std::io::Seek;
    let file = reader.get_mut();
    file.rewind()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let (text, _) = crate::text_codec::decode(&bytes)?;
    Ok(io::Cursor::new(text.into_bytes()))
}

impl Read for HashReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.hash.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
}

/// 读取文件切片或符号大纲，并返回当前磁盘 BLAKE3 修订号。
/// Read a file line slice or symbol outline along with its disk BLAKE3 revision.
pub fn read_file(
    workspace_root: &Path,
    user_path: &str,
    opts: ReadOptions,
) -> Result<ReadResult, ToolsError> {
    read_file_with_cancel(workspace_root, user_path, opts, None)
}

/// 可取消的文件读取版本 / Cancellable variant of read_file.
pub fn read_file_with_cancel(
    workspace_root: &Path,
    user_path: &str,
    opts: ReadOptions,
    cancel: Option<&CancelToken>,
) -> Result<ReadResult, ToolsError> {
    read_file_inner(workspace_root, user_path, opts, cancel, true)
}

/// Fast slice reader that stops reading from disk immediately once `opts.end` is reached.
/// Skips full-file BLAKE3 hashing and tail line counting when `opts.end` is set and `!opts.outline_only`.
pub fn read_file_slice_without_hash(
    workspace_root: &Path,
    user_path: &str,
    opts: ReadOptions,
    cancel: Option<&CancelToken>,
) -> Result<ReadResult, ToolsError> {
    read_file_inner(workspace_root, user_path, opts, cancel, false)
}

fn read_file_inner(
    workspace_root: &Path,
    user_path: &str,
    opts: ReadOptions,
    cancel: Option<&CancelToken>,
    require_full_hash: bool,
) -> Result<ReadResult, ToolsError> {
    check_cancelled(cancel, "read cancelled before execution")?;
    let wp = resolve_workspace_path(workspace_root, user_path)?;
    if !wp.abs.exists() {
        return Err(ToolsError::NotFound { path: wp.display });
    }
    let start = opts.start.unwrap_or(1);
    if start == 0 {
        return Err(ToolsError::InvalidArgument("start line must be >= 1".to_owned()));
    }
    let end = opts.end.unwrap_or(usize::MAX);
    if end < start {
        return Err(ToolsError::InvalidArgument(format!("end line ({end}) must be >= start line ({start})")));
    }
    let stream_stop_io = !require_full_hash && !opts.outline_only && opts.end.is_some();
    if stream_stop_io {
        let file = fs::File::open(&wp.abs)?;
        let file_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut decoded = None;
        let mut total_lines = 0;
        let mut raw = Vec::new();
        const LIMIT: usize = 1024 * 1024;
        let mut content = crate::output_limit::Capture::default();
        let mut numbered_content = crate::output_limit::Capture::default();
        let mut numbered = false;
        loop {
            let input: &mut dyn BufRead = match &mut decoded {
                Some(text) => text,
                None => &mut reader,
            };
            if input.read_until(b'\n', &mut raw)? == 0 {
                break;
            }
            total_lines += 1;
            if total_lines & 0xff == 0 {
                check_cancelled(cancel, "read cancelled during line scan")?;
            }
            let Ok(line) = std::str::from_utf8(&raw) else {
                decoded = Some(decode_plain_again(&mut reader)?);
                raw.clear();
                total_lines = 0;
                content = Default::default();
                numbered_content = Default::default();
                numbered = false;
                continue;
            };
            if (start..=end).contains(&total_lines) {
                let body = strip_line_ending(line);
                if numbered {
                    numbered_content.push(b"\n", LIMIT);
                }
                numbered = true;
                numbered_content.push(format!("{total_lines}: ").as_bytes(), LIMIT);
                numbered_content.push(body.as_bytes(), LIMIT);
                content.push(line.as_bytes(), LIMIT);
            }
            raw.clear();
            if total_lines >= end {
                fire_test_cancel_hook("read_stream_stopped");
                break;
            }
        }
        check_cancelled(cancel, "read cancelled after line scan")?;
        if start > total_lines && (total_lines != 0 || opts.start.is_some()) {
            return Err(ToolsError::InvalidArgument(format!(
                "start line ({start}) is past EOF ({} has {total_lines} lines)",
                wp.display
            )));
        }
        let content = String::from_utf8_lossy(&content.finish(LIMIT).0).into_owned();
        let numbered_content = String::from_utf8_lossy(&numbered_content.finish(LIMIT).0).into_owned();
        return Ok(ReadResult {
            path: wp.display,
            rev_short: String::new(),
            blake3: String::new(),
            bytes: file_bytes,
            total_lines,
            start_line: if total_lines == 0 { 0 } else { start },
            end_line: end.min(total_lines),
            content,
            numbered_content,
            outline: Vec::new(),
        });
    }

    let mut reader = HashReader::open(&wp.abs)?;
    let mut decoded = None;
    let mut total_lines = 0;
    let mut raw = Vec::new();
    // Bound both renderings during the scan, without shortening the digest or line count.
    // read_many charges the full serialized result against its shared 1 MiB limit.
    const LIMIT: usize = 1024 * 1024;
    let mut content = crate::output_limit::Capture::default();
    let mut numbered_content = crate::output_limit::Capture::default();
    let mut outline = Vec::new();
    let mut numbered = false;
    let mut stopped_at_end = false;
    loop {
        let input: &mut dyn BufRead = match &mut decoded {
            Some(text) => text,
            None => &mut reader,
        };
        if input.read_until(b'\n', &mut raw)? == 0 { break; }
        total_lines += 1;
        if total_lines & 0xff == 0 {
            check_cancelled(cancel, "read cancelled during line scan")?;
        }
        let Ok(line) = std::str::from_utf8(&raw) else {
            decoded = Some(decode_again(&mut reader)?);
            raw.clear();
            total_lines = 0;
            content = Default::default();
            numbered_content = Default::default();
            numbered = false;
            outline.clear();
            continue;
        };
        let selected = if opts.outline_only { is_outline_symbol(line.trim()) } else { (start..=end).contains(&total_lines) };
        if selected {
            let body = strip_line_ending(line);
            if numbered { numbered_content.push(b"\n", LIMIT); }
            numbered = true;
            numbered_content.push(format!("{total_lines}: ").as_bytes(), LIMIT);
            numbered_content.push(body.as_bytes(), LIMIT);
            if !opts.outline_only {
                content.push(line.as_bytes(), LIMIT);
            } else if !numbered_content.truncated() {
                outline.push(OutlineEntry { line: total_lines, text: body.to_owned() });
            }
        }
        raw.clear();
        if !opts.outline_only && total_lines >= end {
            stopped_at_end = true;
            fire_test_cancel_hook("read_line_parse_stopped");
            break;
        }
    }
    if stopped_at_end {
        // Stream-stop line parsing/UTF-8 validation once the requested range is read;
        // drain remaining bytes directly in 64 KiB chunks to compute exact blake3 & total_lines.
        if let Some(ref cursor) = decoded {
            let pos = (cursor.position() as usize).min(cursor.get_ref().len());
            let tail = &cursor.get_ref()[pos..];
            if !tail.is_empty() {
                total_lines += tail.iter().filter(|&&b| b == b'\n').count();
                if *tail.last().unwrap() != b'\n' {
                    total_lines += 1;
                }
            }
        } else {
            let mut saw_tail = false;
            let mut last_byte = b'\n';
            loop {
                check_cancelled(cancel, "read cancelled during tail scan")?;
                let chunk = reader.fill_buf()?;
                if chunk.is_empty() {
                    break;
                }
                saw_tail = true;
                last_byte = *chunk.last().unwrap();
                total_lines += chunk.iter().filter(|&&b| b == b'\n').count();
                let n = chunk.len();
                reader.consume(n);
            }
            if saw_tail && last_byte != b'\n' {
                total_lines += 1;
            }
        }
    }
    check_cancelled(cancel, "read cancelled after line scan")?;
    if !opts.outline_only && start > total_lines && (total_lines != 0 || opts.start.is_some()) {
        return Err(ToolsError::InvalidArgument(format!(
            "start line ({start}) is past EOF ({} has {total_lines} lines)", wp.display)));
    }
    if numbered_content.truncated() { outline.clear(); }
    let content = String::from_utf8_lossy(&content.finish(LIMIT).0).into_owned();
    let numbered_content = String::from_utf8_lossy(&numbered_content.finish(LIMIT).0).into_owned();
    let reader = reader.into_inner();
    let blake3 = reader.hash.finalize().to_hex().to_string();
    Ok(ReadResult {
        path: wp.display,
        rev_short: blake3[..8].to_owned(),
        blake3,
        bytes: reader.bytes,
        total_lines,
        start_line: if opts.outline_only { 1 } else if total_lines == 0 { 0 } else { start },
        end_line: if opts.outline_only { total_lines } else { end.min(total_lines) },
        content,
        numbered_content,
        outline,
    })
}

fn is_outline_symbol(trimmed: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "pub fn ",
        "pub async fn ",
        "pub const fn ",
        "fn ",
        "async fn ",
        "pub struct ",
        "struct ",
        "pub enum ",
        "enum ",
        "pub trait ",
        "trait ",
        "impl ",
        "impl<",
        "pub mod ",
        "mod ",
        "pub type ",
        "type ",
        "export function ",
        "export async function ",
        "export class ",
        "export interface ",
        "export type ",
        "function ",
        "async function ",
        "class ",
        "interface ",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

/// h.grep 调用参数 / Parameters for h.grep.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepOptions {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default)]
    pub context_lines: usize,
    #[serde(default)]
    pub max_matches: Option<usize>,
    /// Cut longer lines around the hit. Scripts leave this unset, they may parse the whole line.
    #[serde(default)]
    pub max_line_chars: Option<usize>,
}

/// h.grep 上下文行 / Context line before or after a grep hit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepContextLine {
    pub line: usize,
    pub text: String,
}

/// h.grep 单条命中记录 / Single match returned by h.grep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepMatch {
    pub path: String,
    pub line: usize,
    pub text: String,
    pub rev_short: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<GrepContextLine>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<GrepContextLine>,
}

/// h.grep 返回结果 / Output of h.grep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepResult {
    pub matches: Vec<GrepMatch>,
    pub returned_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedGrepFile>,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedGrepFile {
    pub path: String,
    pub reason: String,
}

/// h.glob 选项 / Options for h.glob.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobOptions {
    pub path: Option<String>,
    pub max_files: Option<usize>,
}

/// h.glob 返回结果 / Output of h.glob.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobResult {
    pub files: Vec<String>,
    pub returned_count: usize,
    pub truncated: bool,
}

/// 在工作区内按 glob 模式列举文件 / List workspace files matching a glob pattern.
pub fn glob_workspace(
    workspace_root: &Path,
    pattern: &str,
    opts: GlobOptions,
) -> Result<GlobResult, ToolsError> {
    glob_workspace_with_cancel(workspace_root, pattern, opts, None)
}

/// 可取消的工作区 glob 搜索 / Cancellable variant of glob_workspace.
pub fn glob_workspace_with_cancel(
    workspace_root: &Path,
    pattern: &str,
    opts: GlobOptions,
    cancel: Option<&CancelToken>,
) -> Result<GlobResult, ToolsError> {
    check_cancelled(cancel, "glob cancelled before execution")?;
    let glob_pat = parse_glob_pattern(workspace_root, pattern)?;
    let max_files = opts.max_files.unwrap_or(500).max(1);
    let search_base = match &opts.path {
        Some(p) => resolve_workspace_path(workspace_root, p)?,
        None => resolve_workspace_path(workspace_root, ".")?,
    };
    if !search_base.abs.exists() {
        return Err(ToolsError::NotFound {
            path: search_base.display,
        });
    }
    let root_canon = strip_verbatim_prefix(&fs::canonicalize(workspace_root)?);
    let mut files = Vec::new();
    collect_files_with_cancel(&root_canon, &search_base.abs, Some(&glob_pat), &mut files, cancel)?;
    check_cancelled(cancel, "glob cancelled after directory walk")?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut matched = Vec::new();
    let mut truncated = false;
    for (idx, (rel_display, _)) in files.into_iter().enumerate() {
        if idx & 0x3f == 0 {
            check_cancelled(cancel, "glob cancelled during pattern match")?;
        }
        if matched.len() >= max_files {
            truncated = true;
            break;
        }
        matched.push(rel_display);
    }
    Ok(GlobResult {
        returned_count: matched.len(),
        files: matched,
        truncated,
    })
}

/// Keep `max` characters of a longer line, a quarter of them before byte `at`, and count what was cut.
fn clip_grep_line(text: &str, at: usize, max: Option<usize>) -> String {
    let Some(max) = max.filter(|&n| text.len() > n && text.chars().nth(n).is_some()) else {
        return text.to_owned();
    };
    let start = text[..at]
        .char_indices()
        .rev()
        .take(max / 4)
        .last()
        .map_or(at, |(i, _)| i);
    let end = text[start..]
        .char_indices()
        .nth(max)
        .map_or(text.len(), |(i, _)| start + i);
    let note = |cut: &str| {
        if cut.is_empty() {
            String::new()
        } else {
            format!("[{} chars cut]", cut.chars().count())
        }
    };
    format!(
        "{}{}{}",
        note(&text[..start]),
        &text[start..end],
        note(&text[end..])
    )
}

/// 在工作区内按正则与 glob 过滤搜索文本行 / Search workspace files with regex and optional glob.
pub fn grep_workspace(
    workspace_root: &Path,
    pattern: &str,
    opts: GrepOptions,
) -> Result<GrepResult, ToolsError> {
    grep_workspace_with_cancel(workspace_root, pattern, opts, None)
}

/// 可取消的工作区正则搜索 / Cancellable variant of grep_workspace.
pub fn grep_workspace_with_cancel(
    workspace_root: &Path,
    pattern: &str,
    opts: GrepOptions,
    cancel: Option<&CancelToken>,
) -> Result<GrepResult, ToolsError> {
    check_cancelled(cancel, "grep cancelled before execution")?;
    if pattern.is_empty() {
        return Err(ToolsError::InvalidArgument(
            "grep pattern must be non-empty".to_owned(),
        ));
    }
    let regex = Regex::new(pattern).map_err(|e| {
        ToolsError::InvalidArgument(format!("invalid regex pattern '{pattern}': {e}"))
    })?;
    let glob_pat = opts
        .glob
        .as_deref()
        .map(|g| parse_glob_pattern(workspace_root, g))
        .transpose()?;
    let max_matches = opts.max_matches.unwrap_or(200).max(1);

    let search_base = match &opts.path {
        Some(p) => resolve_workspace_path(workspace_root, p)?,
        None => resolve_workspace_path(workspace_root, ".")?,
    };
    if !search_base.abs.exists() {
        return Err(ToolsError::NotFound {
            path: search_base.display,
        });
    }

    let root_canon = strip_verbatim_prefix(&fs::canonicalize(workspace_root)?);
    let mut files = Vec::new();
    collect_files_with_cancel(
        &root_canon,
        &search_base.abs,
        glob_pat.as_deref(),
        &mut files,
        cancel,
    )?;
    check_cancelled(cancel, "grep cancelled after directory walk")?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let explicit_file = search_base.abs.is_file();
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut skipped = Vec::new();

    for (rel_display, abs_path) in files {
        fire_test_cancel_hook("grep_file");
        check_cancelled(cancel, "grep cancelled during file scan")?;
        if glob_pat.as_ref().is_some_and(|g| !glob_matches(g, &rel_display)) {
            continue;
        }
        let scan = (|| -> Result<Result<(Vec<GrepMatch>, bool), &'static str>, ToolsError> {
            let Ok(meta) = fs::symlink_metadata(&abs_path) else { return Ok(Err("metadata unavailable")); };
            if is_reparse_or_symlink(&meta) { return Ok(Err("symbolic link or reparse point")); }
            if !explicit_file && meta.len() > MAX_GREP_FILE_BYTES { return Ok(Err("file exceeds recursive grep size limit")); }
            let Ok(file) = fs::File::open(&abs_path) else { return Ok(Err("file unreadable")); };
            let mut reader = BufReader::with_capacity(64 * 1024, file);
            let mut raw = Vec::new();
            let mut decoded = None;
            let mut before = std::collections::VecDeque::new();
            let mut found: Vec<GrepMatch> = Vec::new();
            // Indices of matches that still need trailing context.
            let mut pending = std::collections::VecDeque::<usize>::new();
            let mut line = 0;
            let mut more = false;
            loop {
                check_cancelled(cancel, "grep cancelled during line scan")?;
                let input: &mut dyn BufRead = match &mut decoded {
                    Some(text) => text,
                    None => &mut reader,
                };
                let mut bounded = input.take(MAX_GREP_FILE_BYTES + 1);
                match bounded.read_until(b'\n', &mut raw) {
                    Ok(0) => break,
                    Ok(_) if raw.len() as u64 > MAX_GREP_FILE_BYTES => return Ok(Err("line exceeds grep size limit")),
                    Err(_) => return Ok(Err("file unreadable")),
                    _ => {}
                }
                line += 1;
                let Ok(text) = std::str::from_utf8(&raw) else {
                    if raw.contains(&0) && !(line == 1 && (raw.starts_with(&[0xff, 0xfe]) || raw.starts_with(&[0xfe, 0xff]))) {
                        return Ok(Err("binary file"));
                    }
                    let Ok(text) = decode_plain_again(&mut reader) else { return Ok(Err("unknown text encoding")); };
                    decoded = Some(text);
                    raw.clear();
                    before.clear();
                    found.clear();
                    pending.clear();
                    line = 0;
                    more = false;
                    continue;
                };
                if raw.contains(&0) { return Ok(Err("binary file")); }
                let text = strip_line_ending(text);
                while pending.front().is_some_and(|&i| line - found[i].line > opts.context_lines) {
                    pending.pop_front();
                }
                for &i in &pending {
                    found[i].after.push(GrepContextLine {
                        line,
                        text: clip_grep_line(text, 0, opts.max_line_chars),
                    });
                }
                if !more && regex.is_match(text) {
                    if matches.len() + found.len() >= max_matches {
                        more = true;
                    } else {
                        if opts.context_lines > 0 {
                            pending.push_back(found.len());
                        }
                        let at = if opts.max_line_chars.is_some() {
                            regex.find(text).map_or(0, |m| m.start())
                        } else {
                            0
                        };
                        found.push(GrepMatch {
                            path: rel_display.clone(),
                            line,
                            text: clip_grep_line(text, at, opts.max_line_chars),
                            rev_short: String::new(),
                            before: before.iter().cloned().collect(),
                            after: Vec::new(),
                        });
                    }
                }
                if !more && opts.context_lines > 0 {
                    if before.len() == opts.context_lines {
                        before.pop_front();
                    }
                    before.push_back(GrepContextLine {
                        line,
                        text: clip_grep_line(text, 0, opts.max_line_chars),
                    });
                }
                raw.clear();
                if more && pending.is_empty() {
                    break;
                }
            }
            if !found.is_empty() {
                // Only compute BLAKE3 on files that actually produced at least one match.
                fire_test_cancel_hook("grep_blake3_hash");
                use std::io::Seek;
                let mut file = reader.into_inner();
                if file.rewind().is_err() {
                    return Ok(Err("file unreadable"));
                }
                let mut hasher = blake3::Hasher::new();
                if io::copy(&mut file, &mut hasher).is_err() {
                    return Ok(Err("file unreadable"));
                }
                let hash = hasher.finalize().to_hex();
                let rev_short = hash[..8].to_owned();
                for hit in &mut found {
                    hit.rev_short = rev_short.clone();
                }
            }
            Ok(Ok((found, more)))
        })()?;
        match scan {
            Ok((found, more)) => {
                matches.extend(found);
                if more { truncated = true; break; }
            }
            Err(reason) => skipped.push(SkippedGrepFile { path: rel_display, reason: reason.to_owned() }),
        }
    }
    Ok(GrepResult { returned_count: matches.len(), matches, skipped, truncated })
}

fn collect_files_with_cancel(
    root_canon: &Path,
    dir_or_file: &Path,
    glob_pat: Option<&[String]>,
    out: &mut Vec<(String, PathBuf)>,
    cancel: Option<&CancelToken>,
) -> Result<(), ToolsError> {
    check_cancelled(cancel, "workspace walk cancelled")?;
    let Ok(meta) = fs::symlink_metadata(dir_or_file) else {
        return Ok(());
    };
    if is_reparse_or_symlink(&meta) {
        return Ok(());
    }
    let Ok(canon) = fs::canonicalize(dir_or_file) else {
        return Ok(());
    };
    let clean_canon = strip_verbatim_prefix(&canon);
    let Ok(rel_parts) = strip_prefix_case_aware(&clean_canon, root_canon) else {
        return Ok(());
    };
    let rel_display = rel_parts.join("/");

    if meta.is_file() {
        if glob_pat.is_none_or(|pat| glob_matches(pat, &rel_display)) {
            out.push((rel_display, clean_canon));
        }
        return Ok(());
    }
    if !meta.is_dir() {
        return Ok(());
    }

    // 使用 ignore crate 遍历目录与 .gitignore 过滤，绝不跟随软链/Windows reparse point，并做 canonicalize 域校验。
    // Walk directories via ignore crate (.gitignore honored, follow_links=false + reparse check + canonicalize check).
    let cancel_filter = cancel.cloned();
    let mut builder = WalkBuilder::new(&clean_canon);
    builder
        .follow_links(false)
        .hidden(false)
        .require_git(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .ignore(true)
        .parents(true)
        .filter_entry(move |entry| {
            if cancel_filter.as_ref().is_some_and(CancelToken::is_cancelled) {
                return false;
            }
            if entry.depth() == 0 {
                return true;
            }
            if entry.path_is_symlink() {
                return false;
            }
            match entry.file_type() {
                Some(ft) if ft.is_dir() => {
                    if let Some(name) = entry.file_name().to_str() {
                        if matches!(name, ".git" | "target" | "node_modules" | ".venv") {
                            return false;
                        }
                    }
                    let Ok(entry_meta) = fs::symlink_metadata(entry.path()) else {
                        return false;
                    };
                    if is_reparse_or_symlink(&entry_meta) {
                        return false;
                    }
                    #[cfg(windows)]
                    if is_directory_link(entry.path(), &entry_meta) {
                        return false;
                    }
                    true
                }
                Some(ft) if ft.is_file() => true,
                _ => {
                    let Ok(entry_meta) = fs::symlink_metadata(entry.path()) else {
                        return false;
                    };
                    !is_reparse_or_symlink(&entry_meta)
                }
            }
        });

    for entry_res in builder.build() {
        fire_test_cancel_hook("walk_entry");
        check_cancelled(cancel, "workspace walk cancelled")?;
        let Ok(entry) = entry_res else {
            continue;
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        // Apply glob filter BEFORE symlink_metadata / fs::canonicalize to avoid syscalls on non-matching files.
        if let Some(pat) = glob_pat {
            let path_clean = strip_verbatim_prefix(path);
            let Ok(rel_parts) = strip_prefix_case_aware(&path_clean, root_canon) else {
                continue;
            };
            let rel_candidate = rel_parts.join("/");
            if !glob_matches(pat, &rel_candidate) {
                continue;
            }
        }
        fire_test_cancel_hook("walk_stat_and_canon");
        let Ok(entry_meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if is_reparse_or_symlink(&entry_meta) || !entry_meta.is_file() {
            continue;
        }
        let Ok(file_canon) = fs::canonicalize(path) else {
            continue;
        };
        let file_clean = strip_verbatim_prefix(&file_canon);
        let Ok(parts) = strip_prefix_case_aware(&file_clean, root_canon) else {
            continue;
        };
        let rel_display = parts.join("/");
        if let Some(pat) = glob_pat {
            if !glob_matches(pat, &rel_display) {
                continue;
            }
        }
        out.push((rel_display, file_clean));
    }
    Ok(())
}

/// h.edit 单块行锚点替换请求 / Single line-anchored edit hunk for h.edit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditHunk {
    pub start: usize,
    pub end: usize,
    pub old_anchor: String,
    pub new_text: String,
}

/// 准备就绪的 h.edit 写盘计划（含写前/写后字节与 similar 内存 Diff）。
/// Prepared h.edit plan with before/after bytes and in-memory similar unified diff.
#[derive(Clone, Debug)]
pub struct PreparedEdit {
    pub wp: WorkspacePath,
    pub before_bytes: Vec<u8>,
    pub before_rev_short: String,
    pub before_blake3: String,
    pub after_bytes: Vec<u8>,
    pub after_rev_short: String,
    pub after_blake3: String,
    pub unified_diff: String,
}

/// 把 h.edit 的原始 edits/expected_rev 解析成行号块与 rev。
/// edit_by_string 开启时允许 {old, new} 唯一字符串块（可与行号块混用）并可省略 expected_rev，
/// 由宿主读当前文件定位行号、取 rev；写盘仍走 prepare_edit + CAS。
/// Resolve raw h.edit args; with edit_by_string, {old, new} hunks are located by unique match.
pub fn resolve_edit_args(
    workspace_root: &Path,
    user_path: &str,
    edits: Value,
    expected_rev: Option<String>,
    edit_by_string: bool,
) -> Result<(Vec<EditHunk>, String), ToolsError> {
    let raw: Vec<Value> = match edits {
        Value::Array(v) => v,
        v @ Value::Object(_) if edit_by_string => vec![v],
        other => {
            return Err(ToolsError::InvalidArgument(format!(
                "edits must be an array of hunks, got {other}"
            )))
        }
    };
    let is_string_hunk = |h: &Value| h.get("old").is_some() && h.get("start").is_none();
    // 行号块的行号来自模型此前看到的版本，必须由模型给出 expected_rev；
    // 只有全部是字符串块时才允许由宿主取 rev，不放宽原有行号契约。
    // Line hunks always require the caller's expected_rev; only all-string edits may omit it.
    let has_line_hunk = raw.iter().any(|h| !is_string_hunk(h));
    if expected_rev.is_none() && (!edit_by_string || has_line_hunk) {
        return Err(ToolsError::InvalidArgument(if edit_by_string {
            "missing field `expected_rev` (required when any hunk uses start/end line numbers)".to_owned()
        } else {
            "missing field `expected_rev`".to_owned()
        }));
    }
    if !edit_by_string || !raw.iter().any(is_string_hunk) {
        let hunks: Vec<EditHunk> = serde_json::from_value(Value::Array(raw))?;
        return Ok((hunks, expected_rev.expect("checked above")));
    }
    let wp = resolve_workspace_path(workspace_root, user_path)?;
    if !wp.abs.exists() {
        return Err(ToolsError::NotFound { path: wp.display });
    }
    let bytes = fs::read(&wp.abs)?;
    let (_, rev_short) = compute_blake3(&bytes);
    let (text, _) = crate::text_codec::decode(&bytes)?;
    let mut hunks = Vec::with_capacity(raw.len());
    for h in raw {
        if !is_string_hunk(&h) {
            hunks.push(serde_json::from_value::<EditHunk>(h)?);
            continue;
        }
        let old = h.get("old").and_then(Value::as_str).unwrap_or_default().to_owned();
        let new = h
            .get("new")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolsError::InvalidArgument("string hunk needs `new` (string)".to_owned()))?
            .to_owned();
        if old.is_empty() {
            return Err(ToolsError::InvalidArgument("string hunk `old` must be non-empty".to_owned()));
        }
        let (hay, needle) = (text.replace("\r\n", "\n"), old.replace("\r\n", "\n"));
        let (count, positions) = anchor_matches(&hay, &needle);
        if count != 1 {
            let lines: Vec<usize> = positions
                .iter()
                .take(5)
                .map(|&p| hay[..p].matches('\n').count() + 1)
                .collect();
            return Err(ToolsError::InvalidArgument(format!(
                "`old` must occur exactly once in {}, found {} (lines {:?}); add surrounding text to make it unique",
                wp.display,
                count,
                lines
            )));
        }
        let p = positions[0];
        let start = hay[..p].matches('\n').count() + 1;
        // 末行 = 片段最后一个字符所在行；按字节减一会切进多字节字符中间 / End line is the line of the needle's last char; byte-minus-one would split a multi-byte char.
        let end = hay[..p + needle.len()].matches('\n').count() + 1 - usize::from(needle.ends_with('\n'));
        hunks.push(EditHunk { start, end, old_anchor: old, new_text: new });
    }
    Ok((hunks, expected_rev.unwrap_or(rev_short)))
}

/// 校验 expected_rev 与行锚点唯一性，计算新内容与内存 unified diff。
/// Validate expected_rev and unique line-range anchors, then compute new bytes and unified diff.
pub fn prepare_edit(
    workspace_root: &Path,
    user_path: &str,
    edits: Vec<EditHunk>,
    expected_rev: &str,
) -> Result<PreparedEdit, ToolsError> {
    if edits.is_empty() {
        return Err(ToolsError::InvalidArgument(
            "edits must contain at least one edit hunk".to_owned(),
        ));
    }
    if expected_rev.trim().is_empty() {
        return Err(ToolsError::InvalidArgument(
            "expected_rev must be non-empty".to_owned(),
        ));
    }

    let wp = resolve_workspace_path(workspace_root, user_path)?;
    if !wp.abs.exists() {
        return Err(ToolsError::NotFound { path: wp.display });
    }
    let before_bytes = fs::read(&wp.abs)?;
    let (before_blake3, before_rev_short) = compute_blake3(&before_bytes);
    let (before_text, encoding) = crate::text_codec::decode(&before_bytes)?;
    let crlf = before_text.contains("\r\n") && before_text.matches("\r\n").count() == before_text.matches('\n').count();
    let lines = split_lines_preserve_ending(&before_text);
    let total_lines = lines.len();

    // 乐观并发校验（SPEC 1.8 STALE_REVISION）：若不匹配则返回真实 rev_short 与最新 15 行切片。
    // Optimistic concurrency check (SPEC 1.8 STALE_REVISION): return actual rev_short + 15-line slice.
    if expected_rev != before_rev_short && expected_rev != before_blake3 {
        let (slice_start, slice_end, numbered) = if total_lines == 0 {
            (0, 0, String::new())
        } else {
            let focus = edits[0].start.clamp(1, total_lines);
            let s_end = (focus + 7).min(total_lines);
            let s_start = s_end.saturating_sub(14).max(1);
            (s_start, s_end, format_numbered_slice(&lines, s_start, s_end))
        };
        return Err(ToolsError::rejected(
            RejectionCode::StaleRevision,
            format!(
                "stale revision on {}: expected {}, actual {}",
                wp.display, expected_rev, before_rev_short
            ),
            json!({
                "path": wp.display,
                "expected_rev": expected_rev,
                "actual_rev_short": before_rev_short,
                "actual_blake3": before_blake3,
                "slice": {
                    "start_line": slice_start,
                    "end_line": slice_end,
                    "numbered_lines": numbered,
                }
            }),
        ));
    }

    // 校验所有块行号合法且互不重叠 / Validate all hunk bounds and ensure non-overlapping ranges.
    // 行号记错但锚点在全文唯一时，按锚点重新定位（模型连续编辑后常忘了行号已移动）。
    // Relocate a hunk whose anchor misses its range but occurs exactly once in the file.
    let relocated: Vec<EditHunk> = edits
        .iter()
        .map(|h| match relocate_unique_anchor(h, &lines, total_lines) {
            Some((start, end)) => EditHunk { start, end, ..h.clone() },
            None => h.clone(),
        })
        .collect();
    let mut sorted_edits: Vec<&EditHunk> = relocated.iter().collect();
    sorted_edits.sort_by_key(|h| (h.start, h.end));
    let mut line_offsets = vec![0usize];
    for line in &lines {
        line_offsets.push(line_offsets[line_offsets.len() - 1] + line.len());
    }

    // 每块按锚点在全文中的字节范围替换 / Each hunk replaces the byte span of its anchor in the whole text.
    let mut replacements: Vec<(std::ops::Range<usize>, String, &EditHunk)> = Vec::with_capacity(sorted_edits.len());
    for hunk in sorted_edits {
        if hunk.start == 0 || hunk.end < hunk.start || hunk.end > total_lines {
            let numbered = if total_lines == 0 {
                String::new()
            } else {
                let clamped_start = hunk.start.clamp(1, total_lines);
                let ctx_start = clamped_start.saturating_sub(3).max(1);
                let ctx_end = hunk.end.max(clamped_start).saturating_add(3).min(total_lines);
                format_numbered_slice(&lines, ctx_start, ctx_end)
            };
            let nearby_match_lines =
                find_nearby_match_lines(&lines, hunk.start, hunk.end, total_lines, &hunk.old_anchor);
            let hint = if nearby_match_lines.is_empty() {
                "hint: check total_lines and actual_rev_short in error detail".to_owned()
            } else {
                let joined = nearby_match_lines
                    .iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("hint: anchor first line found near line(s) [{joined}]")
            };
            return Err(ToolsError::rejected(
                RejectionCode::AnchorMismatch,
                format!(
                    "edit range [{}, {}] out of bounds for {} (total lines: {}); {}",
                    hunk.start, hunk.end, wp.display, total_lines, hint
                ),
                json!({
                    "path": wp.display,
                    "start": hunk.start,
                    "end": hunk.end,
                    "total_lines": total_lines,
                    "context_slice": numbered,
                    "actual_rev_short": before_rev_short,
                    "nearby_match_lines": nearby_match_lines,
                }),
            ));
        }

        let range_start = line_offsets[hunk.start - 1];
        let range_text = &before_text[range_start..line_offsets[hunk.end]];
        let (match_count, positions) = anchor_matches(range_text, &hunk.old_anchor);
        let located = match match_count {
            1 => {
                let (mut start, mut new_text) = (positions[0], hunk.new_text.as_str());
                let end = start + hunk.old_anchor.len();
                // 锚点以 \n 开头而此处是 \r\n：保留换行就原样不动，去掉换行就连 \r 一起去掉，不留孤立的 \r。
                // An anchor starting with \n on a \r\n break: keep the break untouched, or drop its \r as well.
                if hunk.old_anchor.starts_with('\n') && range_text[..start].ends_with('\r') {
                    match new_text.strip_prefix("\r\n").or_else(|| new_text.strip_prefix('\n')) {
                        Some(rest) => { start += 1; new_text = rest; }
                        None => start -= 1,
                    }
                }
                Some((start..end, if crlf { new_text.replace("\r\n", "\n").replace('\n', "\r\n") } else { new_text.to_owned() }))
            }
            0 => locate_anchor_with_eol_fallback(range_text, &hunk.old_anchor, &hunk.new_text),
            _ => None,
        };
        let Some((span, new_text)) = located else {
            return Err(build_anchor_mismatch_error(
                &wp.display,
                hunk,
                match_count,
                &lines,
                total_lines,
                &before_rev_short,
            ));
        };
        replacements.push((range_start + span.start..range_start + span.end, new_text, hunk));
    }

    // 改到同一段文字才算重叠；同一行上互不相交的两处可以一起改。
    // Only edits of the same text overlap; two separate places on one line are fine.
    replacements.sort_by_key(|(span, ..)| span.start);
    for w in replacements.windows(2) {
        let ((a, _, a_hunk), (b, _, b_hunk)) = (&w[0], &w[1]);
        if b.start < a.end {
            return Err(ToolsError::InvalidArgument(format!(
                "overlapping edits: lines [{}, {}] and [{}, {}] change the same text; merge them into one edit",
                a_hunk.start, a_hunk.end, b_hunk.start, b_hunk.end
            )));
        }
    }

    // 顺序重组替换后的全文 / Reassemble updated text from non-overlapping spans.
    let mut out_text = String::with_capacity(before_text.len());
    let mut cursor = 0usize;
    for (span, new_text, _) in &replacements {
        out_text.push_str(&before_text[cursor..span.start]);
        out_text.push_str(new_text);
        cursor = span.end;
    }
    out_text.push_str(&before_text[cursor..]);

    let after_bytes = encoding.encode(&out_text)?;
    let (after_blake3, after_rev_short) = compute_blake3(&after_bytes);
    let unified_diff = build_unified_diff(&wp.display, &before_text, &out_text);

    Ok(PreparedEdit {
        wp,
        before_bytes,
        before_rev_short,
        before_blake3,
        after_bytes,
        after_rev_short,
        after_blake3,
        unified_diff,
    })
}

/// h.write 调用参数 / Parameters for h.write.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteOptions {
    #[serde(default)]
    pub expected_rev: Option<String>,
    #[serde(default)]
    pub force: bool,
}

/// 准备就绪的 h.write 写盘计划 / Prepared h.write plan.
#[derive(Clone, Debug)]
pub struct PreparedWrite {
    pub wp: WorkspacePath,
    pub operation: ChangeOperation,
    pub force: bool,
    pub before_bytes: Option<Vec<u8>>,
    pub before_rev_short: Option<String>,
    pub before_blake3: Option<String>,
    pub after_bytes: Vec<u8>,
    pub after_rev_short: String,
    pub after_blake3: String,
    pub unified_diff: String,
}

/// 校验 h.write 乐观并发前提，计算内存 unified diff。
/// Validate h.write CAS preconditions and generate in-memory unified diff.
pub fn prepare_write(
    workspace_root: &Path,
    user_path: &str,
    content: &str,
    opts: WriteOptions,
) -> Result<PreparedWrite, ToolsError> {
    prepare_write_bytes(workspace_root, user_path, content, opts, None)
}

pub(crate) fn prepare_write_bytes(
    workspace_root: &Path, user_path: &str, content: &str, opts: WriteOptions,
    encoded: Option<Vec<u8>>,
) -> Result<PreparedWrite, ToolsError> {
    let wp = resolve_workspace_path(workspace_root, user_path)?;
    // 模型常把可选的 expected_rev 填成空串：视同未提供。
    // Models often send the optional expected_rev as "": treat blank as absent.
    let mut opts = opts;
    if opts.expected_rev.as_deref().is_some_and(|s| s.trim().is_empty()) {
        opts.expected_rev = None;
    }
    let mut encoding = crate::text_codec::Encoding::Utf8;
    let (operation, before_bytes, before_blake3, before_rev_short, before_text) = if wp.abs.exists()
    {
        let raw = fs::read(&wp.abs)?;
        let (full, short) = compute_blake3(&raw);
        // Full replacement only requires the raw revision and rollback bytes.
        let (text, detected) = crate::text_codec::decode(&raw).unwrap_or_else(|_| {
            (String::from_utf8_lossy(&raw).into_owned(), crate::text_codec::Encoding::Utf8)
        });
        encoding = detected;
        let lines = split_lines_preserve_ending(&text);
        let total_lines = lines.len();

        match opts.expected_rev.as_deref() {
            Some(exp) => {
                if exp != short && exp != full && !opts.force {
                    let slice_end = 15.min(total_lines.max(1));
                    let numbered = if total_lines == 0 {
                        String::new()
                    } else {
                        format_numbered_slice(&lines, 1, slice_end)
                    };
                    return Err(ToolsError::rejected(
                        RejectionCode::StaleRevision,
                        format!(
                            "stale revision on {}: expected {}, actual {}",
                            wp.display, exp, short
                        ),
                        json!({
                            "path": wp.display,
                            "expected_rev": exp,
                            "actual_rev_short": short,
                            "actual_blake3": full,
                            "slice": {
                                "start_line": 1,
                                "end_line": slice_end,
                                "numbered_lines": numbered,
                            }
                        }),
                    ));
                }
            }
            None if !opts.force => {
                // 目标文件已存在（可能由外部创建或修改）且未提供 expected_rev/force：拒绝盲覆盖。
                // Target exists without expected_rev or force: reject blind overwrite as STALE_REVISION.
                let slice_end = 15.min(total_lines.max(1));
                let numbered = if total_lines == 0 {
                    String::new()
                } else {
                    format_numbered_slice(&lines, 1, slice_end)
                };
                return Err(ToolsError::rejected(
                    RejectionCode::StaleRevision,
                    format!(
                        "refusing to overwrite existing file {} without matching expected_rev or force=true (actual rev: {})",
                        wp.display, short
                    ),
                    json!({
                        "path": wp.display,
                        "expected_rev": serde_json::Value::Null,
                        "actual_rev_short": short,
                        "actual_blake3": full,
                        "slice": {
                            "start_line": 1,
                            "end_line": slice_end,
                            "numbered_lines": numbered,
                        }
                    }),
                ));
            }
            None => {}
        }

        (
            ChangeOperation::Replace,
            Some(raw),
            Some(full),
            Some(short),
            text,
        )
    } else {
        if let Some(exp) = opts.expected_rev.as_deref() {
            if !opts.force {
                return Err(ToolsError::rejected(
                    RejectionCode::StaleRevision,
                    format!(
                        "stale revision on {}: expected {}, but file does not exist",
                        wp.display, exp
                    ),
                    json!({
                        "path": wp.display,
                        "expected_rev": exp,
                        "actual_rev_short": serde_json::Value::Null,
                        "actual_blake3": serde_json::Value::Null,
                    }),
                ));
            }
        }
        (ChangeOperation::Create, None, None, None, String::new())
    };

    // A clipped read still carries the file's real revision, so the check above lets it through and
    // the middle would be deleted. Shell output is often saved as a log, hence only refused in place
    // of a file and without force. An apply_patch update is built from the file itself.
    if encoded.is_none() {
        use crate::output_limit::{MARK, READ_MARK};
        let hole = |mark: &str| content.contains(mark.trim()) && !before_text.contains(mark.trim());
        if hole(READ_MARK) {
            return Err(ToolsError::InvalidArgument(format!(
                "refusing to write {}: the content still has \"{}\", so the missing middle would be deleted. Change just the lines you need with h.edit (the same expected_rev works), or read the whole file with h.read(path, {{force: true}}) and write that",
                wp.display, READ_MARK.trim()
            )));
        }
        if before_bytes.is_some() && !opts.force && hole(MARK) {
            return Err(ToolsError::InvalidArgument(format!(
                "refusing to replace {}: the content still has \"{}\", so its middle is missing. Change just the lines you need with h.edit, or pass force: true if a shortened copy is what you want",
                wp.display, MARK.trim()
            )));
        }
    }

    let normalized;
    let (content, after_bytes) = if let Some(bytes) = encoded {
        (content, bytes)
    } else {
        normalized = crate::text_codec::match_eol(&before_text, content);
        let bytes = encoding.encode(&normalized).unwrap_or_else(|_| normalized.as_bytes().to_vec());
        (normalized.as_str(), bytes)
    };
    let (after_blake3, after_rev_short) = compute_blake3(&after_bytes);
    let unified_diff = build_unified_diff(&wp.display, &before_text, content);

    Ok(PreparedWrite {
        wp,
        operation,
        force: opts.force,
        before_bytes,
        before_rev_short,
        before_blake3,
        after_bytes,
        after_rev_short,
        after_blake3,
        unified_diff,
    })
}

/// 使用 similar crate 在内存中生成统一 Diff / Generate in-memory unified diff with similar crate.
pub fn build_unified_diff(path_display: &str, before: &str, after: &str) -> String {
    TextDiff::from_lines(before, after)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path_display}"), &format!("b/{path_display}"))
        .to_string()
}

/// 原子写入磁盘文件（供内部显式回滚复原使用，外部哈希已在 rollback_entries 中校验）。
/// Atomically write bytes to disk (used by internal rollback after external-modification check).
pub fn atomic_write_bytes(abs_path: &Path, bytes: &[u8]) -> Result<(), ToolsError> {
    atomic_write_bytes_inner(abs_path, None, false, bytes)
}

/// 带 rename 前置无条件 CAS 校验的原子写入：即使上层传入 force: true（只放行修订号前置检查），
/// 落盘前仍必须核实磁盘真实状态与已采样的写前快照 expected_before_blake3 一致，防止无快照覆盖外部数据。
/// Atomic write with unconditional pre-rename CAS re-check against the sampled pre-write snapshot.
pub fn atomic_write_bytes_cas(
    abs_path: &Path,
    expected_before_blake3: Option<&str>,
    bytes: &[u8],
) -> Result<(), ToolsError> {
    atomic_write_bytes_inner(abs_path, expected_before_blake3, true, bytes)
}

fn check_atomic_replacement(
    abs_path: &Path,
    expected_blake3: &str,
) -> Result<fs::Metadata, ToolsError> {
    let meta = fs::symlink_metadata(abs_path).map_err(|_| {
        ToolsError::rejected(
            RejectionCode::StaleRevision,
            format!("target {} disappeared before atomic rename", abs_path.display()),
            json!({ "path": abs_path.display().to_string(), "expected_blake3": expected_blake3 }),
        )
    })?;
    if !meta.is_file() || is_reparse_or_symlink(&meta) {
        return Err(ToolsError::rejected(
            RejectionCode::StaleRevision,
            format!(
                "target {} is no longer a regular file before rename",
                abs_path.display()
            ),
            json!({ "path": abs_path.display().to_string(), "expected_blake3": expected_blake3 }),
        ));
    }
    let disk = fs::read(abs_path)?;
    let (disk_full, disk_short) = compute_blake3(&disk);
    if disk_full != expected_blake3 {
        return Err(ToolsError::rejected(
            RejectionCode::StaleRevision,
            format!(
                "external modification detected before rename on {}: expected {}, found {}",
                abs_path.display(),
                &expected_blake3[..8.min(expected_blake3.len())],
                disk_short
            ),
            json!({
                "path": abs_path.display().to_string(),
                "expected_blake3": expected_blake3,
                "actual_rev_short": disk_short,
                "actual_blake3": disk_full,
            }),
        ));
    }
    Ok(meta)
}

fn atomic_write_bytes_inner(
    abs_path: &Path,
    expected_before_blake3: Option<&str>,
    verify_cas: bool,
    bytes: &[u8],
) -> Result<(), ToolsError> {
    // A same-byte replacement still needs the on-disk CAS, but need not touch the inode.
    #[cfg(unix)]
    if let (true, Some(expected)) = (verify_cas, expected_before_blake3) {
        if blake3::hash(bytes).to_hex().as_str() == expected {
            fire_test_cancel_hook("before_atomic_path_lock");
            let lock = file_write_lock(abs_path)?;
            let _path_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            check_atomic_replacement(abs_path, expected)?;
            return Ok(());
        }
    }

    let parent = abs_path.parent().ok_or_else(|| {
        ToolsError::InvalidArgument(format!("path {} has no parent directory", abs_path.display()))
    })?;
    fs::create_dir_all(parent)?;

    let pid = std::process::id();
    let seq = TMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = abs_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(".harness-tmp-{file_name}-{pid}-{seq}"));
    #[cfg(unix)]
    let replacing = expected_before_blake3.is_some()
        || (!verify_cas && fs::symlink_metadata(abs_path).is_ok_and(|meta| meta.is_file()));

    let write_res = (|| -> Result<(), ToolsError> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if replacing {
            // Don't expose private file contents through the temporary path before applying its mode.
            options.mode(0o600);
        }
        let mut f = options.open(&tmp_path)?;
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
        #[cfg(not(unix))]
        drop(f);

        // Different gateways share the check-and-rename critical section for this path.
        fire_test_cancel_hook("before_atomic_path_lock");
        let lock = file_write_lock(abs_path)?;
        let _path_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        // 在 rename 前最后一刻无条件复核目标与写前快照一致，关闭 prepare I/O 窗口期的 TOCTOU 竞态。
        // Unconditionally re-verify disk state matches expected_before_blake3 right before rename.
        let _existing = match (verify_cas, expected_before_blake3) {
            (true, Some(expected)) => Some(check_atomic_replacement(abs_path, expected)?),
            (true, None) => {
                if fs::symlink_metadata(abs_path).is_ok() {
                    return Err(ToolsError::rejected(
                        RejectionCode::StaleRevision,
                        format!(
                            "target {} was created externally before atomic rename",
                            abs_path.display()
                        ),
                        json!({ "path": abs_path.display().to_string() }),
                    ));
                }
                None
            }
            (false, _) => None,
        };

        #[cfg(unix)]
        {
            if replacing {
                let existing = if verify_cas {
                    _existing
                } else {
                    // Rollback has already checked the live file against the journal.
                    Some(fs::symlink_metadata(abs_path)?).filter(fs::Metadata::is_file)
                };
                if let Some(meta) = existing {
                    // Keep rwx bits; changed bytes must not inherit setuid/setgid/sticky bits.
                    let mode = meta.permissions().mode() & 0o777;
                    f.set_permissions(fs::Permissions::from_mode(mode))?;
                }
            }
            drop(f);
        }
        fire_test_cancel_hook("before_atomic_rename");
        fs::rename(&tmp_path, abs_path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

#[test]
fn atomic_writes_to_one_path_serialize_revision_check_and_rename() {
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.txt");
    fs::write(&path, b"old").unwrap();
    let rev = compute_blake3(b"old").0;
    let (held, holding) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let first = {
        let path = path.clone();
        let rev = rev.clone();
        std::thread::spawn(move || {
            TEST_CANCEL_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "before_atomic_rename" {
                    held.send(()).unwrap();
                    let _ = resume.recv_timeout(Duration::from_secs(10));
                }
            })));
            atomic_write_bytes_cas(&path, Some(&rev), b"first")
        })
    };
    holding.recv_timeout(Duration::from_secs(10)).unwrap();
    let (attempt, attempting) = mpsc::channel();
    let (compared, comparing) = mpsc::channel();
    let alias = dir.path().join(".").join("shared.txt");
    let second = std::thread::spawn(move || {
        TEST_CANCEL_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(move |stage| {
            if stage == "before_atomic_path_lock" { attempt.send(()).unwrap(); }
            if stage == "before_atomic_rename" { compared.send(()).unwrap(); }
        })));
        atomic_write_bytes_cas(&alias, Some(&rev), b"second")
    });
    attempting.recv_timeout(Duration::from_secs(10)).unwrap();
    let second_checked_early = comparing.recv_timeout(Duration::from_millis(100)).is_ok();
    release.send(()).unwrap();
    first.join().unwrap().unwrap();
    assert!(!second_checked_early, "second writer checked the old revision before the first renamed");
    assert_eq!(second.join().unwrap().unwrap_err().rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fs::read(path).unwrap(), b"first");
}

#[cfg(unix)]
#[test]
fn unchanged_unix_write_rechecks_revision_without_staging_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unchanged.txt");
    fs::write(&path, b"original").unwrap();
    let expected = compute_blake3(b"original").0;
    let target = path.clone();
    TEST_CANCEL_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |stage| {
            if stage == "before_atomic_path_lock" {
                assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
                fs::write(&target, b"external").unwrap();
            }
        }));
    });
    let result = atomic_write_bytes_cas(&path, Some(&expected), b"original");
    TEST_CANCEL_HOOK.with(|slot| *slot.borrow_mut() = None);
    assert_eq!(
        result.unwrap_err().rejection_code(),
        Some(RejectionCode::StaleRevision)
    );
    assert_eq!(fs::read(&path).unwrap(), b"external");
}

#[cfg(unix)]
#[test]
fn unix_replacement_stages_private_file_contents_with_private_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private.txt");
    fs::write(&path, b"original").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let expected = compute_blake3(b"original").0;
    let root = dir.path().to_owned();
    TEST_CANCEL_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |stage| {
            if stage == "before_atomic_path_lock" {
                let temp = fs::read_dir(&root)
                    .unwrap()
                    .map(|entry| entry.unwrap())
                    .find(|entry| {
                        entry.file_name().to_string_lossy().starts_with(".harness-tmp-")
                    })
                    .expect("find staged replacement");
                assert_eq!(temp.metadata().unwrap().permissions().mode() & 0o077, 0);
            }
        }));
    });
    let result = atomic_write_bytes_cas(&path, Some(&expected), b"changed");
    TEST_CANCEL_HOOK.with(|slot| *slot.borrow_mut() = None);
    result.unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
        0o600
    );
}

/// 原子删除磁盘文件（不存在则忽略）/ Remove a file on disk if it exists.
pub fn atomic_remove_file(abs_path: &Path) -> Result<(), ToolsError> {
    match fs::remove_file(abs_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ToolsError::Io(err)),
    }
}

/// Remove a regular non-symlink file under `file_write_lock` with pre-delete BLAKE3 CAS verification.
pub(crate) fn atomic_remove_file_cas(
    abs_path: &Path,
    expected_before_blake3: &str,
) -> Result<(), ToolsError> {
    fire_test_cancel_hook("before_atomic_path_lock");
    let lock = file_write_lock(abs_path)?;
    let _path_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    check_atomic_replacement(abs_path, expected_before_blake3)?;
    fire_test_cancel_hook("before_atomic_remove");
    match fs::remove_file(abs_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(ToolsError::rejected(
            RejectionCode::StaleRevision,
            format!("target {} disappeared before atomic delete", abs_path.display()),
            json!({ "path": abs_path.display().to_string(), "expected_blake3": expected_before_blake3 }),
        )),
        Err(err) => Err(ToolsError::Io(err)),
    }
}

fn split_lines_preserve_ending(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split_inclusive('\n').collect()
    }
}

fn normalize_crlf_with_map(text: &str) -> (String, Vec<usize>) {
    let mut norm = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len() + 1);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            map.push(i);
            norm.push('\n');
            i += 2;
        } else {
            let ch = text[i..].chars().next().expect("valid utf-8 boundary");
            let clen = ch.len_utf8();
            for b in 0..clen {
                map.push(i + b);
            }
            norm.push(ch);
            i += clen;
        }
    }
    map.push(bytes.len());
    (norm, map)
}

/// KMP over UTF-8 bytes preserves overlaps in O(hay + needle) time. A match
/// necessarily begins on a UTF-8 boundary. Keep only the first five offsets
/// for diagnostics, but retain the exact count even on repetitive input.
fn anchor_matches(hay: &str, needle: &str) -> (usize, Vec<usize>) {
    if needle.is_empty() || needle.len() > hay.len() {
        return (0, Vec::new());
    }
    let needle = needle.as_bytes();
    let mut prefix = vec![0usize; needle.len()];
    let mut matched = 0;
    for i in 1..needle.len() {
        while matched > 0 && needle[i] != needle[matched] {
            matched = prefix[matched - 1];
        }
        matched += usize::from(needle[i] == needle[matched]);
        prefix[i] = matched;
    }

    let mut count = 0;
    let mut offsets = Vec::new();
    matched = 0;
    for (i, byte) in hay.bytes().enumerate() {
        while matched > 0 && byte != needle[matched] {
            matched = prefix[matched - 1];
        }
        matched += usize::from(byte == needle[matched]);
        if matched == needle.len() {
            count += 1;
            if offsets.len() < 5 {
                offsets.push(i + 1 - matched);
            }
            matched = prefix[matched - 1];
        }
    }
    (count, offsets)
}

/// 换行归一后定位锚点，返回它在原文中的字节范围和按该处换行风格写好的新文本。
/// Locate an anchor after EOL normalisation: its byte span in the original text and the new text in that place's EOL style.
fn locate_anchor_with_eol_fallback(
    range_text: &str,
    old_anchor: &str,
    new_text: &str,
) -> Option<(std::ops::Range<usize>, String)> {
    if old_anchor.is_empty() {
        return None;
    }
    let norm_anchor = old_anchor.replace("\r\n", "\n");
    let (norm_range, norm_to_orig) = normalize_crlf_with_map(range_text);
    let (_, positions) = anchor_matches(&norm_range, &norm_anchor);
    let [norm_start] = positions[..] else {
        return None;
    };
    let norm_end = norm_start + norm_anchor.len();
    let orig_start = norm_to_orig[norm_start];
    let orig_end = norm_to_orig[norm_end];

    let crlf_count = range_text.matches("\r\n").count();
    let total_lf = range_text.bytes().filter(|&b| b == b'\n').count();
    let lf_only_count = total_lf.saturating_sub(crlf_count);
    let normalized_new = if crlf_count > lf_only_count {
        new_text.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        new_text.replace("\r\n", "\n")
    };
    Some((orig_start..orig_end, normalized_new))
}

/// 锚点在 [start, end] 内找不到（含越界、含 CRLF 归一后仍找不到），但在全文恰好出现一次时，
/// 返回覆盖这次出现的新行范围；其余情况返回 None，保持原行为。
/// Returns the line span of the anchor's single whole-file occurrence when it misses the given range.
fn relocate_unique_anchor(hunk: &EditHunk, lines: &[&str], total_lines: usize) -> Option<(usize, usize)> {
    if hunk.old_anchor.is_empty() || total_lines == 0 {
        return None;
    }
    let in_bounds = hunk.start >= 1 && hunk.end >= hunk.start && hunk.end <= total_lines;
    if in_bounds {
        let range_text = lines[(hunk.start - 1)..hunk.end].concat();
        let norm_range = range_text.replace("\r\n", "\n");
        let norm_anchor = hunk.old_anchor.replace("\r\n", "\n");
        if range_text.contains(&hunk.old_anchor) || norm_range.contains(&norm_anchor) {
            return None;
        }
    }
    let full = lines.concat();
    let (norm_full, norm_to_orig) = normalize_crlf_with_map(&full);
    let norm_anchor = hunk.old_anchor.replace("\r\n", "\n");
    let (_, positions) = anchor_matches(&norm_full, &norm_anchor);
    let [norm_start] = positions[..] else {
        return None;
    };
    let orig_start = norm_to_orig[norm_start];
    let orig_last = norm_to_orig[norm_start + norm_anchor.len()] - 1;
    let mut offset = 0usize;
    let (mut start_line, mut end_line) = (0usize, 0usize);
    for (i, line) in lines.iter().enumerate() {
        let next = offset + line.len();
        if start_line == 0 && orig_start < next {
            start_line = i + 1;
        }
        if orig_last < next {
            end_line = i + 1;
            break;
        }
        offset = next;
    }
    (start_line >= 1 && end_line >= start_line).then_some((start_line, end_line))
}

fn find_nearby_match_lines(
    lines: &[&str],
    start: usize,
    end: usize,
    total_lines: usize,
    old_anchor: &str,
) -> Vec<usize> {
    if total_lines == 0 || old_anchor.is_empty() {
        return Vec::new();
    }
    let norm_anchor = old_anchor.replace("\r\n", "\n");
    let first_line = norm_anchor.split('\n').next().unwrap_or("");
    if first_line.is_empty() {
        return Vec::new();
    }
    let win_start = start.saturating_sub(15).max(1);
    let win_end = end.saturating_add(15).min(total_lines);
    if win_start > win_end {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for ln in win_start..=win_end {
        if strip_line_ending(lines[ln - 1]).contains(first_line) {
            hits.push(ln);
        }
    }
    hits
}

fn build_anchor_mismatch_error(
    display_path: &str,
    hunk: &EditHunk,
    match_count: usize,
    lines: &[&str],
    total_lines: usize,
    actual_rev_short: &str,
) -> ToolsError {
    let ctx_start = hunk.start.saturating_sub(3).max(1);
    let ctx_end = (hunk.end + 3).min(total_lines);
    let numbered = format_numbered_slice(lines, ctx_start, ctx_end);
    let nearby_match_lines = if match_count == 0 {
        find_nearby_match_lines(lines, hunk.start, hunk.end, total_lines, &hunk.old_anchor)
    } else {
        Vec::new()
    };

    let hint = if match_count > 1 {
        "hint: narrow [start, end] or include more context lines in old_anchor".to_owned()
    } else if !nearby_match_lines.is_empty() {
        let joined = nearby_match_lines
            .iter()
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        format!("hint: anchor first line found near line(s) [{joined}]")
    } else {
        "hint: check context_slice and actual_rev_short in error detail".to_owned()
    };

    ToolsError::rejected(
        RejectionCode::AnchorMismatch,
        format!(
            "anchor mismatch on {} lines [{}, {}]: matched {} times (must be exactly 1); {}",
            display_path, hunk.start, hunk.end, match_count, hint
        ),
        json!({
            "path": display_path,
            "start": hunk.start,
            "end": hunk.end,
            "match_count": match_count,
            "context_slice": numbered,
            "actual_rev_short": actual_rev_short,
            "nearby_match_lines": nearby_match_lines,
        }),
    )
}

fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn format_numbered_slice_with_cancel(
    lines: &[&str],
    start_1: usize,
    end_1: usize,
    cancel: Option<&CancelToken>,
) -> Result<String, ToolsError> {
    if lines.is_empty() || start_1 > end_1 || start_1 > lines.len() {
        return Ok(String::new());
    }
    let s = start_1.max(1);
    let e = end_1.min(lines.len());
    let mut out = Vec::with_capacity(e - s + 1);
    for ln in s..=e {
        if (ln - s) & 0xff == 0 {
            check_cancelled(cancel, "read slice formatting cancelled")?;
        }
        out.push(format!("{}: {}", ln, strip_line_ending(lines[ln - 1])));
    }
    Ok(out.join("\n"))
}

fn format_numbered_slice(lines: &[&str], start_1: usize, end_1: usize) -> String {
    format_numbered_slice_with_cancel(lines, start_1, end_1, None)
        .expect("uncancellable slice formatting cannot be cancelled")
}

// --- 精确 Glob 路径过滤（正则已交由线性时间 regex crate 执行）---
// --- Exact Glob path filter (regex matching delegated to linear-time regex crate) ---

/// Matching is against paths relative to the workspace root, so a pattern written from the root ("./x" or an
/// absolute path) is rewritten to "./x". The mark stays because a bare "*.rs" matches names in any directory.
fn anchor_glob(workspace_root: &Path, pat: String) -> Result<String, ToolsError> {
    let path = Path::new(&pat);
    let rel = match path.components().next() {
        Some(Component::Prefix(_) | Component::RootDir) => {
            let (canon, lexical) = cached_workspace_roots(workspace_root)?;
            strip_prefix_case_aware(path, &canon)
                .or_else(|()| strip_prefix_case_aware(path, &lexical))
        }
        Some(Component::CurDir) => strip_prefix_case_aware(path, Path::new("")),
        _ if path.components().any(|c| c == Component::ParentDir) => Err(()),
        _ => return Ok(pat),
    };
    rel.map(|parts| format!("./{}", parts.join("/")))
        .map_err(|()| ToolsError::PathEscape {
            path: pat,
            root: Some(strip_verbatim_prefix(workspace_root).display().to_string()),
        })
}

fn parse_glob_pattern(workspace_root: &Path, glob: &str) -> Result<Vec<String>, ToolsError> {
    if glob.is_empty() {
        return Err(ToolsError::InvalidArgument(
            "glob pattern must be non-empty".to_owned(),
        ));
    }
    let normalized = glob.replace('\\', "/");
    let mut work = vec![normalized];
    let mut expanded = Vec::new();

    while let Some(pat) = work.pop() {
        if let Some((open, close)) = find_innermost_brace_pair(&pat) {
            let prefix = &pat[..open];
            let suffix = &pat[close + 1..];
            for alt in pat[open + 1..close].split(',') {
                if work.len() + expanded.len() >= MAX_GLOB_EXPANSIONS {
                    return Err(ToolsError::InvalidArgument(
                        "glob brace expansion exceeded limit".to_owned(),
                    ));
                }
                work.push(format!("{prefix}{alt}{suffix}"));
            }
        } else {
            expanded.push(anchor_glob(workspace_root, pat)?);
        }
    }
    Ok(expanded)
}

fn find_innermost_brace_pair(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut last_open = None;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'{' {
            last_open = Some(i);
        } else if b == b'}' {
            if let Some(open) = last_open {
                return Some((open, i));
            }
        }
    }
    None
}

fn glob_matches(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|p| {
        if !p.contains('/') {
            let file_name = path.rsplit('/').next().unwrap_or(path);
            wildcard_match(p.as_bytes(), file_name.as_bytes())
        } else {
            wildcard_match(
                p.strip_prefix("./").unwrap_or(p).as_bytes(),
                path.as_bytes(),
            )
        }
    })
}

#[derive(Clone, Copy, Debug)]
enum GlobTok {
    DoubleStarSlash,
    DoubleStar,
    Star,
    Question,
    Lit(u8),
}

fn tokenize_glob(pat: &[u8]) -> Vec<GlobTok> {
    let mut toks = Vec::new();
    let mut i = 0usize;
    while i < pat.len() {
        if i + 1 < pat.len() && pat[i] == b'*' && pat[i + 1] == b'*' {
            while i < pat.len() && pat[i] == b'*' {
                i += 1;
            }
            if i < pat.len() && pat[i] == b'/' {
                i += 1;
                toks.push(GlobTok::DoubleStarSlash);
            } else {
                toks.push(GlobTok::DoubleStar);
            }
        } else if pat[i] == b'*' {
            while i < pat.len() && pat[i] == b'*' {
                i += 1;
            }
            toks.push(GlobTok::Star);
        } else if pat[i] == b'?' {
            i += 1;
            toks.push(GlobTok::Question);
        } else {
            toks.push(GlobTok::Lit(pat[i]));
            i += 1;
        }
    }
    toks
}

/// 精确路径 Glob 匹配：'*' 与 '?' 绝不跨越 '/'，仅 '**' / '**/' 跨目录边界。
/// Exact path glob matching: '*' and '?' never cross '/'; only '**' / '**/' spans directories.
fn wildcard_match(pat: &[u8], text: &[u8]) -> bool {
    // Fast path for the most common patterns: `*.ext` and `**/*.ext` with literal suffix.
    if let Some(suffix) = pat.strip_prefix(b"**/*") {
        if !suffix.iter().any(|&b| b == b'*' || b == b'?' || b == b'/') {
            return text.ends_with(suffix);
        }
    } else if let Some(suffix) = pat.strip_prefix(b"*") {
        if !suffix.iter().any(|&b| b == b'*' || b == b'?' || b == b'/') {
            return text.ends_with(suffix) && !text[..text.len() - suffix.len()].contains(&b'/');
        }
    }

    let toks = tokenize_glob(pat);
    let m = toks.len();
    let n = text.len();
    let mut next_row = vec![false; n + 1];
    let mut curr_row = vec![false; n + 1];
    next_row[n] = true;

    for i in (0..m).rev() {
        match toks[i] {
            GlobTok::DoubleStarSlash => {
                // in_seg：位于某个目录段内部，必须吃到下一个 '/' 才能退出到后续 token，
                // 保证 '**/' 只匹配完整目录段，不会在文件名中途停下。
                let mut in_seg = false;
                for j in (0..=n).rev() {
                    in_seg = j < n
                        && if text[j] == b'/' {
                            next_row[j + 1] || curr_row[j + 1]
                        } else {
                            in_seg
                        };
                    curr_row[j] = next_row[j] || in_seg;
                }
            }
            GlobTok::DoubleStar => {
                for j in (0..=n).rev() {
                    curr_row[j] = next_row[j] || (j < n && curr_row[j + 1]);
                }
            }
            GlobTok::Star => {
                for j in (0..=n).rev() {
                    curr_row[j] = next_row[j] || (j < n && text[j] != b'/' && curr_row[j + 1]);
                }
            }
            GlobTok::Question => {
                curr_row[n] = false;
                for j in 0..n {
                    curr_row[j] = text[j] != b'/' && next_row[j + 1];
                }
            }
            GlobTok::Lit(c) => {
                curr_row[n] = false;
                for j in 0..n {
                    curr_row[j] = text[j] == c && next_row[j + 1];
                }
            }
        }
        std::mem::swap(&mut curr_row, &mut next_row);
    }

    next_row[0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Arc;
    use tempfile::TempDir;

    struct HookReset;
    impl Drop for HookReset {
        fn drop(&mut self) {
            TEST_CANCEL_HOOK.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    #[test]
    fn glob_aborts_early_when_cancelled_mid_walk() {
        let tmp = TempDir::new().expect("tempdir");
        for i in 0..30 {
            let p = tmp.path().join(format!("dir_{i:02}/f_{i:02}.rs"));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"fn sample() {}\n").unwrap();
        }

        let token = CancelToken::new();
        let tok_clone = token.clone();
        let visited = Arc::new(AtomicUsize::new(0));
        let visited_clone = Arc::clone(&visited);
        TEST_CANCEL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "walk_entry" && visited_clone.fetch_add(1, AtomicOrdering::SeqCst) == 3 {
                    tok_clone.cancel();
                }
            }));
        });
        let _reset = HookReset;

        let err = glob_workspace_with_cancel(
            tmp.path(),
            "**/*.rs",
            GlobOptions::default(),
            Some(&token),
        )
        .expect_err("mid-walk cancellation must abort glob");
        assert!(matches!(err, ToolsError::Cancelled(_)), "unexpected err: {err:?}");
        assert!(
            visited.load(AtomicOrdering::SeqCst) < 15,
            "walk should stop early after cancellation, visited={}",
            visited.load(AtomicOrdering::SeqCst)
        );
    }

    #[test]
    fn double_star_slash_matches_only_whole_directory_segments() {
        let m = |pat: &str, path: &str| glob_matches(&[pat.to_owned()], path);
        assert!(!m("**/test_*.py", "src/mytest_x.py"));
        assert!(!m("**/index.ts", "src/reindex.ts"));
        assert!(!m("**/Cargo.toml", "xCargo.toml"));
        assert!(!m("src/**/b.rs", "src/a/xb.rs"));
        assert!(m("**/test_*.py", "test_a.py"));
        assert!(m("**/test_*.py", "a/b/test_a.py"));
        assert!(m("src/**/b.rs", "src/b.rs"));
        assert!(m("src/**/b.rs", "src/a/c/b.rs"));
        assert!(m("**/*.rs", "a/b.rs"));
        assert!(m("a/**/", "a/b/"));

        let tmp = TempDir::new().expect("tempdir");
        for rel in ["src/mytest_x.py", "tests/test_a.py"] {
            let p = tmp.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"pass\n").unwrap();
        }
        let res = glob_workspace(tmp.path(), "**/test_*.py", GlobOptions::default()).unwrap();
        assert_eq!(res.files, vec!["tests/test_a.py".to_owned()]);
    }

    #[test]
    fn grep_aborts_early_when_cancelled_mid_walk_and_mid_scan() {
        let tmp = TempDir::new().expect("tempdir");
        for i in 0..30 {
            let p = tmp.path().join(format!("pkg/f_{i:02}.rs"));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"needle line\n").unwrap();
        }

        // Case A: cancelled mid-directory-walk
        {
            let token = CancelToken::new();
            let tok_clone = token.clone();
            let walk_hits = Arc::new(AtomicUsize::new(0));
            let walk_clone = Arc::clone(&walk_hits);
            TEST_CANCEL_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |stage| {
                    if stage == "walk_entry" && walk_clone.fetch_add(1, AtomicOrdering::SeqCst) == 3 {
                        tok_clone.cancel();
                    }
                }));
            });
            let _reset = HookReset;

            let err = grep_workspace_with_cancel(
                tmp.path(),
                "needle",
                GrepOptions::default(),
                Some(&token),
            )
            .expect_err("mid-walk cancellation must abort grep");
            assert!(matches!(err, ToolsError::Cancelled(_)), "unexpected err: {err:?}");
            assert!(walk_hits.load(AtomicOrdering::SeqCst) < 15);
        }

        // Case B: walk finishes, then cancelled mid-file-scan
        {
            let token = CancelToken::new();
            let tok_clone = token.clone();
            let scanned = Arc::new(AtomicUsize::new(0));
            let scanned_clone = Arc::clone(&scanned);
            TEST_CANCEL_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |stage| {
                    if stage == "grep_file" && scanned_clone.fetch_add(1, AtomicOrdering::SeqCst) == 2 {
                        tok_clone.cancel();
                    }
                }));
            });
            let _reset = HookReset;

            let err = grep_workspace_with_cancel(
                tmp.path(),
                "needle",
                GrepOptions::default(),
                Some(&token),
            )
            .expect_err("mid-scan cancellation must abort grep");
            assert!(matches!(err, ToolsError::Cancelled(_)), "unexpected err: {err:?}");
            assert_eq!(scanned.load(AtomicOrdering::SeqCst), 3);
        }
    }

    #[test]
    fn prepare_edit_eol_fallback_crlf_file_with_lf_anchor() {
        let tmp = TempDir::new().expect("tempdir");
        let file = tmp.path().join("crlf.txt");
        let initial = b"alpha\r\nbeta\r\ngamma\r\n";
        fs::write(&file, initial).unwrap();
        let (_, rev) = compute_blake3(initial);

        let prepared = prepare_edit(
            tmp.path(),
            "crlf.txt",
            vec![EditHunk {
                start: 1,
                end: 3,
                old_anchor: "alpha\nbeta".to_owned(),
                new_text: "alpha\nbeta_updated".to_owned(),
            }],
            &rev,
        )
        .expect("CRLF file with LF anchor should succeed via EOL fallback");

        assert_eq!(
            String::from_utf8(prepared.after_bytes).unwrap(),
            "alpha\r\nbeta_updated\r\ngamma\r\n"
        );
    }

    #[test]
    fn string_edit_contract_failure_overlap_and_mixed_eol() {
        let tmp = TempDir::new().expect("tempdir");
        // 1. 多块中任一块失败：整体报错，文件字节不变，不产生部分修改。
        let initial: &[u8] = b"a = 1\nb = 2\nc = 3\n";
        fs::write(tmp.path().join("m.py"), initial).unwrap();
        let (_, rev) = compute_blake3(initial);
        let err = resolve_edit_args(tmp.path(), "m.py", json!([{"old": "a = 1", "new": "z"}, {"old": "nope", "new": "y"}]), None, true).unwrap_err();
        assert!(err.to_string().contains("found 0"), "{err}");
        let bad_line = prepare_edit(tmp.path(), "m.py", vec![
            EditHunk { start: 1, end: 1, old_anchor: "a = 1".into(), new_text: "z".into() },
            EditHunk { start: 3, end: 3, old_anchor: "nope".into(), new_text: "y".into() },
        ], &rev);
        assert!(bad_line.is_err());
        assert_eq!(fs::read(tmp.path().join("m.py")).unwrap(), initial);

        // 2. 同一行两个互不相交的子串可以一起改（先后顺序、紧挨着都行）；改到同一段文字才报重叠。
        fs::write(tmp.path().join("o.py"), b"x = 1; y = 2\n").unwrap();
        let edit = |edits: Value| {
            let (h, r) = resolve_edit_args(tmp.path(), "o.py", edits, None, true).unwrap();
            prepare_edit(tmp.path(), "o.py", h, &r).map(|p| String::from_utf8(p.after_bytes).unwrap())
        };
        assert_eq!(edit(json!([{"old": "y = 2", "new": "y = 8"}, {"old": "x = 1", "new": "x = 9"}])).unwrap(), "x = 9; y = 8\n");
        assert_eq!(edit(json!([{"old": "x = 1;", "new": "x = 9,"}, {"old": " y = 2", "new": ""}])).unwrap(), "x = 9,\n");
        for same in [json!([{"old": "x = 1; y", "new": "a"}, {"old": "y = 2", "new": "b"}]), json!([{"old": "x = 1", "new": "a"}, {"old": "x = 1", "new": "b"}])] {
            let err = edit(same).unwrap_err();
            assert!(err.to_string().contains("overlapping edits: lines [1, 1] and [1, 1]"), "{err}");
        }
        // 行号块的行范围可以相交，只要锚点不相交；CRLF 文件里跨行的块也按原文位置算。
        fs::write(tmp.path().join("w.py"), b"a\r\nb; c\r\nd\r\n").unwrap();
        let (_, r) = compute_blake3(b"a\r\nb; c\r\nd\r\n");
        let out = prepare_edit(tmp.path(), "w.py", vec![
            EditHunk { start: 1, end: 3, old_anchor: "c\nd".into(), new_text: "C\nD".into() },
            EditHunk { start: 1, end: 2, old_anchor: "a\nb".into(), new_text: "A\nB".into() },
        ], &r).unwrap().after_bytes;
        assert_eq!(out, b"A\r\nB; C\r\nD\r\n".to_vec());

        // 3. 混合 CRLF/LF：只改命中区域，范围外字节原样保留，不整体换行。
        let mixed: &[u8] = b"a\r\nb\nc = 1\r\nd\ne\r\n";
        fs::write(tmp.path().join("e.py"), mixed).unwrap();
        let (h, r) = resolve_edit_args(tmp.path(), "e.py", json!([{"old": "c = 1", "new": "c = 2"}]), None, true).unwrap();
        let out = prepare_edit(tmp.path(), "e.py", h, &r).unwrap().after_bytes;
        assert_eq!(out, b"a\r\nb\nc = 2\r\nd\ne\r\n".to_vec());
        // 跨 LF 与 CRLF 行的多行 old（用 LF 书写）也只影响命中的两行。
        let (h, r) = resolve_edit_args(tmp.path(), "e.py", json!([{"old": "b\nc = 1\nd", "new": "B\nD"}]), None, true).unwrap();
        let out = prepare_edit(tmp.path(), "e.py", h, &r).unwrap().after_bytes;
        assert!(out.starts_with(b"a\r\n") && out.ends_with(b"e\r\n"), "{:?}", String::from_utf8_lossy(&out));
        assert_eq!(fs::read(tmp.path().join("e.py")).unwrap(), mixed);

        // 4. old 以多字节字符结尾（中文、全角标点）不能崩，末行仍按最后一个字符所在行算。
        fs::write(tmp.path().join("z.md"), "标题\n第一行。\n第二行”\n尾\n").unwrap();
        let (h, r) = resolve_edit_args(tmp.path(), "z.md", json!([{"old": "第一行。", "new": "改过。"}]), None, true).unwrap();
        assert_eq!((h[0].start, h[0].end), (2, 2));
        assert_eq!(prepare_edit(tmp.path(), "z.md", h, &r).unwrap().after_bytes, "标题\n改过。\n第二行”\n尾\n".as_bytes());
        let (h, _) = resolve_edit_args(tmp.path(), "z.md", json!([{"old": "第一行。\n第二行”", "new": "x"}]), None, true).unwrap();
        assert_eq!((h[0].start, h[0].end), (2, 3));
        let (h, _) = resolve_edit_args(tmp.path(), "z.md", json!([{"old": "第一行。\n", "new": "x\n"}]), None, true).unwrap();
        assert_eq!((h[0].start, h[0].end), (2, 2));
    }

    #[test]
    fn crlf_anchor_starting_with_a_newline_replaces_the_whole_line_break() {
        let tmp = TempDir::new().expect("tempdir");
        fs::write(tmp.path().join("n.py"), b"a\r\nb\r\nc\r\n").unwrap();
        let (h, r) = resolve_edit_args(tmp.path(), "n.py", json!([{"old": "\nb", "new": "\nB"}]), None, true).unwrap();
        assert_eq!(String::from_utf8(prepare_edit(tmp.path(), "n.py", h, &r).unwrap().after_bytes).unwrap(), "a\r\nB\r\nc\r\n");
        let (h, r) = resolve_edit_args(tmp.path(), "n.py", json!([{"old": "\nb", "new": " b"}]), None, true).unwrap();
        assert_eq!(String::from_utf8(prepare_edit(tmp.path(), "n.py", h, &r).unwrap().after_bytes).unwrap(), "a b\r\nc\r\n");
        // 换行风格混用的文件：命中处原来的换行不变。
        fs::write(tmp.path().join("n.py"), b"a\r\nb\nc\n").unwrap();
        let (h, r) = resolve_edit_args(tmp.path(), "n.py", json!([{"old": "\nb", "new": "\nB"}]), None, true).unwrap();
        assert_eq!(String::from_utf8(prepare_edit(tmp.path(), "n.py", h, &r).unwrap().after_bytes).unwrap(), "a\r\nB\nc\n");
    }

    #[test]
    fn resolve_edit_args_string_hunks_only_when_enabled() {
        let tmp = TempDir::new().expect("tempdir");
        let initial = b"a = 1\r\nb = 2\r\ndef save():\r\n    pass\r\nb = 2\r\n";
        fs::write(tmp.path().join("s.py"), initial).unwrap();
        let (_, rev) = compute_blake3(initial);
        // 关闭时保持原契约：字符串块与缺 rev 都报错。
        assert!(resolve_edit_args(tmp.path(), "s.py", json!([{"old": "def save():", "new": "x"}]), Some(rev.clone()), false).is_err());
        assert!(resolve_edit_args(tmp.path(), "s.py", json!([{"start": 1, "end": 1, "old_anchor": "a", "new_text": "b"}]), None, false).is_err());
        // 开启：唯一字符串定位到行号，rev 由宿主取；多行 old 用 LF 也能对上 CRLF 文件。
        let (h, r) = resolve_edit_args(tmp.path(), "s.py", json!({"old": "def save():\n    pass", "new": "def store():\n    return 1"}), None, true).unwrap();
        assert_eq!(r, rev);
        assert_eq!((h[0].start, h[0].end), (3, 4));
        let prepared = prepare_edit(tmp.path(), "s.py", h, &r).unwrap();
        assert_eq!(String::from_utf8(prepared.after_bytes).unwrap(), "a = 1\r\nb = 2\r\ndef store():\r\n    return 1\r\nb = 2\r\n");
        // 不唯一时拒绝并给出行号；与行号块混用可行；显式 rev 仍走 CAS。
        let err = resolve_edit_args(tmp.path(), "s.py", json!([{"old": "b = 2", "new": "c"}]), None, true).unwrap_err();
        assert!(err.to_string().contains("found 2"), "{err}");
        let (h, r2) = resolve_edit_args(tmp.path(), "s.py", json!([{"old": "a = 1", "new": "a = 9"}, {"start": 3, "end": 3, "old_anchor": "save", "new_text": "keep"}]), Some(rev.clone()), true).unwrap();
        assert_eq!((h[0].start, h[1].start, r2.as_str()), (1, 3, rev.as_str()));
        // 含行号块却不传 rev：开关开启时也必须拒绝（混用或纯行号都一样）。
        let mixed = resolve_edit_args(tmp.path(), "s.py", json!([{"old": "a = 1", "new": "a = 9"}, {"start": 3, "end": 3, "old_anchor": "save", "new_text": "keep"}]), None, true).unwrap_err();
        assert!(mixed.to_string().contains("expected_rev"), "{mixed}");
        let line_only = resolve_edit_args(tmp.path(), "s.py", json!([{"start": 3, "end": 3, "old_anchor": "save", "new_text": "keep"}]), None, true).unwrap_err();
        assert!(line_only.to_string().contains("expected_rev"), "{line_only}");
        let (_, r) = resolve_edit_args(tmp.path(), "s.py", json!([{"old": "a = 1", "new": "z"}]), Some("deadbeef".into()), true).unwrap();
        assert!(prepare_edit(tmp.path(), "s.py", vec![EditHunk { start: 1, end: 1, old_anchor: "a = 1".into(), new_text: "z".into() }], &r).is_err());
    }

    #[test]
    fn prepare_edit_relocates_unique_anchor_after_line_shift() {
        let tmp = TempDir::new().expect("tempdir");
        let file = tmp.path().join("shift.py");
        let initial = b"a = 1\r\nb = 2\r\n\r\ndef save():\r\n    pass\r\n";
        fs::write(&file, initial).unwrap();
        let (_, rev) = compute_blake3(initial);
        // 模型以为 def 在第 3 行（实际第 4 行）；锚点全文唯一，应自动定位。
        let prepared = prepare_edit(
            tmp.path(),
            "shift.py",
            vec![EditHunk { start: 3, end: 3, old_anchor: "def save():".to_owned(), new_text: "def store():".to_owned() }],
            &rev,
        )
        .expect("unique anchor outside range should relocate");
        assert_eq!(String::from_utf8(prepared.after_bytes).unwrap(), "a = 1\r\nb = 2\r\n\r\ndef store():\r\n    pass\r\n");
        // 越界行号同样按唯一锚点定位；多行锚点用 LF 写也能对上 CRLF 文件。
        let prepared = prepare_edit(
            tmp.path(),
            "shift.py",
            vec![EditHunk { start: 40, end: 41, old_anchor: "def save():\n    pass".to_owned(), new_text: "def save():\n    return 1".to_owned() }],
            &rev,
        )
        .expect("out-of-bounds range with unique anchor should relocate");
        assert_eq!(String::from_utf8(prepared.after_bytes).unwrap(), "a = 1\r\nb = 2\r\n\r\ndef save():\r\n    return 1\r\n");
    }

    #[test]
    fn prepare_edit_does_not_relocate_ambiguous_anchor() {
        let tmp = TempDir::new().expect("tempdir");
        let file = tmp.path().join("dup.txt");
        let initial = b"x\nfoo\ny\nfoo\n";
        fs::write(&file, initial).unwrap();
        let (_, rev) = compute_blake3(initial);
        let err = prepare_edit(
            tmp.path(),
            "dup.txt",
            vec![EditHunk { start: 1, end: 1, old_anchor: "foo".to_owned(), new_text: "bar".to_owned() }],
            &rev,
        )
        .err()
        .expect("ambiguous anchor must still be rejected");
        assert!(format!("{err:?}").contains("AnchorMismatch") || format!("{err}").contains("anchor mismatch"), "{err:?}");
    }

    #[test]
    fn edit_anchor_uniqueness_counts_overlapping_occurrences() {
        let tmp = TempDir::new().expect("tempdir");
        let initial = b"a\n}\n}\n}\n";
        fs::write(tmp.path().join("o.rs"), initial).unwrap();
        let (_, rev) = compute_blake3(initial);
        let is_mismatch = |err: &ToolsError| {
            format!("{err:?}").contains("AnchorMismatch") || format!("{err}").contains("anchor mismatch")
        };
        // "}\n}" 在第 2 行与第 3 行各出现一次（互相重叠），不能当作唯一。
        let err = resolve_edit_args(tmp.path(), "o.rs", json!([{"old": "}\n}", "new": "X"}]), None, true).unwrap_err();
        assert!(err.to_string().contains("found 2"), "{err}");
        let err = prepare_edit(tmp.path(), "o.rs", vec![
            EditHunk { start: 2, end: 4, old_anchor: "}\n}".into(), new_text: "X".into() },
        ], &rev).err().expect("overlapping duplicate anchor must be rejected");
        assert!(is_mismatch(&err), "{err:?}");
        // CRLF 文件 + LF 锚点走换行回退路径，同样拒绝；范围外重定位也不得选中其一。
        let crlf = b"a\r\n}\r\n}\r\n}\r\n";
        fs::write(tmp.path().join("c.rs"), crlf).unwrap();
        let (_, rev) = compute_blake3(crlf);
        for (start, end) in [(2, 4), (1, 1)] {
            let err = prepare_edit(tmp.path(), "c.rs", vec![
                EditHunk { start, end, old_anchor: "}\n}".into(), new_text: "X".into() },
            ], &rev).err().expect("overlapping duplicate anchor must be rejected");
            assert!(is_mismatch(&err), "{err:?}");
        }
        assert_eq!(anchor_matches("\u{e9}\u{e9}\u{e9}", "\u{e9}\u{e9}"), (2, vec![0, 2]));
        let (count, sample) = anchor_matches(&"a".repeat(131072), &"a".repeat(65536));
        assert_eq!(count, 65537);
        assert_eq!(sample, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn prepare_edit_eol_fallback_mixed_eol_preserves_untouched_lines() {
        let tmp = TempDir::new().expect("tempdir");
        let file = tmp.path().join("mixed.txt");
        // Line 1: LF, Line 2: CRLF, Line 3: CRLF, Line 4: LF.
        let initial = b"line1\nline2\r\nline3\r\nline4\n";
        fs::write(&file, initial).unwrap();
        let (_, rev) = compute_blake3(initial);

        // Slice [1, 3] has 2 CRLF ("line2\r\n", "line3\r\n") and 1 LF ("line1\n") -> dominant CRLF.
        // Matching "line2\nline3" via EOL fallback must preserve line1's LF and line4's LF untouched.
        let prepared = prepare_edit(
            tmp.path(),
            "mixed.txt",
            vec![EditHunk {
                start: 1,
                end: 3,
                old_anchor: "line2\nline3".to_owned(),
                new_text: "line2_new\nline3_new".to_owned(),
            }],
            &rev,
        )
        .expect("mixed EOL slice with unique normalized match should succeed");

        assert_eq!(
            String::from_utf8(prepared.after_bytes).unwrap(),
            "line1\nline2_new\r\nline3_new\r\nline4\n"
        );
    }

    #[test]
    fn prepare_edit_eol_fallback_rejects_ambiguous_normalized_matches() {
        let tmp = TempDir::new().expect("tempdir");
        let file = tmp.path().join("dup.txt");
        let initial = b"foo\r\nbar\r\nfoo\r\nbar\r\n";
        fs::write(&file, initial).unwrap();
        let (_, rev) = compute_blake3(initial);

        let err = prepare_edit(
            tmp.path(),
            "dup.txt",
            vec![EditHunk {
                start: 1,
                end: 4,
                old_anchor: "foo\nbar".to_owned(),
                new_text: "baz\nqux".to_owned(),
            }],
            &rev,
        )
        .expect_err("multiple normalized matches in [start, end] must still fail");

        assert_eq!(err.rejection_code(), Some(RejectionCode::AnchorMismatch));
        let detail = err.rejection_detail().expect("detail");
        assert_eq!(detail["actual_rev_short"], rev);
    }

    #[test]
    fn prepare_edit_exact_match_preserves_bytes_unchanged() {
        let tmp = TempDir::new().expect("tempdir");
        let file = tmp.path().join("exact.txt");
        // Mixed EOL: exact match with LF new_text must NOT be altered to CRLF.
        let initial = b"head\r\ntarget\r\nkeep\n";
        fs::write(&file, initial).unwrap();
        let (_, rev) = compute_blake3(initial);

        let prepared = prepare_edit(
            tmp.path(),
            "exact.txt",
            vec![EditHunk {
                start: 1,
                end: 3,
                old_anchor: "target\r\n".to_owned(),
                new_text: "replaced\n".to_owned(),
            }],
            &rev,
        )
        .expect("exact match should succeed");

        assert_eq!(
            String::from_utf8(prepared.after_bytes).unwrap(),
            "head\r\nreplaced\nkeep\n"
        );
    }

    #[test]
    fn prepare_edit_anchor_mismatch_includes_rev_and_nearby_match_lines() {
        let tmp = TempDir::new().expect("tempdir");
        let file = tmp.path().join("nearby.txt");
        let initial = b"l1\r\nl2\r\nl3\r\nl4\r\nl5\r\nl6\r\nl7\r\nfn target_fn() {\r\n    body();\r\n}\r\nl11\r\n";
        fs::write(&file, initial).unwrap();
        let (_, rev) = compute_blake3(initial);

        let err = prepare_edit(
            tmp.path(),
            "nearby.txt",
            vec![EditHunk {
                start: 1,
                end: 3,
                // 首行在第 8 行附近，但整段锚点全文都对不上：不会被重定位，仍要给出附近行提示。
                old_anchor: "fn target_fn() {\n    missing();".to_owned(),
                new_text: "fn other() {}".to_owned(),
            }],
            &rev,
        )
        .expect_err("anchor that matches nowhere must fail");

        assert_eq!(err.rejection_code(), Some(RejectionCode::AnchorMismatch));
        let detail = err.rejection_detail().expect("detail");
        assert_eq!(detail["match_count"], 0);
        assert_eq!(detail["actual_rev_short"], rev);
        assert_eq!(detail["nearby_match_lines"], json!([8]));
        assert!(
            err.to_string().contains("hint: anchor first line found near line(s) [8]"),
            "unexpected message: {err}"
        );
    }

    #[test]
    fn glob_filters_before_symlink_metadata_and_canonicalize() {
        let tmp = TempDir::new().expect("tempdir");
        for i in 0..20 {
            fs::write(tmp.path().join(format!("note_{i:02}.txt")), b"noise\n").unwrap();
        }
        fs::create_dir_all(tmp.path().join("src")).unwrap();
        fs::write(tmp.path().join("src/a.rs"), b"pub fn a() {}\n").unwrap();
        fs::write(tmp.path().join("src/b.rs"), b"pub fn b() {}\n").unwrap();

        let stat_hits = Arc::new(AtomicUsize::new(0));
        let stat_clone = Arc::clone(&stat_hits);
        TEST_CANCEL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "walk_stat_and_canon" {
                    stat_clone.fetch_add(1, AtomicOrdering::SeqCst);
                }
            }));
        });
        let _reset = HookReset;

        let res = glob_workspace(tmp.path(), "**/*.rs", GlobOptions::default()).unwrap();
        assert_eq!(res.files, vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()]);
        assert_eq!(
            stat_hits.load(AtomicOrdering::SeqCst),
            2,
            "glob must filter out non-matching .txt files before symlink_metadata/canonicalize"
        );

        stat_hits.store(0, AtomicOrdering::SeqCst);
        let grep_res = grep_workspace(
            tmp.path(),
            "pub fn",
            GrepOptions {
                glob: Some("**/*.rs".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(grep_res.returned_count, 2);
        assert_eq!(
            stat_hits.load(AtomicOrdering::SeqCst),
            2,
            "grep with glob must also filter non-matching files before stat/canonicalize"
        );
    }

    #[test]
    fn grep_skips_blake3_hashing_on_zero_match_files() {
        let tmp = TempDir::new().expect("tempdir");
        for i in 0..10 {
            let content = if i == 4 {
                "line one\nUNIQUE_MATCH_NEEDLE\nline three\n"
            } else {
                "just ordinary text without the token\n"
            };
            fs::write(tmp.path().join(format!("f_{i:02}.rs")), content.as_bytes()).unwrap();
        }

        let hash_hits = Arc::new(AtomicUsize::new(0));
        let hash_clone = Arc::clone(&hash_hits);
        TEST_CANCEL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "grep_blake3_hash" {
                    hash_clone.fetch_add(1, AtomicOrdering::SeqCst);
                }
            }));
        });
        let _reset = HookReset;

        let res = grep_workspace(tmp.path(), "UNIQUE_MATCH_NEEDLE", GrepOptions::default()).unwrap();
        assert_eq!(res.returned_count, 1);
        assert_eq!(res.matches[0].path, "f_04.rs");
        assert_eq!(
            res.matches[0].rev_short,
            compute_blake3(b"line one\nUNIQUE_MATCH_NEEDLE\nline three\n").1
        );
        assert_eq!(
            hash_hits.load(AtomicOrdering::SeqCst),
            1,
            "only the 1 matching file should be BLAKE3-hashed; 0-match files must be skipped"
        );
    }

    #[test]
    fn read_stream_stops_at_end_line_for_fast_and_hashed_modes() {
        let tmp = TempDir::new().expect("tempdir");
        let mut body = String::new();
        for i in 1..=500 {
            body.push_str(&format!("line {i:03}\n"));
        }
        fs::write(tmp.path().join("many.txt"), body.as_bytes()).unwrap();
        let (expected_full, expected_short) = compute_blake3(body.as_bytes());

        let parse_stopped = Arc::new(AtomicUsize::new(0));
        let io_stopped = Arc::new(AtomicUsize::new(0));
        let p_clone = Arc::clone(&parse_stopped);
        let i_clone = Arc::clone(&io_stopped);
        TEST_CANCEL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage| {
                if stage == "read_line_parse_stopped" {
                    p_clone.fetch_add(1, AtomicOrdering::SeqCst);
                }
                if stage == "read_stream_stopped" {
                    i_clone.fetch_add(1, AtomicOrdering::SeqCst);
                }
            }));
        });
        let _reset = HookReset;

        // 1. Standard read_file_with_cancel stops line parsing at end=4 while preserving full blake3 & total_lines.
        let hashed = read_file_with_cancel(
            tmp.path(),
            "many.txt",
            ReadOptions {
                start: Some(2),
                end: Some(4),
                outline_only: false,
            },
            None,
        )
        .unwrap();
        assert_eq!(parse_stopped.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(hashed.content, "line 002\nline 003\nline 004\n");
        assert_eq!(hashed.numbered_content, "2: line 002\n3: line 003\n4: line 004");
        assert_eq!(hashed.total_lines, 500);
        assert_eq!(hashed.blake3, expected_full);
        assert_eq!(hashed.rev_short, expected_short);

        // 2. read_file_slice_without_hash stops disk I/O immediately at end=4.
        let fast = read_file_slice_without_hash(
            tmp.path(),
            "many.txt",
            ReadOptions {
                start: Some(2),
                end: Some(4),
                outline_only: false,
            },
            None,
        )
        .unwrap();
        assert_eq!(io_stopped.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(fast.content, "line 002\nline 003\nline 004\n");
        assert_eq!(fast.numbered_content, "2: line 002\n3: line 003\n4: line 004");
        assert_eq!(fast.total_lines, 4);
        assert_eq!(fast.bytes, body.len() as u64);
        assert!(fast.blake3.is_empty());
        assert!(fast.rev_short.is_empty());
    }
}
