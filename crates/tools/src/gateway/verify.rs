//! Verification of targets with their tools, and the proof that a patch carries.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use harness_store::{EvidenceHandleMeta, Store};
use harness_types::HarnessFeatures;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::write::write_lease;
use super::ToolGateway;
use crate::exec::{BashOptions, BashResult};
use crate::jobs::JobRegistry;
use crate::ToolsError;

/// An immutable per-check snapshot. Slow filesystem and process work must
/// not borrow ToolGateway (reads, logs and cancellation share its mutex).
struct VerificationContext {
    pub(super) workspace_root: PathBuf,
    pub(super) store: Store,
    pub(super) features: HarnessFeatures,
    pub(super) jobs: JobRegistry,
    pub(super) attachment_session: Option<String>,
}

impl VerificationContext {
    pub(super) fn execute(
        &self,
        opts: crate::targeted_verify::VerifyTargetsOptions,
    ) -> Result<crate::targeted_verify::VerifyTargetsResult, ToolsError> {
        let revisions = crate::proof_carrying_patch::prepare_revision_scope(&self.workspace_root, &opts)?;
        let res = crate::targeted_verify::execute_verify_targets(
            &self.workspace_root,
            opts,
            &self.features,
            &self.jobs,
            Some(&self.store),
        )?;
        self.publish(revisions, res)
    }

    fn publish(
        &self,
        revision_scope: Option<Vec<crate::proof_carrying_patch::VersionedInput>>,
        mut res: crate::targeted_verify::VerifyTargetsResult,
    ) -> Result<crate::targeted_verify::VerifyTargetsResult, ToolsError> {
        use crate::proof_carrying_patch::{record_verification_receipt, stale_inputs};
        use crate::targeted_verify::{VerificationRevision, VerificationRevisionState};
        if let (Some(sid), Some(ref blob)) = (self.attachment_session.as_deref(), &res.output_ref) {
            let captured_bytes = usize::try_from(blob.bytes).unwrap_or(0);
            if let Ok(handle) = self.store.issue_evidence_handle(
                sid,
                &blob.blake3,
                EvidenceHandleMeta {
                    captured_bytes,
                    stdout_truncated: res.output_truncated,
                    stderr_truncated: false,
                    stdout_lossy: false,
                    stderr_lossy: false,
                    streams_merged_not_interleaved: false,
                    source_tool: "verify_targets".to_owned(),
                },
            ) {
                res.evidence_handle = Some(handle);
            }
        }
        if let Some(inputs) = revision_scope {
            let file_count = inputs.len();
            let stale_paths: Vec<_> =
                stale_inputs(&self.workspace_root, &inputs).into_iter().map(|stale| stale.path).collect();
            let (state, receipt_id) = if !stale_paths.is_empty() {
                (VerificationRevisionState::Changed, None)
            } else if let Some(id) = self.attachment_session.as_deref() {
                match record_verification_receipt(&self.store, id, inputs, &res) {
                    Ok(receipt_id) => (VerificationRevisionState::Bound, Some(receipt_id)),
                    Err(_) => (VerificationRevisionState::Unavailable, None),
                }
            } else {
                (VerificationRevisionState::Unavailable, None)
            };
            if state != VerificationRevisionState::Bound && res.status == "passed" {
                res.status = "incomplete".to_owned();
            }
            res.revision = Some(VerificationRevision { state, file_count, receipt_id, stale_paths });
        }
        Ok(res)
    }
}

/// Original verification inputs, not a new snapshot of files taken after GO.
#[derive(Clone, Serialize, Deserialize)]
pub struct KeeperVerification {
    pub(super) plan: crate::targeted_verify::VerifyPlan,
    revisions: Option<Vec<crate::proof_carrying_patch::VersionedInput>>,
}

impl ToolGateway {
    /// Select the trusted host runner, e.g. a configured project environment.
    /// This is deliberately not configurable via model arguments.
    pub fn set_pytest_bin(&mut self, executable: Option<String>) {
        self.pytest_bin = executable;
    }

    /// h.verify_targets: a limited check of the given targets after a write, with the runner of h.bash and the write lease.
    pub fn verify_targets(
        &mut self,
        mut opts: crate::targeted_verify::VerifyTargetsOptions,
    ) -> Result<crate::targeted_verify::VerifyTargetsResult, ToolsError> {
        let lock = self.write_lock();
        let (_lease, context) = self.begin_verification(&lock, &mut opts)?;
        let res = context.execute(opts)?;
        self.last_verify_result = Some(res.clone());
        Ok(res)
    }

    /// Keep the same exclusive write lease through receipt publication,
    /// but release the gateway mutex for the entire process lifetime.
    pub fn verify_targets_shared(
        gateway: &Mutex<Self>,
        args: &Value,
        cancel: Option<crate::CancelToken>,
    ) -> Result<crate::targeted_verify::VerifyTargetsResult, ToolsError> {
        let mut gw = gateway.lock().expect("gateway");
        let mut opts = gw.verify_options(args, cancel)?;
        let lock = gw.write_lock();
        let (_lease, context) = gw.begin_verification(&lock, &mut opts)?;
        drop(gw);
        let res = context.execute(opts)?;
        let mut gw = gateway.lock().expect("gateway");
        if gw.attachment_session == context.attachment_session {
            gw.last_verify_result = Some(res.clone());
        }
        Ok(res)
    }

