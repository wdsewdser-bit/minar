//! Proof-Carrying Patch (P3 7.3):
//! Binds candidate patch file versions (BLAKE3) with TargetedVerify results
//! and explicit scope. Any file version change invalidates the proof, and
//! targeted subset verification is never conflated with full-suite 0 regression.

use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use harness_store::Store;
use harness_types::BlobRef;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::files::{compute_blake3, resolve_workspace_path};
use crate::targeted_verify::{
    BaselineChanges, VerifyTargetsResult, TARGETED_VERIFY_SCOPE, TARGETED_VERIFY_SCOPE_NOTE,
};
use crate::ToolsError;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileVersionStamp {
    pub path: String,
    pub blake3: String,
    pub rev_short: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchVerifyBinding {
    pub status: String,
    pub scope: String,
    pub is_full_suite: bool,
    pub full_suite_verified: bool,
    pub scope_note: String,
    pub targets: Vec<String>,
    pub passed_targets: Vec<String>,
    pub failed_targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_failures: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_changes: Option<BaselineChanges>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_ref: Option<BlobRef>,
}

impl From<&VerifyTargetsResult> for PatchVerifyBinding {
    fn from(res: &VerifyTargetsResult) -> Self {
        let is_full = res.is_full_suite && res.scope == "full";
        let scope = if res.scope.trim().is_empty() {
            TARGETED_VERIFY_SCOPE.to_owned()
        } else {
            res.scope.clone()
        };
        let scope_note = if res.scope_note.trim().is_empty() || !is_full {
            TARGETED_VERIFY_SCOPE_NOTE.to_owned()
        } else {
            res.scope_note.clone()
        };
        Self {
            status: res.status.clone(),
            scope,
            is_full_suite: is_full,
            full_suite_verified: is_full && res.status == "passed",
            scope_note,
            targets: res.targets.clone(),
            passed_targets: res.passed_targets.clone(),
            failed_targets: res.failed_targets.clone(),
            new_failures: res.new_failures.clone(),
            baseline_changes: res.baseline_changes.clone(),
            evidence_ref: res.evidence_ref.clone().or_else(|| res.output_ref.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchProof {
    pub patch_id: String,
    pub file_versions: Vec<FileVersionStamp>,
    pub verify: PatchVerifyBinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified_items: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<BlobRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof_ref: Option<BlobRef>,
    pub valid: bool,
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleFileInfo {
    pub path: String,
    pub expected_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_blake3: Option<String>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchProofCheckResult {
    pub patch_id: String,
    pub valid: bool,
    pub version_matches: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_files: Vec<StaleFileInfo>,
    pub scope: String,
    pub is_full_suite: bool,
    pub full_suite_verified: bool,
    pub scope_note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalidated_reason: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CreatePatchProofOptions {
    pub paths: Vec<String>,
    #[serde(default)]
    pub diff_summary: Option<String>,
    #[serde(default)]
    pub verify_result: Option<VerifyTargetsResult>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VerifyPatchProofOptions {
    #[serde(default)]
    pub patch_id: Option<String>,
    #[serde(default)]
    pub proof: Option<PatchProof>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn create_patch_proof(
    workspace_root: &Path,
    opts: CreatePatchProofOptions,
    last_verify: Option<&VerifyTargetsResult>,
    store: Option<&Store>,
) -> Result<PatchProof, ToolsError> {
    if opts.paths.is_empty() {
        return Err(ToolsError::InvalidArgument(
            "patch_proof create requires at least one workspace file path".to_owned(),
        ));
    }

    let verify_res = opts
        .verify_result
        .as_ref()
        .or(last_verify)
        .ok_or_else(|| {
            ToolsError::InvalidArgument(
                "patch_proof create requires 'verify_result' or a prior verify_targets result"
                    .to_owned(),
            )
        })?;

    let mut file_versions = Vec::with_capacity(opts.paths.len());
    let mut hasher = blake3::Hasher::new();

    for raw_path in &opts.paths {
        let resolved = resolve_workspace_path(workspace_root, raw_path)?;
        if !resolved.abs.is_file() {
            return Err(ToolsError::InvalidArgument(format!(
                "patch_proof path is not a regular file: {}",
                resolved.display
            )));
        }
        let raw_bytes = fs::read(&resolved.abs)?;
        let (blake3, rev_short) = compute_blake3(&raw_bytes);
        hasher.update(resolved.display.as_bytes());
        hasher.update(b"\0");
        hasher.update(blake3.as_bytes());
        hasher.update(b"\n");
        file_versions.push(FileVersionStamp {
            path: resolved.display,
            blake3,
            rev_short,
            bytes: raw_bytes.len() as u64,
        });
    }

    let verify = PatchVerifyBinding::from(verify_res);
    for t in &verify.targets {
        hasher.update(t.as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(verify.scope.as_bytes());
    if let Some(ev) = &verify.evidence_ref {
        hasher.update(ev.blake3.as_bytes());
    }
    let patch_id = format!("pp_{}", &hasher.finalize().to_hex()[..16]);

    let mut unverified_items = Vec::new();
    if !verify.is_full_suite {
        unverified_items.push("full_suite_regression_not_run".to_owned());
    }
    if verify.status != "passed" {
        unverified_items.push(format!("verify_status_{}", verify.status));
    }

    let mut evidence_refs = Vec::new();
    if let Some(ev) = &verify.evidence_ref {
        evidence_refs.push(ev.clone());
    }

    let has_new_failures = verify
        .new_failures
        .as_ref()
        .is_some_and(|failures| !failures.is_empty());
    let valid = verify.status == "passed" && !has_new_failures;

    let mut proof = PatchProof {
        patch_id,
        file_versions,
        verify,
        diff_summary: opts.diff_summary,
        unverified_items,
        evidence_refs,
        proof_ref: None,
        valid,
        created_at_ms: now_ms(),
    };

    if let Some(st) = store {
        if let Ok(json_bytes) = serde_json::to_vec(&proof) {
            if let Ok(blob_ref) = st.put_blob(&json_bytes, "application/json") {
                proof.proof_ref = Some(blob_ref.clone());
                if !proof.evidence_refs.contains(&blob_ref) {
                    proof.evidence_refs.push(blob_ref);
                }
            }
        }
    }

    Ok(proof)
}

pub fn verify_patch_proof(workspace_root: &Path, proof: &PatchProof) -> PatchProofCheckResult {
    let mut stale_files = Vec::new();

    for stamp in &proof.file_versions {
        let resolved = match resolve_workspace_path(workspace_root, &stamp.path) {
            Ok(wp) => wp,
            Err(_) => {
                stale_files.push(StaleFileInfo {
                    path: stamp.path.clone(),
                    expected_blake3: stamp.blake3.clone(),
                    actual_blake3: None,
                    reason: "outside_workspace".to_owned(),
                });
                continue;
            }
        };

        let Ok(raw_bytes) = fs::read(&resolved.abs) else {
            stale_files.push(StaleFileInfo {
                path: stamp.path.clone(),
                expected_blake3: stamp.blake3.clone(),
                actual_blake3: None,
                reason: "missing".to_owned(),
            });
            continue;
        };

        let (actual_blake3, _) = compute_blake3(&raw_bytes);
        if actual_blake3 != stamp.blake3 {
            stale_files.push(StaleFileInfo {
                path: stamp.path.clone(),
                expected_blake3: stamp.blake3.clone(),
                actual_blake3: Some(actual_blake3),
                reason: "modified".to_owned(),
            });
        }
    }

    let version_matches = stale_files.is_empty();
    let has_new_failures = proof
        .verify
        .new_failures
        .as_ref()
        .is_some_and(|failures| !failures.is_empty());
    let verify_passed = proof.verify.status == "passed" && !has_new_failures;

    let invalidated_reason = if !version_matches {
        let changed: Vec<&str> = stale_files.iter().map(|s| s.path.as_str()).collect();
        Some(format!("file_version_changed: {}", changed.join(", ")))
    } else if !verify_passed {
        Some(format!("verify_not_passed: {}", proof.verify.status))
    } else {
        None
    };

    let is_full_suite = proof.verify.is_full_suite && proof.verify.scope == "full";
    let valid = version_matches && verify_passed;

    PatchProofCheckResult {
        patch_id: proof.patch_id.clone(),
        valid,
        version_matches,
        stale_files,
        scope: proof.verify.scope.clone(),
        is_full_suite,
        full_suite_verified: valid && is_full_suite,
        scope_note: if is_full_suite {
            proof.verify.scope_note.clone()
        } else {
            TARGETED_VERIFY_SCOPE_NOTE.to_owned()
        },
        invalidated_reason,
    }
}

pub enum PatchProofAction {
    Create(CreatePatchProofOptions),
    Verify(VerifyPatchProofOptions),
}

pub fn parse_patch_proof_args(args: &Value) -> Result<PatchProofAction, ToolsError> {
    let Some(obj) = args.as_object() else {
        return Err(ToolsError::InvalidArgument(
            "patch_proof requires an object argument".to_owned(),
        ));
    };
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("create");
    match action {
        "create" => {
            let opts: CreatePatchProofOptions = serde_json::from_value(args.clone())
                .map_err(|e| ToolsError::InvalidArgument(format!("invalid patch_proof create args: {e}")))?;
            Ok(PatchProofAction::Create(opts))
        }
        "verify" => {
            let opts: VerifyPatchProofOptions = serde_json::from_value(args.clone())
                .map_err(|e| ToolsError::InvalidArgument(format!("invalid patch_proof verify args: {e}")))?;
            if opts.patch_id.is_none() && opts.proof.is_none() {
                return Err(ToolsError::InvalidArgument(
                    "patch_proof verify requires 'patch_id' or 'proof'".to_owned(),
                ));
            }
            Ok(PatchProofAction::Verify(opts))
        }
        other => Err(ToolsError::InvalidArgument(format!(
            "unsupported patch_proof action '{other}'; expected 'create' or 'verify'"
        ))),
    }
}
