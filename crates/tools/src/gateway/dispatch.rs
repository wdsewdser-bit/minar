//! Calls by name, the way the model makes them, and the reads and searches behind them.

use std::path::Path;

use serde::Deserialize;
use serde_json::{json, Value};

use super::ToolGateway;
use crate::files::{
    glob_workspace_with_cancel, grep_workspace_with_cancel, read_file_with_cancel, GlobOptions, GlobResult,
    GrepOptions, GrepResult, ReadOptions, ReadResult, WriteOptions,
};
use crate::ToolsError;

impl ToolGateway {
    /// Unified JSON tool dispatcher (supports both classic_tools and h.* names).
    pub fn call_tool(&mut self, name: &str, args: Value) -> Result<Value, ToolsError> {
        self.call_tool_with_cancel(name, args, None)
    }

    /// Dispatch with the owning turn's process cancellation token.
    pub fn call_tool_with_cancel(
        &mut self,
        name: &str,
        args: Value,
        cancel: Option<crate::CancelToken>,
    ) -> Result<Value, ToolsError> {
        if cancel.as_ref().is_some_and(crate::CancelToken::is_cancelled) {
            return Err(ToolsError::Cancelled("CANCELLED: tool call cancelled before execution".to_owned()));
        }
        // In here, because the caller holds the lock of the gateway.
        crate::contain_panic(name, || self.dispatch(name, args, cancel))
    }

    fn dispatch(&mut self, name: &str, args: Value, cancel: Option<crate::CancelToken>) -> Result<Value, ToolsError> {
        match name {
            "browser" | "h.browser" => self.browser.call(args, Some(self.store.clone()), cancel),
            "read" | "h.read" => {
                #[derive(Deserialize)]
                struct Args {
                    path: String,
                    #[serde(default)]
                    start: Option<usize>,
                    #[serde(default)]
                    end: Option<usize>,
                    #[serde(default)]
                    outline_only: bool,
                    #[serde(default)]
                    force: bool,
                }
                let a: Args = serde_json::from_value(args)?;
                let res = self.read_with_cancel(
                    &a.path,
                    ReadOptions { start: a.start, end: a.end, outline_only: a.outline_only },
                    cancel.as_ref(),
                )?;
                let mut value = serde_json::to_value(res)?;
                if !a.force {
                    let cap = crate::model_view::MAX_BYTES;
                    for key in ["content", "numbered_content"] {
                        if let Some(text) =
                            value[key].as_str().filter(|s| s.len() > cap && s.chars().nth(cap).is_some())
                        {
                            value[key] =
                                json!(crate::output_limit::clip_with(text, cap, crate::output_limit::READ_MARK));
                            value["output_truncated"] = json!(true);
                        }
                    }
                    if value["output_truncated"] == true {
                        if let Some(obj) = value.as_object_mut() {
                            obj.remove("outline");
                        }
                        value["hint"] = json!("Middle omitted, so h.write will not take this text. Read a smaller start/end line range, or the whole file with force: true; check rev_short.");
                    }
                }
                Ok(value)
            }
            "grep" | "h.grep" | "glob" | "h.glob" => Self::search(&self.workspace_root, name, args, cancel),
            "edit" | "h.edit" => {
                #[derive(Deserialize)]
                struct Args {
                    path: String,
                    edits: Value,
                    #[serde(default)]
                    expected_rev: Option<String>,
                }
                let mut a: Args = serde_json::from_value(args)?;
                let corrected = if self.features.text_pictures {
                    crate::files::correct_copied_edits(self.workspace_root(), &a.path, &mut a.edits)
                } else {
                    0
                };
                let (edits, rev) =
                    crate::files::resolve_edit_args(self.workspace_root(), &a.path, a.edits, a.expected_rev)?;
                let mut res = serde_json::to_value(self.edit(&a.path, edits, &rev)?)?;
                if corrected > 0 {
                    res["note"] = json!(format!(
                        "{corrected} old text(s) differed from the file in spaces, backticks or the width of marks; the characters of the file were kept."
                    ));
                }
                Ok(res)
            }
            "write" | "h.write" => {
                #[derive(Deserialize)]
                struct Args {
                    path: String,
                    content: String,
                    #[serde(default)]
                    expected_rev: Option<String>,
                    #[serde(default)]
                    force: bool,
                }
                let a: Args = serde_json::from_value(args)?;
                let res =
                    self.write(&a.path, &a.content, WriteOptions { expected_rev: a.expected_rev, force: a.force })?;
                Ok(serde_json::to_value(res)?)
            }
            "apply_patch" | "h.apply_patch" => {
                #[derive(Deserialize)]
                struct Args {
                    patch: String,
                    #[serde(default)]
                    partial: bool,
                }
                let a: Args = serde_json::from_value(args)?;
                Ok(serde_json::to_value(self.apply_patch_with_options(&a.patch, a.partial)?)?)
            }
            "bash" | "h.bash" => {
                let mut res = self.prepare_bash_call(args, cancel)?()?;
                self.finish_bash(&mut res);
                Ok(serde_json::to_value(res)?)
            }
            "daemon_start" | "h.daemon_start" | "daemon_logs" | "h.daemon_logs" | "daemon_stop" | "h.daemon_stop" => {
                Self::daemon_call(&self.daemons, name, args)
            }
            "evidence_slice" | "h.evidence_slice" => self.evidence_slice_from_args_with_caller(None, &args, "classic"),
            "verify_targets" | "h.verify_targets" => {
                let res = self.verify_targets_from_args(&args, cancel)?;
                Ok(serde_json::to_value(res)?)
            }
            "patch_proof" | "h.patch_proof" => self.patch_proof_from_args(&args),
            other => Err(ToolsError::InvalidArgument(format!("unknown tool name: {other}"))),
        }
    }