    /// Reacquire the workspace lease before exposing a resumed verifier to other
    /// tools. Only a fresh invocation receives a command it may actually launch.
    pub fn verify_targets_keeper(
        gateway: &Mutex<Self>,
        args: &Value,
        cancel: crate::CancelToken,
        saved: Option<&KeeperVerification>,
        run: impl FnOnce(&KeeperVerification, Option<(String, BashOptions)>) -> Result<BashResult, ToolsError>,
    ) -> Result<crate::targeted_verify::VerifyTargetsResult, ToolsError> {
        let mut gw = gateway.lock().unwrap();
        let mut opts = gw.verify_options(args, Some(cancel))?;
        let lock = gw.write_lock();
        let (_lease, context) = gw.begin_verification(&lock, &mut opts)?;
        drop(gw);
        let (check, command) = if let Some(saved) = saved {
            (saved.clone(), None)
        } else {
            let revisions = crate::proof_carrying_patch::prepare_revision_scope(&context.workspace_root, &opts)?;
            let (cmd, bash, plan) = crate::targeted_verify::prepare_verify_targets(&context.workspace_root, opts)?;
            (KeeperVerification { plan, revisions }, Some((cmd, bash)))
        };
        let output = run(&check, command)?;
        let res = crate::targeted_verify::finish_verify_targets(
            &context.workspace_root,
            &context.features,
            check.plan,
            output,
        )?;
        let res = context.publish(check.revisions, res)?;
        gateway.lock().unwrap().last_verify_result = Some(res.clone());
        Ok(res)
    }

    pub fn verify_targets_from_args(
        &mut self,
        args: &Value,
        cancel: Option<crate::jobs::CancelToken>,
    ) -> Result<crate::targeted_verify::VerifyTargetsResult, ToolsError> {
        let opts = self.verify_options(args, cancel)?;
        self.verify_targets(opts)
    }

    fn verify_options(
        &self,
        args: &Value,
        cancel: Option<crate::CancelToken>,
    ) -> Result<crate::targeted_verify::VerifyTargetsOptions, ToolsError> {
        if cancel.as_ref().is_some_and(crate::CancelToken::is_cancelled) {
            return Err(ToolsError::Cancelled("verify_targets cancelled".into()));
        }
        if !self.features.targeted_verify {
            return Err(ToolsError::CapabilityUnsupported(
                "CAPABILITY_UNSUPPORTED: tool 'verify_targets' is disabled (HarnessFeatures::targeted_verify = false)"
                    .to_owned(),
            ));
        }
        let mut opts = crate::targeted_verify::parse_verify_targets_args(args, cancel)?;
        opts.pytest_bin = self.pytest_bin.clone();
        Ok(opts)
    }

    fn begin_verification<'a>(
        &mut self,
        lock: &'a Mutex<()>,
        opts: &mut crate::targeted_verify::VerifyTargetsOptions,
    ) -> Result<(MutexGuard<'a, ()>, VerificationContext), ToolsError> {
        if !self.features.targeted_verify {
            return Err(ToolsError::CapabilityUnsupported(
                "CAPABILITY_UNSUPPORTED: tool 'verify_targets' is disabled (HarnessFeatures::targeted_verify = false)"
                    .to_owned(),
            ));
        }
        let guard = write_lease(lock, "cannot execute h.verify_targets", json!({ "targets": opts.targets }))?;
        // Do not fall back implicitly to an older green attempt after a new
        // check fails before it can return a receipt.
        self.last_verify_result = None;
        Ok((
            guard,
            VerificationContext {
                workspace_root: self.workspace_root.clone(),
                store: self.store.clone(),
                features: self.features.clone(),
                jobs: self.jobs.clone(),
                attachment_session: self.attachment_session.clone(),
            },
        ))
    }

    pub fn last_verify_result(&self) -> Option<&crate::targeted_verify::VerifyTargetsResult> {
        self.last_verify_result.as_ref()
    }

    /// The caller still holds the foreground slot. Preserve the session's
    /// implicit verification receipt only when this script never detached.
    pub fn accept_foreground_verification(&mut self, fork: &Self) {
        self.last_verify_result.clone_from(&fork.last_verify_result);
    }

    pub fn patch_proof_from_args(&mut self, args: &Value) -> Result<Value, ToolsError> {
        if !self.features.proof_carrying_patch {
            return Err(ToolsError::CapabilityUnsupported(
                "CAPABILITY_UNSUPPORTED: tool 'patch_proof' is disabled (HarnessFeatures::proof_carrying_patch = false)".to_owned(),
            ));
        }
        let session_id = self.attachment_session.as_deref().ok_or_else(|| {
            ToolsError::InvalidArgument("patch_proof requires an attached workspace session".to_owned())
        })?;
        match crate::proof_carrying_patch::parse_patch_proof_args(args)? {
            crate::proof_carrying_patch::PatchProofAction::Create(opts) => {
                let last_receipt_id = self
                    .last_verify_result
                    .as_ref()
                    .and_then(|res| res.revision.as_ref())
                    .and_then(|revision| revision.receipt_id.as_deref());
                let proof = crate::proof_carrying_patch::create_patch_proof(
                    &self.workspace_root,
                    opts,
                    last_receipt_id,
                    session_id,
                    &self.store,
                )?;
                Ok(serde_json::to_value(proof)?)
            }
            crate::proof_carrying_patch::PatchProofAction::Verify(opts) => {
                let check = crate::proof_carrying_patch::verify_patch_proof(
                    &self.workspace_root,
                    &opts.patch_id,
                    session_id,
                    &self.store,
                )?;
                Ok(serde_json::to_value(check)?)
            }
        }
    }
}
