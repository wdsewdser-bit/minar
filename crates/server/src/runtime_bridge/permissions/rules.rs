//! What an approval is about, and which calls an "always allow" rule covers.

use super::*;

/// Restriction of an "always allow" rule: exactly one of a directory or a command prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleScope {
    pub directory: String,
    pub command_prefix: String,
}

impl RuleScope {
    pub fn parse(rule: &Value) -> Result<Self> {
        let obj = rule.as_object().ok_or_else(Error::invalid)?;
        // Other restriction kinds (resources, expiry, ...) stay unsupported: never silently broaden them.
        if obj.keys().any(|k| k != "directory" && k != "command_prefix") {
            return Err(Error::rpc(
                -32019,
                "PERMISSION_RULE_UNSUPPORTED: only directory / command_prefix can restrict a rule",
            ));
        }
        let get = |key: &str| match obj.get(key) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(s)) if s.len() <= 1024 && !s.trim().is_empty() => Ok(s.trim().to_owned()),
            _ => Err(Error::invalid()),
        };
        let (directory, command_prefix) = (get("directory")?, get("command_prefix")?);
        if directory.is_empty() == command_prefix.is_empty() {
            return Err(Error::invalid());
        }
        if !directory.is_empty() {
            let p = Path::new(&directory);
            if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
                return Err(Error::invalid());
            }
        }
        Ok(Self { directory, command_prefix })
    }
}

/// What one call is approved for, and what a scoped rule is matched against: the command it runs or the paths it
/// writes. Only fields the tool really uses count, so no other field can stand in for them. Relative paths are
/// resolved against the workspace, so that a directory rule matches them and symlinks can be followed.
pub(in crate::runtime_bridge) fn approval_resources(tool: &str, input: &Value, workspace_root: Option<&Path>) -> Value {
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let resolved = |raw: &str| match workspace_root {
        Some(root) if !Path::new(raw).is_absolute() => root.join(raw).to_string_lossy().into_owned(),
        _ => raw.to_owned(),
    };
    match canonical_permission_action(tool) {
        "bash" | "daemon_start" => text("cmd").map_or_else(|| json!([]), |cmd| json!([cmd])),
        "write" | "edit" | "image_gen" => text("path").map_or_else(|| json!([]), |path| json!([resolved(path)])),
        "makefun_deliver" => text("repo").map_or_else(|| json!([]), |repo| json!([resolved(repo)])),
        "apply_patch" => {
            let paths = text("patch").and_then(harness_tools::patch_paths).unwrap_or_default();
            paths.iter().map(|path| resolved(path)).collect()
        }
        "verify_targets" => input.get("targets").filter(|targets| targets.is_array()).cloned().unwrap_or(json!([])),
        _ => json!([]),
    }
}

const COMMAND_CHAIN_CHARS: &[char] = &[';', '&', '|', '`', '$', '<', '>', '\n', '\r', '(', ')', '{', '}'];

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            if !rest.starts_with("UNC\\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

/// Canonicalize an absolute path (resolving symlinks on the target or nearest existing ancestor).
/// Fails closed (returns `None`) if the path contains `..` or hits a dangling/unresolvable symlink.
fn canonicalize_scope_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let mut current = path.to_path_buf();
    let mut tail = Vec::new();
    loop {
        match std::fs::symlink_metadata(&current) {
            Ok(_) => {
                // Existing path or symlink: must canonicalize cleanly (rejects dangling symlinks).
                let mut resolved = strip_windows_verbatim(std::fs::canonicalize(&current).ok()?);
                for part in tail.into_iter().rev() {
                    resolved.push(part);
                }
                return Some(resolved);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let name = current.file_name()?.to_os_string();
                tail.push(name);
                if !current.pop() {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
}

/// The path as rules compare it: links resolved, and case ignored on Windows.
fn scope_path(path: &str) -> Option<PathBuf> {
    let path = canonicalize_scope_path(Path::new(path))?;
    Some(if cfg!(windows) { PathBuf::from(path.to_string_lossy().to_lowercase()) } else { path })
}

/// What one call is about: its command or the paths it writes. Paths are resolved once, however many rules ask.
pub(super) struct ApprovalItems<'a> {
    items: Vec<&'a str>,
    paths: std::cell::OnceCell<Option<Vec<PathBuf>>>,
}

impl<'a> ApprovalItems<'a> {
    pub(super) fn new(items: Vec<&'a str>) -> Self {
        Self { items, paths: Default::default() }
    }

    /// A scoped rule has to match every item. A command prefix matches whole words and never a command that chains or
    /// substitutes other commands; a directory matches resolved paths below it.
    pub(super) fn covered_by(&self, directory: &str, prefix: &str) -> bool {
        if self.items.is_empty() {
            return false;
        }
        if !prefix.is_empty() {
            return self.items.iter().map(|item| item.trim()).all(|item| {
                !item.contains(COMMAND_CHAIN_CHARS)
                    && item
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
            });
        }
        let Some(directory) = scope_path(directory) else { return false };
        let paths = self.paths.get_or_init(|| self.items.iter().map(|item| scope_path(item)).collect());
        paths.as_ref().is_some_and(|paths| paths.iter().all(|path| path.starts_with(&directory)))
    }
}

/// The narrowest lasting rule that still covers this call, offered beside "always allow everything of this kind".
/// `None` when no such rule would match it: chained commands, MCP tools, browser hosts, relative paths.
pub(super) fn suggested_rule(action: &str, resources: &Value) -> Option<Value> {
    let items: Vec<&str> = resources.as_array()?.iter().map(Value::as_str).collect::<Option<_>>()?;
    let first = items.first()?.trim();
    let rule = if canonical_permission_action(action) == "bash" {
        json!({"command_prefix": command_rule_prefix(first)?})
    } else if is_file_write_tool(action) {
        // A whole drive is never "the folder this file is in".
        let dir = Path::new(first).parent().filter(|dir| dir.parent().is_some())?;
        json!({"directory": dir})
    } else {
        return None;
    };
    let scope = RuleScope::parse(&rule).ok()?;
    ApprovalItems::new(items).covered_by(&scope.directory, &scope.command_prefix).then_some(rule)
}

/// `cargo test` of `cargo test -p x`, `npm run build` of `npm run build --watch`. An option in second place says nothing
/// about what is touched (`rm -rf target`, `powershell -ExecutionPolicy Bypass …`), so that rule is the whole command.
fn command_rule_prefix(command: &str) -> Option<&str> {
    let mut end = command.len();
    let mut at = 0;
    for (n, word) in command.split_whitespace().enumerate() {
        at += command[at..].find(word)? + word.len();
        if n > 0 && word.starts_with(['-', '/']) {
            break;
        }
        if n > 0 && word != "run" {
            end = at;
            break;
        }
    }
    let prefix = &command[..end];
    (!prefix.is_empty() && !prefix.contains(['"', '\'', '`', '='])).then_some(prefix)
}