    /// Copy only the handles required for I/O; never wait on a process under the gateway lock.
    pub fn independent_call(
        &self,
        name: &str,
        args: Value,
        cancel: Option<crate::CancelToken>,
    ) -> impl FnOnce() -> Result<Value, ToolsError> + Send + 'static {
        let root = self.workspace_root.clone();
        let daemons = self.daemons.clone();
        let name = name.to_owned();
        move || {
            if cancel.as_ref().is_some_and(crate::CancelToken::is_cancelled) {
                return Err(ToolsError::Cancelled("tool call cancelled before execution".into()));
            }
            match name.strip_prefix("h.").unwrap_or(&name) {
                "grep" | "glob" => Self::search(&root, &name, args, cancel),
                _ => Self::daemon_call(&daemons, &name, args),
            }
        }
    }

    fn search(root: &Path, name: &str, args: Value, cancel: Option<crate::CancelToken>) -> Result<Value, ToolsError> {
        match name {
            "grep" | "h.grep" => {
                #[derive(Deserialize)]
                struct Args {
                    pattern: String,
                    #[serde(default)]
                    path: Option<String>,
                    #[serde(default)]
                    glob: Option<String>,
                    #[serde(default)]
                    context_lines: usize,
                    #[serde(default)]
                    max_matches: Option<usize>,
                }
                let a: Args = serde_json::from_value(args)?;
                let res = grep_workspace_with_cancel(
                    root,
                    &a.pattern,
                    GrepOptions {
                        path: a.path,
                        glob: a.glob,
                        context_lines: a.context_lines,
                        max_matches: a.max_matches,
                        max_line_chars: (name == "grep").then_some(2_000),
                    },
                    cancel.as_ref(),
                )?;
                Ok(serde_json::to_value(res)?)
            }
            "glob" | "h.glob" => {
                #[derive(Deserialize)]
                struct Args {
                    pattern: String,
                    #[serde(default)]
                    path: Option<String>,
                    #[serde(default)]
                    max_files: Option<usize>,
                }
                let a: Args = serde_json::from_value(args)?;
                let res = glob_workspace_with_cancel(
                    root,
                    &a.pattern,
                    GlobOptions { path: a.path, max_files: a.max_files },
                    cancel.as_ref(),
                )?;
                Ok(serde_json::to_value(res)?)
            }
            _ => Err(ToolsError::InvalidArgument("not a search tool".into())),
        }
    }

    /// h.read: lines of a file, or its outline, with the revision.
    pub fn read(&self, path: &str, opts: ReadOptions) -> Result<ReadResult, ToolsError> {
        self.read_with_cancel(path, opts, None)
    }

    /// Cancellable variant of read.
    pub fn read_with_cancel(
        &self,
        path: &str,
        opts: ReadOptions,
        cancel: Option<&crate::CancelToken>,
    ) -> Result<ReadResult, ToolsError> {
        for sess in
            [self.attachment_session.as_deref(), self.fallback_attachment_session.as_deref()].into_iter().flatten()
        {
            if let Some(result) =
                crate::attachment_reads::read_attachment(&self.store, Some(sess), path, opts.clone(), cancel)
            {
                return result;
            }
        }
        read_file_with_cancel(&self.workspace_root, path, opts, cancel)
    }

    /// h.grep: a regex search in the workspace (path, glob, context_lines, max_matches).
    pub fn grep(&self, pattern: &str, opts: GrepOptions) -> Result<GrepResult, ToolsError> {
        self.grep_with_cancel(pattern, opts, None)
    }

    /// Cancellable variant of grep.
    pub fn grep_with_cancel(
        &self,
        pattern: &str,
        opts: GrepOptions,
        cancel: Option<&crate::CancelToken>,
    ) -> Result<GrepResult, ToolsError> {
        grep_workspace_with_cancel(&self.workspace_root, pattern, opts, cancel)
    }

    /// h.glob: list workspace files matching a glob pattern.
    pub fn glob(&self, pattern: &str, opts: GlobOptions) -> Result<GlobResult, ToolsError> {
        self.glob_with_cancel(pattern, opts, None)
    }

    /// Cancellable variant of glob.
    pub fn glob_with_cancel(
        &self,
        pattern: &str,
        opts: GlobOptions,
        cancel: Option<&crate::CancelToken>,
    ) -> Result<GlobResult, ToolsError> {
        glob_workspace_with_cancel(&self.workspace_root, pattern, opts, cancel)
    }
}
