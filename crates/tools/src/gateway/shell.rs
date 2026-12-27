//! Shell commands: the arguments of a call, and the handle to the whole output of a result.

use harness_store::EvidenceHandleMeta;
use harness_types::ToolSurfaceMode;
use serde::de::IgnoredAny;
use serde::Deserialize;
use serde_json::{json, Value};

use super::write::write_lease;
use super::ToolGateway;
use crate::exec::{execute_bash, BashOptions, BashResult, BashShell, REST_OF_OUTPUT};
use crate::ToolsError;

/// Arguments of one `bash` call. Approval and execution both read this parsed form, and a field that plays
/// no part in the run is an error: it must not reach the user in place of the command.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BashCall {
    pub cmd: String,
    pub cwd: Option<String>,
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub shell: BashShell,
    #[serde(default)]
    pub pipefail: bool,
    // Part of the advertised schema, but used up by the dispatcher.
    #[serde(default, rename = "rationale")]
    _rationale: IgnoredAny,
    #[serde(default, rename = "background")]
    _background: IgnoredAny,
    #[serde(default, rename = "foreground_wait_ms")]
    _foreground_wait_ms: IgnoredAny,
}

impl BashCall {
    pub fn parse(args: &Value) -> Result<Self, ToolsError> {
        Self::deserialize(args).map_err(|error| ToolsError::InvalidArgument(format!("bash: {error}")))
    }
}

impl ToolGateway {
    pub fn bash(&mut self, cmd: &str, opts: BashOptions) -> Result<BashResult, ToolsError> {
        let mut res = self.prepare_bash(cmd.to_owned(), opts)()?;
        self.finish_bash(&mut res);
        Ok(res)
    }

    pub fn prepare_bash_call(
        &self,
        args: Value,
        cancel: Option<crate::CancelToken>,
    ) -> Result<impl FnOnce() -> Result<BashResult, ToolsError> + Send + 'static, ToolsError> {
        let a = BashCall::parse(&args)?;
        Ok(self.prepare_bash(
            a.cmd,
            BashOptions {
                cwd: a.cwd,
                timeout_ms: a.timeout_ms,
                shell: a.shell,
                pipefail: a.pipefail,
                cancel,
                ..Default::default()
            },
        ))
    }

    /// Snapshot execution dependencies while holding the gateway lock, then run without it.
    pub fn prepare_bash(
        &self,
        cmd: String,
        opts: BashOptions,
    ) -> impl FnOnce() -> Result<BashResult, ToolsError> + Send + 'static {
        let (lock, root, features, jobs, store) = (
            self.write_lock(),
            self.workspace_root.clone(),
            self.features.clone(),
            self.jobs.clone(),
            self.store.clone(),
        );
        move || {
            // Arbitrary shell writes cannot be predicted. Serialize admission only;
            // file tools use path locks and revision CAS at the actual write.
            drop(write_lease(&lock, "cannot execute h.bash", json!({ "cmd": cmd }))?);
            execute_bash(&root, &cmd, opts, &features, &jobs, Some(&store))
        }
    }

    pub fn finish_bash(&self, res: &mut BashResult) {
        self.maybe_issue_bash_evidence_handle(res, "bash");
    }

    fn maybe_issue_bash_evidence_handle(&self, res: &mut BashResult, source_tool: &str) {
        let Some(sid) = self.attachment_session.as_deref() else {
            return;
        };
        let Some(ref blob) = res.output_ref else {
            return;
        };
        let merged_not_interleaved = !res.stdout.trim_end_matches(&['\r', '\n'][..]).is_empty()
            && !res.stderr.trim_end_matches(&['\r', '\n'][..]).is_empty();
        let captured_bytes = usize::try_from(blob.bytes).unwrap_or(res.stdout.len() + res.stderr.len());
        if let Ok(handle) = self.store.issue_evidence_handle(
            sid,
            &blob.blake3,
            EvidenceHandleMeta {
                captured_bytes,
                stdout_truncated: res.stdout_truncated,
                stderr_truncated: res.stderr_truncated,
                stdout_lossy: res.stdout_lossy,
                stderr_lossy: res.stderr_lossy,
                streams_merged_not_interleaved: merged_not_interleaved,
                source_tool: source_tool.to_owned(),
            },
        ) {
            res.evidence_handle = Some(handle.clone());
            if res.status != crate::exec::ExecStatus::Succeeded {
                res.evidence_hint = Some(format!(
                    "Full captured output is available via evidence_slice({{ handle: \"{handle}\", anchor: \"tail\" }})."
                ));
            } else if res.compressed && self.features.tool_surface_mode != ToolSurfaceMode::ClassicTools {
                // Scripts often print this text alone. Once they are over, their `stdout` is gone.
                let rest = format!("{REST_OF_OUTPUT}, later h.evidence_slice({{handle: \"{handle}\"}})");
                res.output = res.output.replacen(REST_OF_OUTPUT, &rest, 1);
            }
        }
    }
}
