//! Patches over several files: all of it applies, or nothing does.

use harness_types::RejectionCode;
use serde_json::{json, Value};

use super::write::{write_lease, FileMutationResult};
use super::ToolGateway;
use crate::apply_patch::Planned;
use crate::ToolsError;

impl ToolGateway {
    /// h.apply_patch: checks the whole patch in memory first and writes only if every file passes.
    pub fn apply_patch(&mut self, patch: &str) -> Result<Vec<FileMutationResult>, ToolsError> {
        self.apply_patch_with_options(patch, false)
    }

    /// h.apply_patch, file by file on request:
    /// - partial == false: writes only if everything passes; otherwise every failing file is reported and nothing is written.
    /// - partial == true: commits the files that pass at once; the error then lists `applied` and `failed`.
    pub fn apply_patch_with_options(
        &mut self,
        patch: &str,
        partial: bool,
    ) -> Result<Vec<FileMutationResult>, ToolsError> {
        let ops = crate::apply_patch::parse(patch)?;
        let lock = self.write_lock();
        let _guard = write_lease(&lock, "cannot apply patch", json!({}))?;
        if !partial {
            let planned = crate::apply_patch::plan(&self.workspace_root, ops)?;
            return self.commit_planned_actions(planned);
        }

        let batch = crate::apply_patch::plan_batch(&self.workspace_root, ops);
        let mut applied_results: Vec<FileMutationResult> = Vec::with_capacity(batch.valid.len());
        let mut failed_entries: Vec<Value> = batch
            .errors
            .iter()
            .map(|e| {
                json!({
                    "path": e.path,
                    "error": e.message,
                    "detail": e.detail,
                })
            })
            .collect();
        let mut failure_messages: Vec<String> = batch.errors.iter().map(|e| e.message.clone()).collect();

        for op in batch.valid {
            let op_path = op.path;
            match self.commit_planned_actions(op.actions) {
                Ok(mut res) => applied_results.append(&mut res),
                Err(err) => {
                    let msg = err.to_string();
                    failed_entries.push(json!({
                        "path": op_path,
                        "error": msg,
                        "detail": err.rejection_detail(),
                    }));
                    failure_messages.push(msg);
                }
            }
        }

        if failed_entries.is_empty() {
            return Ok(applied_results);
        }

        let applied_summary: Vec<Value> = applied_results
            .iter()
            .map(|r| {
                json!({
                    "path": r.path,
                    "operation": r.operation,
                    "after_rev_short": r.after_rev_short,
                })
            })
            .collect();
        let applied_paths: Vec<&str> = applied_results.iter().map(|r| r.path.as_str()).collect();
        let mut msg = String::new();
        if !applied_paths.is_empty() {
            msg.push_str(&format!(
                "apply_patch(partial): committed {} file(s): {}; {} file(s) failed:\n",
                applied_paths.len(),
                applied_paths.join(", "),
                failure_messages.len()
            ));
        } else {
            msg.push_str(&format!(
                "apply_patch(partial): 0 files committed; {} file(s) failed:\n",
                failure_messages.len()
            ));
        }
        for (idx, fm) in failure_messages.iter().enumerate() {
            if idx > 0 {
                msg.push('\n');
            }
            msg.push_str(&format!("[{}] {fm}", idx + 1));
        }
        Err(ToolsError::rejected(
            RejectionCode::AnchorMismatch,
            msg,
            json!({
                "partial": true,
                "applied": applied_summary,
                "failed": failed_entries,
            }),
        ))
    }

    fn commit_planned_actions(&mut self, planned: Vec<Planned>) -> Result<Vec<FileMutationResult>, ToolsError> {
        let first_entry = self.journal.entries().len();
        let mut results = Vec::with_capacity(planned.len());
        for action in planned {
            let result = match action {
                Planned::Write(prepared) => self.commit_write(prepared).map(Some),
                Planned::Delete { path, expected_rev } => self.delete_locked(&path, &expected_rev).map(Some),
                Planned::CopyMode { from, to } => crate::files::copy_mode(&from, &to).map(|()| None),
                Planned::Rename { from, to } => {
                    harness_process::retry_while_held(|| std::fs::rename(&from, &to)).map(|()| None).map_err(Into::into)
                }
            }
            .map_err(|err| {
                // A store failure can occur after the mutation. Include that path
                // if it is still applied, but never count a reverted write.
                let written: Vec<_> = self.journal.entries()[first_entry..]
                    .iter()
                    .filter(|entry| entry.phase == crate::journal::ChangePhase::Applied)
                    .map(|entry| entry.path_display.as_str())
                    .collect();
                if written.is_empty() {
                    return err;
                }
                ToolsError::rejected(
                    err.rejection_code().unwrap_or(RejectionCode::OperationUncertain),
                    format!("{err}; already written: {}", written.join(", ")),
                    json!({"written":written,"cause":err.rejection_detail()}),
                )
            })?;
            results.extend(result);
        }
        Ok(results)
    }
}
