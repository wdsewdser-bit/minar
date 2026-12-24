//! Proof-Carrying Patch (P3 7.3):
//! Binds candidate patch file versions (BLAKE3) with TargetedVerify results
//! and explicit scope. Any file version change invalidates the proof, and
//! targeted subset verification is never conflated with full-suite 0 regression.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

use harness_store::{EvidenceHandleMeta, Store};
use harness_types::BlobRef;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

use crate::files::{compute_blake3, is_reparse_or_symlink, resolve_workspace_path};
use crate::targeted_verify::{
    exact_node_parts, BaselineChanges, ExactVerification, VerifyTargetsOptions, VerifyTargetsResult, MAX_EXACT_TARGETS,
    TARGETED_VERIFY_SCOPE, TARGETED_VERIFY_SCOPE_NOTE,
};
use crate::ToolsError;

const VERIFY_RECEIPT_SOURCE: &str = "targeted_verify_revision_v1";
const PATCH_PROOF_SOURCE: &str = "patch_proof_v2";
const MAX_DECLARED_FILES: usize = 64;
const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SCOPE_BYTES: usize = 32 * 1024 * 1024;
const MAX_ARTIFACT_BYTES: usize = 256 * 1024;
const SCOPE_NOTE: &str = "Bound: declared files, exact pytest nodes and workspace ancestor pytest configuration; not the full suite, dependencies or environment.";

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
    pub exact: Option<ExactVerification>,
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
        let scope = if res.scope.trim().is_empty() { TARGETED_VERIFY_SCOPE.to_owned() } else { res.scope.clone() };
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
            exact: res.exact.clone(),
            new_failures: res.new_failures.clone(),
            baseline_changes: res.baseline_changes.clone(),
            evidence_ref: res.evidence_ref.clone().or_else(|| res.output_ref.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchProof {
    pub patch_id: String,
    pub receipt_id: String,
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
    pub receipt_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerifyPatchProofOptions {
    pub patch_id: String,
}

/// Preserve the relative path used at verification as well as the resolved
/// file. Repointing a symlink must not silently keep an earlier proof valid.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VersionedInput {
    input_path: String,
    version: FileVersionStamp,
    #[serde(default)]
    pytest_target: bool,
}

#[derive(Serialize, Deserialize)]
struct VerificationReceipt {
    inputs: Vec<VersionedInput>,
    verify: PatchVerifyBinding,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn relative_path(raw: &str) -> Result<&Path, ToolsError> {
    let path = Path::new(raw);
    if raw.trim().is_empty() || path.components().any(|p| matches!(p, Component::RootDir | Component::Prefix(_))) {
        return Err(ToolsError::InvalidArgument(
            "revision verification needs nonempty workspace-relative paths, targets and cwd".to_owned(),
        ));
    }
    Ok(path)
}

fn file_version(root: &Path, input: &str, budget: &mut usize) -> Result<FileVersionStamp, ToolsError> {
    let wp = resolve_workspace_path(root, input)?;
    let meta = fs::symlink_metadata(&wp.abs)?;
    if !meta.is_file() || is_reparse_or_symlink(&meta) {
        return Err(ToolsError::InvalidArgument(format!("proof path {} is not a regular file", wp.display)));
    }
    let cap = MAX_FILE_BYTES.min(*budget);
    let limit = || {
        ToolsError::InvalidArgument(format!(
            "proof scope exceeds the file (8 MiB) or aggregate (32 MiB) read limit at {}",
            wp.display
        ))
    };
    if meta.len() > cap as u64 {
        return Err(limit());
    }
    let mut raw = Vec::new();
    fs::File::open(&wp.abs)?.take(cap as u64 + 1).read_to_end(&mut raw)?;
    if raw.len() > cap {
        return Err(limit());
    }
    *budget -= raw.len();
    let (blake3, rev_short) = compute_blake3(&raw);
    Ok(FileVersionStamp { path: wp.display, blake3, rev_short, bytes: raw.len() as u64 })
}

fn pytest_file_inputs(cwd: &str, targets: &[String]) -> Result<Vec<String>, ToolsError> {
    if targets.is_empty() || targets.len() > MAX_EXACT_TARGETS {
        return Err(ToolsError::InvalidArgument("expected 1-64 exact pytest node IDs".to_owned()));
    }
    let cwd = relative_path(cwd)?;
    targets
        .iter()
        .map(|target| {
            let (file, _) = exact_node_parts(target.trim())
                .ok_or_else(|| ToolsError::InvalidArgument("proof_paths requires exact pytest node IDs".to_owned()))?;
            let path = cwd.join(relative_path(file)?);
            path.to_str()
                .map(str::to_owned)
                .ok_or_else(|| ToolsError::InvalidArgument("pytest path is not valid UTF-8".to_owned()))
        })
        .collect()
}

/// Stay within the workspace, and refuse unbounded directory walks. Track
/// config files conservatively: selection can change when another file appears.
fn pytest_config_paths<'a>(root: &Path, tests: impl Iterator<Item = &'a str>) -> Result<Vec<String>, ToolsError> {
    const NAMES: [&str; 8] = [
        "conftest.py",
        "pytest.ini",
        ".pytest.ini",
        "pyproject.toml",
        "tox.ini",
        "setup.cfg",
        "pytest.toml",
        ".pytest.toml",
    ];
    let mut dirs = BTreeSet::new();
    for test in tests {
        let file = resolve_workspace_path(root, test)?;
        for parent in Path::new(&file.display).ancestors().skip(1) {
            dirs.insert(parent.to_owned());
            if dirs.len() > 256 {
                return Err(ToolsError::InvalidArgument("pytest config scope exceeds 256 directories".into()));
            }
        }
    }
    let mut paths = Vec::new();
    for dir in dirs {
        for name in NAMES {
            let path = dir.join(name);
            match fs::symlink_metadata(root.join(&path)) {
                Ok(_) => paths.push(path.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(paths)
}

/// Freeze tests and their local pytest configuration, not the implementation.
pub fn exact_pytest_fixtures(root: &Path, cwd: &str, targets: &[String]) -> Result<Vec<(String, String)>, ToolsError> {
    let mut seen = HashSet::new();
    let mut budget = MAX_SCOPE_BYTES;
    let mut fixtures = Vec::new();
    let mut files = pytest_file_inputs(cwd, targets)?;
    files.extend(pytest_config_paths(root, files.iter().map(String::as_str))?);
    for path in files {
        if seen.insert(path.clone()) {
            let stamp = file_version(root, &path, &mut budget)?;
            fixtures.push((stamp.path, stamp.blake3));
        }
    }
    Ok(fixtures)
}

pub(crate) fn prepare_revision_scope(
    root: &Path,
    opts: &VerifyTargetsOptions,
) -> Result<Option<Vec<VersionedInput>>, ToolsError> {
    let Some(paths) = opts.proof_paths.as_ref() else {
        return Ok(None);
    };
    if !opts.require_exact
        || paths.is_empty()
        || paths.len() > MAX_DECLARED_FILES
        || opts.targets.is_empty()
        || opts.targets.len() > MAX_EXACT_TARGETS
    {
        return Err(ToolsError::InvalidArgument(
            "proof_paths needs require_exact:true, 1-64 exact node IDs, and 1-64 declared files".to_owned(),
        ));
    }
    let mut declared = Vec::with_capacity(paths.len() + opts.targets.len());
    for raw in paths {
        relative_path(raw)?;
        declared.push(raw.clone());
    }
    let tests = pytest_file_inputs(opts.cwd.as_deref().unwrap_or("."), &opts.targets)?;
    declared.extend(tests.iter().cloned());
    declared.extend(pytest_config_paths(root, tests.iter().map(String::as_str))?);
    let mut seen = HashSet::new();
    let mut budget = MAX_SCOPE_BYTES;
    let mut frozen = Vec::new();
    for input_path in declared {
        if seen.insert(input_path.clone()) {
            let version = file_version(root, &input_path, &mut budget)?;
            let pytest_target = tests.contains(&input_path);
            frozen.push(VersionedInput { input_path, version, pytest_target });
        }
    }
    Ok(Some(frozen))
}

pub(crate) fn stale_inputs(root: &Path, inputs: &[VersionedInput]) -> Vec<StaleFileInfo> {
    let mut budget = MAX_SCOPE_BYTES;
    let mut stale: Vec<_> = inputs
        .iter()
        .filter_map(|input| {
            let expected = &input.version;
            let (actual_blake3, reason) = match file_version(root, &input.input_path, &mut budget) {
                Ok(live) if live == *expected => return None,
                Ok(live) if live.path == expected.path => (Some(live.blake3), "modified"),
                Ok(live) => (Some(live.blake3), "path_changed"),
                Err(ToolsError::PathEscape { .. }) => (None, "outside_workspace"),
                Err(ToolsError::Io(err)) if err.kind() == io::ErrorKind::NotFound => (None, "missing"),
                Err(_) => (None, "unavailable"),
            };
            Some(StaleFileInfo {
                path: expected.path.clone(),
                expected_blake3: expected.blake3.clone(),
                actual_blake3,
                reason: reason.to_owned(),
            })
        })
        .collect();
    if !stale.is_empty() {
        return stale;
    }
    let tests = inputs.iter().filter(|i| i.pytest_target).map(|i| i.input_path.as_str());
    match pytest_config_paths(root, tests) {
        Ok(configs) if inputs.iter().any(|i| i.pytest_target) => {
            for path in configs {
                if !inputs.iter().any(|i| i.input_path == path) {
                    stale.push(StaleFileInfo {
                        path,
                        expected_blake3: String::new(),
                        actual_blake3: None,
                        reason: "configuration_added".into(),
                    });
                }
            }
        }
        // Older receipts didn't freeze configuration; don't promote them
        // silently to the stronger guarantee.
        _ => stale.push(StaleFileInfo {
            path: "pytest configuration".into(),
            expected_blake3: String::new(),
            actual_blake3: None,
            reason: "configuration_unverified".into(),
        }),
    }
    stale
}

fn issue_artifact(
    store: &Store,
    session_id: &str,
    source: &str,
    artifact: &impl Serialize,
) -> Result<(String, BlobRef), ToolsError> {
    let bytes = serde_json::to_vec(artifact)?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(ToolsError::InvalidArgument("verification artifact too large".to_owned()));
    }
    let blob = store.put_blob(&bytes, "application/json")?;
    let handle = store.issue_evidence_handle(
        session_id,
        &blob.blake3,
        EvidenceHandleMeta {
            captured_bytes: bytes.len(),
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_lossy: false,
            stderr_lossy: false,
            streams_merged_not_interleaved: false,
            source_tool: source.to_owned(),
        },
    )?;
    Ok((handle, blob))
}

fn load_artifact<T: DeserializeOwned>(
    store: &Store,
    session_id: &str,
    source: &str,
    id: &str,
) -> Result<T, ToolsError> {
    let unavailable = || {
        ToolsError::InvalidArgument(
            "verification receipt/proof is not available in this session; rerun the scoped check".to_owned(),
        )
    };
    let hash = store
        .read_with(|db| {
            let mut stmt = db.prepare(
                "SELECT blob_hash FROM evidence_handle
            WHERE session_id=?1 AND source_tool=?2 AND handle=?3 AND captured_bytes<=?4",
            )?;
            let mut rows = stmt.query((session_id, source, id, MAX_ARTIFACT_BYTES as i64))?;
            Ok(rows.next()?.map(|row| row.get::<_, String>(0)).transpose()?)
        })?
        .ok_or_else(unavailable)?;
    let bytes = store.get_blob(&hash)?.ok_or_else(unavailable)?;
    if bytes.len() > MAX_ARTIFACT_BYTES || compute_blake3(&bytes).0 != hash {
        return Err(unavailable());
    }
    serde_json::from_slice(&bytes).map_err(|_| unavailable())
}

pub(crate) fn record_verification_receipt(
    store: &Store,
    session_id: &str,
    inputs: Vec<VersionedInput>,
    result: &VerifyTargetsResult,
) -> Result<String, ToolsError> {
    let mut verify = PatchVerifyBinding::from(result);
    verify.scope_note.push(' ');
    verify.scope_note.push_str(SCOPE_NOTE);
    let receipt = VerificationReceipt { inputs, verify };
    Ok(issue_artifact(store, session_id, VERIFY_RECEIPT_SOURCE, &receipt)?.0)
}

fn receipt_passed(verify: &PatchVerifyBinding) -> bool {
    verify.status == "passed" && !verify.new_failures.as_ref().is_some_and(|f| !f.is_empty())
}

pub fn verification_receipt_is_current(
    root: &Path,
    session_id: &str,
    receipt_id: &str,
    store: &Store,
) -> Result<bool, ToolsError> {
    let receipt: VerificationReceipt = load_artifact(store, session_id, VERIFY_RECEIPT_SOURCE, receipt_id)?;
    Ok(receipt_passed(&receipt.verify) && stale_inputs(root, &receipt.inputs).is_empty())
}

pub fn create_patch_proof(
    workspace_root: &Path,
    opts: CreatePatchProofOptions,
    last_receipt_id: Option<&str>,
    session_id: &str,
    store: &Store,
) -> Result<PatchProof, ToolsError> {
    if opts.paths.is_empty() || opts.paths.len() > MAX_DECLARED_FILES {
        return Err(ToolsError::InvalidArgument("patch_proof create requires 1-64 workspace file paths".to_owned()));
    }
    let receipt_id = opts.receipt_id.as_deref().or(last_receipt_id).ok_or_else(|| {
        ToolsError::InvalidArgument(
            "patch_proof needs a host receipt: run verify_targets with require_exact:true and proof_paths".to_owned(),
        )
    })?;
    let receipt: VerificationReceipt = load_artifact(store, session_id, VERIFY_RECEIPT_SOURCE, receipt_id)?;
    for path in &opts.paths {
        let resolved = resolve_workspace_path(workspace_root, path)?;
        let covered = receipt.inputs.iter().any(|input| {
            let covered = &input.version.path;
            if cfg!(windows) {
                covered.eq_ignore_ascii_case(&resolved.display)
            } else {
                covered == &resolved.display
            }
        });
        if !covered {
            return Err(ToolsError::InvalidArgument(format!(
                "{} was not covered when this check ran; rerun verify_targets with that proof path",
                resolved.display,
            )));
        }
    }
    let stale = stale_inputs(workspace_root, &receipt.inputs);
    let verify = receipt.verify;
    let valid = stale.is_empty() && receipt_passed(&verify);
    let mut unverified_items = vec!["full_suite_regression_not_run".to_owned()];
    if !stale.is_empty() {
        unverified_items.push("file_version_changed".to_owned());
    }
    if !receipt_passed(&verify) {
        unverified_items.push(format!("verify_status_{}", verify.status));
    }
    let mut proof = PatchProof {
        patch_id: String::new(),
        receipt_id: receipt_id.to_owned(),
        // Keep the entire receipt scope, including test files, even if the
        // caller requested only an implementation path for the patch.
        file_versions: receipt.inputs.into_iter().map(|input| input.version).collect(),
        evidence_refs: verify.evidence_ref.iter().cloned().collect(),
        verify,
        diff_summary: opts.diff_summary,
        unverified_items,
        proof_ref: None,
        valid,
        created_at_ms: now_ms(),
    };
    let (id, blob) = issue_artifact(store, session_id, PATCH_PROOF_SOURCE, &proof)?;
    proof.patch_id = id;
    proof.evidence_refs.push(blob.clone());
    proof.proof_ref = Some(blob);
    Ok(proof)
}

pub fn verify_patch_proof(
    workspace_root: &Path,
    patch_id: &str,
    session_id: &str,
    store: &Store,
) -> Result<PatchProofCheckResult, ToolsError> {
    let proof: PatchProof = load_artifact(store, session_id, PATCH_PROOF_SOURCE, patch_id)?;
    let receipt: VerificationReceipt = load_artifact(store, session_id, VERIFY_RECEIPT_SOURCE, &proof.receipt_id)?;
    let stale_files = stale_inputs(workspace_root, &receipt.inputs);
    let version_matches = stale_files.is_empty();
    let verify = receipt.verify;
    let verify_passed = receipt_passed(&verify);
    let invalidated_reason = if !version_matches {
        let changed: Vec<&str> = stale_files.iter().map(|s| s.path.as_str()).collect();
        Some(format!("file_version_changed: {}", changed.join(", ")))
    } else if !verify_passed {
        Some(format!("verify_not_passed: {}", verify.status))
    } else {
        None
    };
    Ok(PatchProofCheckResult {
        patch_id: patch_id.to_owned(),
        valid: version_matches && verify_passed,
        version_matches,
        stale_files,
        scope: verify.scope,
        is_full_suite: false,
        full_suite_verified: false,
        scope_note: format!("{} {SCOPE_NOTE}", TARGETED_VERIFY_SCOPE_NOTE),
        invalidated_reason,
    })
}

pub enum PatchProofAction {
    Create(CreatePatchProofOptions),
    Verify(VerifyPatchProofOptions),
}

pub fn parse_patch_proof_args(args: &Value) -> Result<PatchProofAction, ToolsError> {
    let Some(obj) = args.as_object() else {
        return Err(ToolsError::InvalidArgument("patch_proof requires an object argument".to_owned()));
    };
    let action = obj.get("action").and_then(Value::as_str).unwrap_or("create");
    if obj.contains_key("verify_result") || obj.contains_key("proof") {
        return Err(ToolsError::InvalidArgument(
            "patch_proof requires a host receipt_id or patch_id, not an inline verification result or proof".to_owned(),
        ));
    }
    match action {
        "create" => {
            let opts: CreatePatchProofOptions = serde_json::from_value(args.clone())
                .map_err(|e| ToolsError::InvalidArgument(format!("invalid patch_proof create args: {e}")))?;
            Ok(PatchProofAction::Create(opts))
        }
        "verify" => {
            let opts: VerifyPatchProofOptions = serde_json::from_value(args.clone())
                .map_err(|e| ToolsError::InvalidArgument(format!("invalid patch_proof verify args: {e}")))?;
            Ok(PatchProofAction::Verify(opts))
        }
        other => Err(ToolsError::InvalidArgument(format!(
            "unsupported patch_proof action '{other}'; expected 'create' or 'verify'"
        ))),
    }
}
