//! ToolGateway 统一入口：挂载 h.read/h.grep/h.edit/h.write 与批次双层静默预检门禁（W04）。
//! ToolGateway unified entrypoint: dispatches h.read/h.grep/h.edit/h.write and batch two-tier preflight gate (W04).

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use harness_store::{
    EvidenceAnchor, EvidenceHandleMeta, EvidenceSlice, EvidenceSliceRequest, HandleEvidenceSlice, Store, StoreError,
};
use harness_types::{BlobRef, HarnessFeatures, JobId, RejectionCode, RunId, SessionId, WorkspaceId};
use serde::{de::IgnoredAny, Deserialize, Serialize};
use serde_json::{json, Value};

use crate::daemon::{DaemonLogs, DaemonLogsOptions, DaemonManager, DaemonStartOptions, DaemonStatus};
use crate::exec::{execute_bash, BashOptions, BashResult, BashShell};
use crate::files::{
    atomic_write_bytes_cas, glob_workspace_with_cancel, grep_workspace_with_cancel, prepare_edit, prepare_write,
    read_file_with_cancel, EditHunk, GlobOptions, GlobResult, GrepOptions, GrepResult, ReadOptions, ReadResult,
    WriteOptions,
};
use crate::jobs::JobRegistry;
use crate::journal::{ChangeJournal, ChangeOperation, RollbackReport};
use crate::preflight::{
    run_preflight_gate_arc, DefaultPreflightChecker, PreflightChecker, PreflightDiagnostic, PreflightOutcome,
    PreflightStatus, TouchedFile, DEFAULT_SYNTAX_TOOL_TIMEOUT,
};
use crate::ToolsError;

static BATCH_SEQ: AtomicU64 = AtomicU64::new(1);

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

/// 批次提交与预检配置 / Batch commit and two-tier preflight configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchOptions {
    /// 是否请求 Rewind-Squash 折叠（SPEC 4.4：为 true 时默认触发 Tier 2 检查）。
    /// Whether Rewind-Squash is requested (SPEC 4.4: triggers Tier 2 check by default).
    pub squash_transaction: bool,
    /// 显式覆盖是否执行 Tier 2（None 时跟随 squash_transaction）。
    /// Explicit override for Tier 2 execution (follows squash_transaction when None).
    pub run_tier2: Option<bool>,
    /// Tier 1 预检阶段总超时预算（默认 10 秒）/ Tier 1 preflight total timeout budget (default: 10s).
    pub tier1_timeout: Duration,
    /// Tier 2 编译器/检查器超时预算（SPEC 4.4 默认 15 秒）。
    /// Tier 2 compiler/checker timeout budget (SPEC 4.4 default: 15s).
    pub tier2_timeout: Duration,
}

impl Default for BatchOptions {
    fn default() -> Self {
        Self {
            squash_transaction: false,
            run_tier2: None,
            tier1_timeout: DEFAULT_SYNTAX_TOOL_TIMEOUT,
            tier2_timeout: Duration::from_secs(15),
        }
    }
}

impl BatchOptions {
    /// 构造开启双层（Tier 1 + Tier 2）预检的批次选项 / Construct options enabling both Tier 1 and Tier 2.
    pub fn with_two_tier() -> Self {
        Self {
            squash_transaction: true,
            run_tier2: Some(true),
            tier1_timeout: DEFAULT_SYNTAX_TOOL_TIMEOUT,
            tier2_timeout: Duration::from_secs(15),
        }
    }
}

/// 单次文件写操作（h.edit / h.write）返回值 / Return payload of h.edit or h.write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMutationResult {
    pub change_id: String,
    pub path: String,
    pub operation: ChangeOperation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_rev_short: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_blake3: Option<String>,
    pub after_rev_short: String,
    pub after_blake3: String,
    pub unified_diff: String,
}

impl FileMutationResult {
    /// 写入成功但文件内容未变（写前写后 BLAKE3 相同）；新建文件永远不算。
    /// True when the call succeeded but the file bytes did not change (same BLAKE3 before and after).
    pub fn is_unchanged(&self) -> bool {
        self.before_blake3.as_deref() == Some(self.after_blake3.as_str())
    }
}

/// 批次提交报告（SPEC 1.8 & 4.4：预检失败保留写入落地，仅标明 squash_allowed = false 与报错行）。
/// Batch commit report (SPEC 1.8 & 4.4: writes stay landed on preflight failure; sets squash_allowed = false + diagnostics).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchReport {
    pub batch_id: u64,
    pub changes: Vec<FileMutationResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight: Option<PreflightOutcome>,
    /// 是否允许后续 Rewind-Squash 折叠（预检失败或未请求折叠的纯只读事务为 false；通过、超时 skipped 或未启用时为 true）。
    /// Whether Rewind-Squash is allowed (false on preflight failure or readonly tx without squash_transaction=true).
    pub squash_allowed: bool,
    /// 预检真实报错时置为 PREFLIGHT_FAILED_NO_SQUASH；只读无写入且未请求折叠时置为 READONLY_TX_NO_AUTO_SQUASH。
    /// Deterministic code: PREFLIGHT_FAILED_NO_SQUASH on preflight error, or READONLY_TX_NO_AUTO_SQUASH on readonly tx.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection_code: Option<RejectionCode>,
    /// 预检报错行列表（供下一轮模型直接阅读修复）/ Preflight error lines attached to the result.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<PreflightDiagnostic>,
}

/// 闭包式批次执行结果 / Return wrapper for closure-based batch execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchOutcome<T> {
    pub value: T,
    pub report: BatchReport,
}

/// 外部可持有的工作区写租约，用于测试或跨组件阻塞同工作区并发写。
/// Workspace write lease guard; prevents concurrent writes via WORKSPACE_LOCKED.
pub struct WorkspaceWriteLease<'a> {
    _guard: MutexGuard<'a, ()>,
}

/// A keeper fork owns the entire journal. Preserve its indices, not just the
/// successful changes: commit/preflight and rollback must see the original batch.
#[derive(Clone, Serialize, Deserialize)]
pub struct KeeperBatch {
    active: ActiveBatch,
    entries: Vec<crate::journal::JournalEntry>,
    last_verify_result: Option<crate::targeted_verify::VerifyTargetsResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ActiveBatch {
    batch_id: u64,
    options: BatchOptions,
    bridge_origin: Option<(JobId, RunId)>,
    entry_indices: Vec<usize>,
    touched_files: Vec<TouchedFile>,
    changes: Vec<FileMutationResult>,
}

/// 宿主工具统一网关（W04）/ Unified host tool gateway (W04).
pub struct ToolGateway {
    pub(crate) workspace_root: PathBuf,
    pub(crate) store: Store,
    features: HarnessFeatures,
    journal: ChangeJournal,
    checker: Arc<dyn PreflightChecker>,
    write_lock: Arc<Mutex<()>>,
    active_batch: Option<ActiveBatch>,
    jobs: JobRegistry,
    daemons: Arc<DaemonManager>,
    pub(crate) attachment_session: Option<String>,
    pub(crate) fallback_attachment_session: Option<String>,
    browser: crate::browser::BrowserSession,
    baseline_failures: Option<Vec<String>>,
    pytest_bin: Option<String>,
    last_verify_result: Option<crate::targeted_verify::VerifyTargetsResult>,
    evidence_max_handle_bytes: Option<usize>,
    evidence_max_session_bytes: Option<usize>,
    kept_writes: Arc<Mutex<VecDeque<KeptWrite>>>,
}

/// 覆盖被拒时留下的内容，模型确认后按句柄写入，不必整份重发；只在内存里，换进程即失效。
/// Content of a refused overwrite, so the model can write it by handle instead of resending it. Memory only.
struct KeptWrite {
    id: String,
    path: String,
    content: String,
}

/// 更短的内容重发一遍更省事 / Shorter content is cheaper to resend.
const KEPT_WRITE_MIN_BYTES: usize = 1_000;
const KEPT_WRITES_MAX: usize = 8;

/// An immutable per-check snapshot. Slow filesystem and process work must
/// not borrow ToolGateway (reads, logs and cancellation share its mutex).
struct VerificationContext {
    workspace_root: PathBuf,
    store: Store,
    features: HarnessFeatures,
    jobs: JobRegistry,
    attachment_session: Option<String>,
}

/// Original verification inputs, not a new snapshot of files taken after GO.
#[derive(Clone, Serialize, Deserialize)]
pub struct KeeperVerification {
    plan: crate::targeted_verify::VerifyPlan,
    revisions: Option<Vec<crate::proof_carrying_patch::VersionedInput>>,
}

impl VerificationContext {
    fn execute(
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

impl ToolGateway {
    /// 使用默认预检器创建工具网关 / Create a ToolGateway with the default Tier 1 checker.
    pub fn new(workspace_root: impl Into<PathBuf>, store: Store, features: HarnessFeatures) -> Self {
        Self::with_checker(workspace_root, store, features, Arc::new(DefaultPreflightChecker))
    }

    /// 使用可注入的假/自定义预检器创建工具网关 / Create a ToolGateway with an injectable PreflightChecker.
    pub fn with_checker(
        workspace_root: impl Into<PathBuf>,
        store: Store,
        features: HarnessFeatures,
        checker: Arc<dyn PreflightChecker>,
    ) -> Self {
        let workspace_root = workspace_root.into();
        let browser_root = workspace_root.clone();
        let jobs = JobRegistry::new(Some(store.clone()));
        let daemons = DaemonManager::new(&workspace_root, Some(store.clone()));
        Self {
            workspace_root,
            store: store.clone(),
            browser: crate::browser::BrowserService::global()
                .session(features.enable_browser)
                .with_root(Some(browser_root)),
            features,
            journal: ChangeJournal::new(store),
            checker,
            write_lock: Arc::new(Mutex::new(())),
            active_batch: None,
            jobs,
            daemons: Arc::new(daemons),
            attachment_session: None,
            fallback_attachment_session: None,
            baseline_failures: None,
            pytest_bin: None,
            last_verify_result: None,
            evidence_max_handle_bytes: None,
            evidence_max_session_bytes: None,
            kept_writes: Default::default(),
        }
    }

    /// Keep refused content and return its handle; None when it is short enough to resend.
    pub fn keep_refused_write(&self, path: &str, content: &str) -> Option<String> {
        if content.len() < KEPT_WRITE_MIN_BYTES {
            return None;
        }
        let id = crate::files::compute_blake3(content.as_bytes()).1;
        let mut kept = self.kept_writes.lock().expect("kept writes");
        kept.retain(|w| w.id != id || w.path != path);
        if kept.len() == KEPT_WRITES_MAX {
            kept.pop_front();
        }
        kept.push_back(KeptWrite { id: id.clone(), path: path.to_owned(), content: content.to_owned() });
        Some(id)
    }

    /// Content kept for exactly this path. It stays until pushed out, so a refused retry can use it again.
    pub fn kept_write(&self, path: &str, id: &str) -> Option<String> {
        self.kept_writes
            .lock()
            .expect("kept writes")
            .iter()
            .find(|w| w.id == id && w.path == path)
            .map(|w| w.content.clone())
    }

    /// A keeper owns its Node exchange and batch, including journal indices. Keep
    /// the session's durable audit context, services and per-mutation write lease.
    pub fn fork_for_keeper(&self, features: HarnessFeatures) -> Self {
        Self {
            workspace_root: self.workspace_root.clone(),
            store: self.store.clone(),
            features,
            journal: self.journal.fork_empty(),
            checker: self.checker.clone(),
            write_lock: self.write_lock.clone(),
            active_batch: None,
            jobs: self.jobs.clone(),
            daemons: self.daemons.clone(),
            attachment_session: self.attachment_session.clone(),
            fallback_attachment_session: self.fallback_attachment_session.clone(),
            browser: self.browser.clone(),
            baseline_failures: self.baseline_failures.clone(),
            pytest_bin: self.pytest_bin.clone(),
            last_verify_result: self.last_verify_result.clone(),
            evidence_max_handle_bytes: self.evidence_max_handle_bytes,
            evidence_max_session_bytes: self.evidence_max_session_bytes,
            kept_writes: self.kept_writes.clone(),
        }
    }

    /// 绑定已存在的 workspace/session 审计上下文 / Attach an existing store workspace/session context.
    pub fn attach_session(&mut self, workspace_id: WorkspaceId, session_id: SessionId) {
        self.attachment_session = Some(session_id.to_string());
        self.journal.attach_session(workspace_id.clone(), session_id.clone());
        self.jobs.attach_session(session_id.clone(), None);
        self.daemons.attach_session(workspace_id, session_id, None);
    }

    pub fn set_fallback_attachment_session(&mut self, session_id: String) {
        self.fallback_attachment_session = Some(session_id);
    }

    /// 在 store 中初始化默认会话并绑定审计上下文 / Bootstrap default session rows in store and attach context.
    pub fn bootstrap_session(&mut self) -> Result<(WorkspaceId, SessionId), ToolsError> {
        let (ws_id, sess_id) = self.journal.bootstrap_default_session(&self.workspace_root)?;
        self.attachment_session = Some(sess_id.to_string());
        self.jobs.attach_session(sess_id.clone(), None);
        self.daemons.attach_session(ws_id.clone(), sess_id.clone(), None);
        Ok((ws_id, sess_id))
    }

    /// 返回工作区根目录 / Return workspace root path.
    /// Clone before waiting on browser I/O; callers must release the gateway mutex.
    pub fn browser(&self) -> crate::browser::BrowserSession {
        self.browser.clone()
    }
    pub fn browser_store(&self) -> Store {
        self.store.clone()
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// 读取当前特性开关 / Return active HarnessFeatures.
    pub fn features(&self) -> &HarnessFeatures {
        &self.features
    }

    /// 动态更新特性开关（支持 HarnessFeatures 切换测试）/ Update active HarnessFeatures.
    pub fn set_features(&mut self, features: HarnessFeatures) {
        self.features = features;
    }

    /// 访问内部变更日志 / Access the underlying ChangeJournal.
    pub fn journal(&self) -> &ChangeJournal {
        &self.journal
    }

    /// 获取工作区写锁句柄（用于跨组件共享租约测试）/ Clone the workspace write lock handle.
    pub fn write_lock(&self) -> Arc<Mutex<()>> {
        Arc::clone(&self.write_lock)
    }

    pub fn configure_background(&self, policy: crate::BackgroundOnSessionEnd, breakaway: bool) {
        self.jobs.configure_background(policy, breakaway);
        self.daemons.configure_background_breakaway(breakaway);
    }

    /// 访问后台作业注册表 / Access the managed JobRegistry.
    pub fn jobs(&self) -> &JobRegistry {
        &self.jobs
    }

    /// 访问后台守护服务管理器 / Access the managed DaemonManager.
    pub fn daemons(&self) -> &DaemonManager {
        &self.daemons
    }

    /// 绑定作业与守护进程完成时的会话唤醒通知器 / Wire session wake notifier for jobs and daemons.
    pub fn set_job_wake_notify(&self, notify: Arc<tokio::sync::Notify>) {
        self.jobs.set_wake_notify(Arc::clone(&notify));
        self.daemons.set_wake_notify(notify);
    }

    /// h.bash：在工作区写租约与 Windows Job Object 保护下执行受控命令（支持超时、取消、exit 0 折叠与前后 10 行栈提取）。
    /// h.bash: admit a shell command under workspace write lease and Windows Job Object isolation.
    /// 设置或清除当前会话/工作区已知基线失败集合 / Set or clear known baseline failures for TargetedVerify.
    pub fn set_evidence_read_quota(&mut self, max_handle_bytes: Option<usize>, max_session_bytes: Option<usize>) {
        self.evidence_max_handle_bytes = max_handle_bytes;
        self.evidence_max_session_bytes = max_session_bytes;
    }

    pub fn evidence_read_meter(&self) -> Result<Option<Value>, ToolsError> {
        let Some(sid) = self.attachment_session.as_deref() else {
            return Ok(None);
        };
        Ok(self.store.evidence_read_meter(sid)?)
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
            }
        }
    }

    /// Select the trusted host runner, e.g. a configured project environment.
    /// This is deliberately not configurable via model arguments.
    pub fn set_pytest_bin(&mut self, executable: Option<String>) {
        self.pytest_bin = executable;
    }

    pub fn set_baseline_failures(&mut self, failures: Option<Vec<String>>) {
        self.baseline_failures = failures;
    }

    /// 获取当前已记录的基线失败集合 / Get recorded baseline failures if known.
    pub fn baseline_failures(&self) -> Option<&[String]> {
        self.baseline_failures.as_deref()
    }

    /// h.verify_targets：写后受控定向验证（复用 exec.rs 执行器与工作区写租约）。
    /// h.verify_targets: controlled post-write targeted pytest verification.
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
        let guard = lock.try_lock().map_err(|_| {
            ToolsError::rejected(
                RejectionCode::WorkspaceLocked,
                "workspace write lease is held; cannot execute h.verify_targets",
                json!({ "targets": opts.targets }),
            )
        })?;
        // Do not fall back implicitly to an older green attempt after a new
        // check fails before it can return a receipt.
        self.last_verify_result = None;
        if opts.baseline_failures.is_none() {
            opts.baseline_failures = self.baseline_failures.clone();
        }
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

    pub fn last_verify_result(&self) -> Option<&crate::targeted_verify::VerifyTargetsResult> {
        self.last_verify_result.as_ref()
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

    pub fn bash(&mut self, cmd: &str, opts: BashOptions) -> Result<BashResult, ToolsError> {
        let mut res = self.prepare_bash(cmd.to_owned(), opts)()?;
        self.finish_bash(&mut res);
        Ok(res)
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
            let _guard = lock.try_lock().map_err(|_| {
                ToolsError::rejected(
                    RejectionCode::WorkspaceLocked,
                    "workspace write lease is held; cannot execute h.bash",
                    json!({"cmd":cmd}),
                )
            })?;
            // Arbitrary shell writes cannot be predicted. Serialize admission only;
            // file tools use path locks and revision CAS at the actual write.
            drop(_guard);
            execute_bash(&root, &cmd, opts, &features, &jobs, Some(&store))
        }
    }

    pub fn finish_bash(&self, res: &mut BashResult) {
        self.maybe_issue_bash_evidence_handle(res, "bash");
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
                cleanup_timeout: Some(Duration::from_secs(2)),
                ..Default::default()
            },
        ))
    }

    /// The caller still holds the foreground slot. Preserve the session's
    /// implicit verification receipt only when this script never detached.
    pub fn accept_foreground_verification(&mut self, fork: &Self) {
        self.last_verify_result.clone_from(&fork.last_verify_result);
    }

    pub fn keeper_batch(&self) -> KeeperBatch {
        KeeperBatch {
            active: self.active_batch.clone().expect("active keeper batch"),
            entries: self.journal.entries().to_vec(),
            last_verify_result: self.last_verify_result.clone(),
        }
    }

    pub fn restore_keeper_batch(&mut self, saved: KeeperBatch, origin: (JobId, RunId)) -> Result<(), ToolsError> {
        if self.active_batch.is_some()
            || !self.journal.entries().is_empty()
            || saved.active.bridge_origin.as_ref() != Some(&origin)
            || saved.active.entry_indices.iter().any(|&i| i >= saved.entries.len())
        {
            return Err(ToolsError::InvalidArgument("inconsistent keeper batch".into()));
        }
        BATCH_SEQ.fetch_max(saved.active.batch_id + 1, Ordering::Relaxed);
        self.journal.restore_keeper_entries(saved.entries);
        self.active_batch = Some(saved.active);
        self.last_verify_result = saved.last_verify_result;
        Ok(())
    }

    /// An empty batch can be reconstructed under the same identity after GO.
    pub fn hot_empty_batch(&self) -> Option<u64> {
        self.active_batch
            .as_ref()
            .filter(|b| {
                !b.options.squash_transaction
                    && b.entry_indices.is_empty()
                    && b.touched_files.is_empty()
                    && b.changes.is_empty()
            })
            .map(|b| b.batch_id)
    }

    pub fn restore_hot_empty_batch(&mut self, id: u64, origin: (JobId, RunId)) -> Result<(), ToolsError> {
        let opts = BatchOptions { squash_transaction: false, ..BatchOptions::with_two_tier() };
        self.begin_batch_with_origin(opts, Some(origin))?;
        self.active_batch.as_mut().unwrap().batch_id = id;
        BATCH_SEQ.fetch_max(id + 1, Ordering::Relaxed);
        Ok(())
    }

    /// h.daemon_start：启动长驻后台开发服务 / h.daemon_start: start a long-lived background daemon.
    pub fn daemon_start(&mut self, id: &str, cmd: &str, opts: DaemonStartOptions) -> Result<DaemonStatus, ToolsError> {
        self.daemons.start(id, cmd, opts)
    }

    /// h.daemon_logs：从环形缓冲拉取守护服务日志 / h.daemon_logs: fetch trailing ring-buffer logs.
    pub fn daemon_logs(&self, id: &str, opts: DaemonLogsOptions) -> Result<DaemonLogs, ToolsError> {
        self.daemons.logs(id, opts)
    }

    /// h.daemon_stop：停止守护服务并清理整棵进程树 / h.daemon_stop: terminate daemon process tree.
    pub fn daemon_stop(&mut self, id: &str) -> Result<DaemonStatus, ToolsError> {
        self.daemons.stop(id)
    }

    /// h.evidence_slice：按需读取属于当前会话的工具输出证据切片（支持不透明 handle 与兼容 ref，上限 8192 字节，UTF-8 边界安全）。
    /// h.evidence_slice: read an on-demand UTF-8-safe byte slice via session handle or session-owned ref.
    pub fn evidence_slice(
        &self,
        blob_hash: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<EvidenceSlice, ToolsError> {
        let Some(session_id) = self.attachment_session.as_deref() else {
            return Err(ToolsError::PermissionDenied(
                "PERMISSION_DENIED: evidence ref is not accessible in the current session".to_owned(),
            ));
        };
        self.evidence_slice_for_session(session_id, blob_hash, offset, limit, "gateway")
    }

    pub fn evidence_slice_for_session(
        &self,
        session_id: &str,
        blob_hash: &str,
        offset: usize,
        limit: Option<usize>,
        caller: &str,
    ) -> Result<EvidenceSlice, ToolsError> {
        self.store
            .read_evidence_slice_metered(session_id, blob_hash, offset, limit, caller, self.evidence_max_session_bytes)
            .map_err(|err| match err {
                StoreError::InvalidArgument(msg)
                    if msg.starts_with("PERMISSION_DENIED:") || msg.starts_with("QUOTA_EXCEEDED:") =>
                {
                    ToolsError::PermissionDenied(msg)
                }
                StoreError::InvalidArgument(msg) => ToolsError::InvalidArgument(msg),
                StoreError::NotFound { entity, id } => ToolsError::InvalidArgument(format!(
                    "EVIDENCE_BLOB_MISSING: {entity} not found for evidence ref '{id}'"
                )),
                other => ToolsError::Store(other),
            })
    }

    pub fn evidence_slice_by_handle_for_session(
        &self,
        session_id: &str,
        handle: &str,
        anchor: EvidenceAnchor,
        offset: usize,
        limit: Option<usize>,
        caller: &str,
    ) -> Result<HandleEvidenceSlice, ToolsError> {
        self.store
            .read_evidence_slice_by_handle(EvidenceSliceRequest {
                session_id,
                handle,
                anchor,
                offset,
                limit,
                caller,
                max_handle_bytes: self.evidence_max_handle_bytes,
                max_session_bytes: self.evidence_max_session_bytes,
            })
            .map_err(|err| match err {
                StoreError::InvalidArgument(msg)
                    if msg.starts_with("PERMISSION_DENIED:") || msg.starts_with("QUOTA_EXCEEDED:") =>
                {
                    ToolsError::PermissionDenied(msg)
                }
                StoreError::InvalidArgument(msg) => ToolsError::InvalidArgument(msg),
                other => ToolsError::Store(other),
            })
    }

    pub fn evidence_slice_from_args(&self, session_override: Option<&str>, args: &Value) -> Result<Value, ToolsError> {
        self.evidence_slice_from_args_with_caller(session_override, args, "classic")
    }

    pub fn evidence_slice_from_args_with_caller(
        &self,
        session_override: Option<&str>,
        args: &Value,
        caller: &str,
    ) -> Result<Value, ToolsError> {
        let Some(obj) = args.as_object() else {
            return Err(ToolsError::InvalidArgument(
                "INVALID_ARGUMENT: evidence_slice requires an object argument".to_owned(),
            ));
        };

        let offset = match obj.get("offset") {
            None | Some(Value::Null) => 0usize,
            Some(v) => {
                if let Some(i) = v.as_i64() {
                    if i < 0 {
                        return Err(ToolsError::InvalidArgument(format!(
                            "OUT_OF_BOUNDS: evidence_slice offset {i} must be non-negative"
                        )));
                    }
                    usize::try_from(i).map_err(|_| {
                        ToolsError::InvalidArgument(format!("OUT_OF_BOUNDS: evidence_slice offset {i} overflow"))
                    })?
                } else if let Some(u) = v.as_u64() {
                    usize::try_from(u).map_err(|_| {
                        ToolsError::InvalidArgument(format!("OUT_OF_BOUNDS: evidence_slice offset {u} overflow"))
                    })?
                } else {
                    return Err(ToolsError::InvalidArgument(
                        "INVALID_ARGUMENT: evidence_slice 'offset' must be an integer".to_owned(),
                    ));
                }
            }
        };

        let limit = match obj.get("limit") {
            None | Some(Value::Null) => None,
            Some(v) => {
                if let Some(i) = v.as_i64() {
                    if i < 0 {
                        return Err(ToolsError::InvalidArgument(format!(
                            "INVALID_ARGUMENT: evidence_slice limit {i} must be non-negative"
                        )));
                    }
                    Some(usize::try_from(i).unwrap_or(usize::MAX))
                } else if let Some(u) = v.as_u64() {
                    Some(usize::try_from(u).unwrap_or(usize::MAX))
                } else {
                    return Err(ToolsError::InvalidArgument(
                        "INVALID_ARGUMENT: evidence_slice 'limit' must be an integer".to_owned(),
                    ));
                }
            }
        };

        let sid = match session_override {
            Some(s) => s,
            None => match self.attachment_session.as_deref() {
                Some(s) => s,
                None => {
                    return Err(ToolsError::PermissionDenied(
                        "PERMISSION_DENIED: evidence ref is not accessible in the current session".to_owned(),
                    ));
                }
            },
        };

        if obj.contains_key("handle") {
            let handle = obj
                .get("handle")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    ToolsError::InvalidArgument(
                        "INVALID_ARGUMENT: evidence_slice requires a non-empty 'handle' string".to_owned(),
                    )
                })?;

            let anchor = match obj.get("anchor") {
                None | Some(Value::Null) => EvidenceAnchor::Head,
                Some(Value::String(s)) => match s.trim() {
                    "head" => EvidenceAnchor::Head,
                    "tail" => EvidenceAnchor::Tail,
                    other => {
                        return Err(ToolsError::InvalidArgument(format!(
                            "INVALID_ARGUMENT: evidence_slice 'anchor' must be 'head' or 'tail', got '{other}'"
                        )));
                    }
                },
                Some(_) => {
                    return Err(ToolsError::InvalidArgument(
                        "INVALID_ARGUMENT: evidence_slice 'anchor' must be 'head' or 'tail'".to_owned(),
                    ));
                }
            };

            let res = self.evidence_slice_by_handle_for_session(sid, &handle, anchor, offset, limit, caller)?;
            return Ok(serde_json::to_value(res)?);
        }

        let blob_hash = match obj.get("ref") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
            Some(Value::Object(ref_obj)) => ref_obj
                .get("blake3")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| {
                    ToolsError::InvalidArgument(
                        "INVALID_ARGUMENT: evidence_slice 'ref' object must contain a non-empty 'blake3' string"
                            .to_owned(),
                    )
                })?,
            _ => {
                return Err(ToolsError::InvalidArgument(
                    "INVALID_ARGUMENT: evidence_slice requires 'handle' or 'ref' (BlobRef or blake3 string)".to_owned(),
                ));
            }
        };

        let res = self.evidence_slice_for_session(sid, &blob_hash, offset, limit, caller)?;
        Ok(serde_json::to_value(res)?)
    }

    /// 列出全部受管守护服务 / List all managed daemons.
    pub fn daemon_list(&self) -> Vec<DaemonStatus> {
        self.daemons.list()
    }

    /// 尝试立即获取工作区写租约；若已被占用返回 WORKSPACE_LOCKED。
    /// Try to acquire the workspace write lease immediately; reject with WORKSPACE_LOCKED if held.
    pub fn try_acquire_write_lease(&self) -> Result<WorkspaceWriteLease<'_>, ToolsError> {
        match self.write_lock.try_lock() {
            Ok(guard) => Ok(WorkspaceWriteLease { _guard: guard }),
            Err(_) => Err(ToolsError::rejected(
                RejectionCode::WorkspaceLocked,
                "workspace write lease is already held by another operation",
                json!({ "workspace_root": self.workspace_root.display().to_string() }),
            )),
        }
    }

    /// h.read：读取文件行切片或大纲，带 BLAKE3 摘要与 rev_short。
    /// h.read: read file slice or outline with BLAKE3 digest and rev_short.
    pub fn read(&self, path: &str, opts: ReadOptions) -> Result<ReadResult, ToolsError> {
        self.read_with_cancel(path, opts, None)
    }

    /// 可取消的 h.read / Cancellable variant of read.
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

    /// h.grep：工作区正则搜索（支持 path、glob、context_lines、max_matches）。
    /// h.grep: search workspace files with regex, optional path/glob filter, and context lines.
    pub fn grep(&self, pattern: &str, opts: GrepOptions) -> Result<GrepResult, ToolsError> {
        self.grep_with_cancel(pattern, opts, None)
    }

    /// 可取消的 h.grep / Cancellable variant of grep.
    pub fn grep_with_cancel(
        &self,
        pattern: &str,
        opts: GrepOptions,
        cancel: Option<&crate::CancelToken>,
    ) -> Result<GrepResult, ToolsError> {
        grep_workspace_with_cancel(&self.workspace_root, pattern, opts, cancel)
    }

    /// h.glob：工作区文件 glob 搜索 / h.glob: list workspace files matching a glob pattern.
    pub fn glob(&self, pattern: &str, opts: GlobOptions) -> Result<GlobResult, ToolsError> {
        self.glob_with_cancel(pattern, opts, None)
    }

    /// 可取消的 h.glob / Cancellable variant of glob.
    pub fn glob_with_cancel(
        &self,
        pattern: &str,
        opts: GlobOptions,
        cancel: Option<&crate::CancelToken>,
    ) -> Result<GlobResult, ToolsError> {
        glob_workspace_with_cancel(&self.workspace_root, pattern, opts, cancel)
    }

    /// h.edit：两阶段写入（写前 BLAKE3 快照进 journal -> CAS 写盘 -> 标内存 Applied -> 持久化）与乐观并发校验。
    /// h.edit: two-phase write (pre-write BLAKE3 snapshot -> CAS disk write -> mark Applied -> persist) + CAS check.
    pub fn edit(
        &mut self,
        path: &str,
        edits: Vec<EditHunk>,
        expected_rev: &str,
    ) -> Result<FileMutationResult, ToolsError> {
        let lock = Arc::clone(&self.write_lock);
        let _guard = lock.try_lock().map_err(|_| {
            ToolsError::rejected(
                RejectionCode::WorkspaceLocked,
                "workspace write lease is held; cannot apply h.edit",
                json!({ "path": path }),
            )
        })?;

        let prepared = prepare_edit(&self.workspace_root, path, edits, expected_rev)?;
        let after_blob_ref = BlobRef::from_bytes(&prepared.after_bytes, "application/octet-stream");
        let batch_id = self.active_batch.as_ref().map(|b| b.batch_id);

        // 第一阶段：写盘前先持久化写前 BLAKE3 快照与 phase='prepared' 审计记录。
        // Phase 1: Persist pre-write BLAKE3 snapshot & phase='prepared' before modifying disk.
        let entry_idx = self.journal.prepare_change_with_origin(
            batch_id,
            &prepared.wp,
            ChangeOperation::Replace,
            Some(&prepared.before_bytes),
            self.active_batch.as_ref().and_then(|b| b.bridge_origin.clone()),
        )?;
        let change_id = self.journal.entries()[entry_idx].change_id.to_string();

        // 写盘前先登记进 active_batch，确保即便后续 store 报错也能被批次自动回滚。
        // Register entry_idx in active_batch before disk write so post-write store failures still roll back.
        if let Some(batch) = self.active_batch.as_mut() {
            batch.entry_indices.push(entry_idx);
        }

        // 第二阶段：带 rename 前置 CAS 校验的原子写入；若 I/O 失败标为 uncertain 并返回 OPERATION_UNCERTAIN。
        // Phase 2: Atomic CAS write; on I/O failure mark uncertain and reject with OPERATION_UNCERTAIN.
        if let Err(err) = atomic_write_bytes_cas(&prepared.wp.abs, Some(&prepared.before_blake3), &prepared.after_bytes)
        {
            if err.rejection_code() == Some(RejectionCode::StaleRevision) {
                if let Some(batch) = self.active_batch.as_mut() {
                    batch.entry_indices.pop();
                }
                self.journal.abort_prepared_change(entry_idx);
                return Err(err);
            }
            self.journal.mark_uncertain(entry_idx);
            return Err(ToolsError::rejected(
                RejectionCode::OperationUncertain,
                format!("disk write failed for {}: {err}", prepared.wp.display),
                json!({
                    "change_id": change_id,
                    "path": prepared.wp.display,
                    "before_blake3": prepared.before_blake3,
                    "cause": err.to_string(),
                }),
            ));
        }

        // 写盘成功立即在内存标记 Applied（无失败路径），再持久化至 store。
        // Immediately mark Applied in memory upon disk write success before store persistence.
        self.journal.mark_applied_in_memory(entry_idx, after_blob_ref, prepared.unified_diff.clone());

        let result = FileMutationResult {
            change_id,
            path: prepared.wp.display.clone(),
            operation: ChangeOperation::Replace,
            before_rev_short: Some(prepared.before_rev_short),
            before_blake3: Some(prepared.before_blake3),
            after_rev_short: prepared.after_rev_short,
            after_blake3: prepared.after_blake3,
            unified_diff: prepared.unified_diff.clone(),
        };

        if let Some(batch) = self.active_batch.as_mut() {
            batch.touched_files.push(TouchedFile {
                path_display: prepared.wp.display,
                abs_path: prepared.wp.abs,
                operation: ChangeOperation::Replace,
            });
            batch.changes.push(result.clone());
        }

        if let Err(err) = self.journal.persist_applied_in_store(
            entry_idx,
            Some(&prepared.before_bytes),
            Some(&prepared.after_bytes),
            &prepared.unified_diff,
        ) {
            if self.active_batch.is_none() {
                let _ = self.journal.rollback_entries(&[entry_idx]);
            }
            return Err(err);
        }

        Ok(result)
    }

    /// h.write：两阶段整文件写入/新建，带可选 expected_rev、防盲覆盖保护与 CAS 落盘。
    /// h.write: two-phase full-file write/create with expected_rev CAS protection.
    pub fn write(&mut self, path: &str, content: &str, opts: WriteOptions) -> Result<FileMutationResult, ToolsError> {
        let lock = Arc::clone(&self.write_lock);
        let _guard = lock.try_lock().map_err(|_| {
            ToolsError::rejected(
                RejectionCode::WorkspaceLocked,
                "workspace write lease is held; cannot apply h.write",
                json!({ "path": path }),
            )
        })?;

        let prepared = prepare_write(&self.workspace_root, path, content, opts)?;
        self.commit_write(prepared)
    }

    fn commit_write(&mut self, prepared: crate::files::PreparedWrite) -> Result<FileMutationResult, ToolsError> {
        let after_blob_ref = BlobRef::from_bytes(&prepared.after_bytes, "application/octet-stream");
        let batch_id = self.active_batch.as_ref().map(|b| b.batch_id);

        // 第一阶段：持久化写前快照与 phase='prepared'。
        // Phase 1: Persist pre-write snapshot and phase='prepared'.
        let entry_idx = self.journal.prepare_change_with_origin(
            batch_id,
            &prepared.wp,
            prepared.operation,
            prepared.before_bytes.as_deref(),
            self.active_batch.as_ref().and_then(|b| b.bridge_origin.clone()),
        )?;
        let change_id = self.journal.entries()[entry_idx].change_id.to_string();

        if let Some(batch) = self.active_batch.as_mut() {
            batch.entry_indices.push(entry_idx);
        }

        // 第二阶段：CAS 原子落盘，I/O 失败标 uncertain 并返回 OPERATION_UNCERTAIN。
        // Phase 2: Atomic CAS disk write; on I/O error mark uncertain and reject with OPERATION_UNCERTAIN.
        if let Err(err) =
            atomic_write_bytes_cas(&prepared.wp.abs, prepared.before_blake3.as_deref(), &prepared.after_bytes)
        {
            if err.rejection_code() == Some(RejectionCode::StaleRevision) {
                if let Some(batch) = self.active_batch.as_mut() {
                    batch.entry_indices.pop();
                }
                self.journal.abort_prepared_change(entry_idx);
                return Err(err);
            }
            self.journal.mark_uncertain(entry_idx);
            return Err(ToolsError::rejected(
                RejectionCode::OperationUncertain,
                format!("disk write failed for {}: {err}", prepared.wp.display),
                json!({
                    "change_id": change_id,
                    "path": prepared.wp.display,
                    "before_blake3": prepared.before_blake3,
                    "cause": err.to_string(),
                }),
            ));
        }

        self.journal.mark_applied_in_memory(entry_idx, after_blob_ref, prepared.unified_diff.clone());

        let result = FileMutationResult {
            change_id,
            path: prepared.wp.display.clone(),
            operation: prepared.operation,
            before_rev_short: prepared.before_rev_short,
            before_blake3: prepared.before_blake3,
            after_rev_short: prepared.after_rev_short,
            after_blake3: prepared.after_blake3,
            unified_diff: prepared.unified_diff.clone(),
        };

        if let Some(batch) = self.active_batch.as_mut() {
            batch.touched_files.push(TouchedFile {
                path_display: prepared.wp.display,
                abs_path: prepared.wp.abs,
                operation: prepared.operation,
            });
            batch.changes.push(result.clone());
        }

        if let Err(err) = self.journal.persist_applied_in_store(
            entry_idx,
            prepared.before_bytes.as_deref(),
            Some(&prepared.after_bytes),
            &prepared.unified_diff,
        ) {
            if self.active_batch.is_none() {
                let _ = self.journal.rollback_entries(&[entry_idx]);
            }
            return Err(err);
        }

        Ok(result)
    }

    /// 删除文件（apply_patch 用）：与 write 同样的两阶段日志，带 file_write_lock + symlink/reparse 校验 + expected_rev CAS。
    /// Delete a file (used by apply_patch): same two-phase journal as write, with path lock, symlink guard, and pre-delete CAS check.
    fn delete_locked(&mut self, path: &str, expected_rev: &str) -> Result<FileMutationResult, ToolsError> {
        let wp = crate::files::resolve_workspace_path(&self.workspace_root, path)?;
        let meta = std::fs::symlink_metadata(&wp.abs).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                ToolsError::NotFound { path: wp.display.clone() }
            } else {
                ToolsError::Io(err)
            }
        })?;
        if !meta.is_file() || crate::files::is_reparse_or_symlink(&meta) {
            return Err(ToolsError::rejected(
                RejectionCode::StaleRevision,
                format!("target {} is not a regular file (symlink or reparse point rejected)", wp.display),
                json!({ "path": wp.display, "expected_rev": expected_rev }),
            ));
        }
        let raw = std::fs::read(&wp.abs)?;
        let (full, short) = crate::files::compute_blake3(&raw);
        if expected_rev != short && expected_rev != full {
            return Err(ToolsError::rejected(
                RejectionCode::StaleRevision,
                format!("stale revision on {}: expected {}, actual {}", wp.display, expected_rev, short),
                json!({ "path": wp.display, "expected_rev": expected_rev, "actual_rev_short": short, "actual_blake3": full }),
            ));
        }
        let before_text = crate::text_codec::decode(&raw).map(|(t, _)| t).unwrap_or_default();
        let diff = crate::files::build_unified_diff(&wp.display, &before_text, "");
        let batch_id = self.active_batch.as_ref().map(|b| b.batch_id);
        let entry_idx = self.journal.prepare_change_with_origin(
            batch_id,
            &wp,
            ChangeOperation::Delete,
            Some(&raw),
            self.active_batch.as_ref().and_then(|b| b.bridge_origin.clone()),
        )?;
        let change_id = self.journal.entries()[entry_idx].change_id.to_string();
        if let Some(batch) = self.active_batch.as_mut() {
            batch.entry_indices.push(entry_idx);
        }
        if let Err(err) = crate::files::atomic_remove_file_cas(&wp.abs, &full) {
            self.journal.abort_prepared_change(entry_idx);
            if let Some(batch) = self.active_batch.as_mut() {
                batch.entry_indices.pop();
            }
            return Err(err);
        }
        self.journal.mark_deleted_in_memory(entry_idx, diff.clone());
        let result = FileMutationResult {
            change_id,
            path: wp.display.clone(),
            operation: ChangeOperation::Delete,
            before_rev_short: Some(short),
            before_blake3: Some(full),
            after_rev_short: String::new(),
            after_blake3: String::new(),
            unified_diff: diff.clone(),
        };
        if let Some(batch) = self.active_batch.as_mut() {
            batch.touched_files.push(TouchedFile {
                path_display: wp.display,
                abs_path: wp.abs,
                operation: ChangeOperation::Delete,
            });
            batch.changes.push(result.clone());
        }
        if let Err(err) = self.journal.persist_applied_in_store(entry_idx, Some(&raw), None, &diff) {
            if self.active_batch.is_none() {
                let _ = self.journal.rollback_entries(&[entry_idx]);
            }
            return Err(err);
        }
        Ok(result)
    }

    /// h.apply_patch：默认先解析并在内存里校验整个补丁，全部通过后才逐文件写入（每个文件照常记 file_change）。
    /// h.apply_patch: parse and validate the whole patch in memory, then write file by file through write/delete.
    pub fn apply_patch(&mut self, patch: &str) -> Result<Vec<FileMutationResult>, ToolsError> {
        self.apply_patch_with_options(patch, false)
    }

    /// h.apply_patch（可选逐文件部分提交）：
    /// - partial == false：全量校验通过后才写入；若有失败则一次返回所有出错文件的诊断且不写入任何文件。
    /// - partial == true：逐文件校验并立即提交通过的文件；若有部分文件失败，保留已提交文件并在错误详情中列出 applied 与 failed。
    pub fn apply_patch_with_options(
        &mut self,
        patch: &str,
        partial: bool,
    ) -> Result<Vec<FileMutationResult>, ToolsError> {
        let ops = crate::apply_patch::parse(patch)?;
        let lock = Arc::clone(&self.write_lock);
        let _guard = lock.try_lock().map_err(|_| {
            ToolsError::rejected(
                RejectionCode::WorkspaceLocked,
                "workspace write lease is held; cannot apply patch",
                json!({}),
            )
        })?;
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

    fn commit_planned_actions(
        &mut self,
        planned: Vec<crate::apply_patch::Planned>,
    ) -> Result<Vec<FileMutationResult>, ToolsError> {
        let first_entry = self.journal.entries().len();
        let mut results = Vec::with_capacity(planned.len());
        for action in planned {
            let result = match action {
                crate::apply_patch::Planned::Write(prepared) => self.commit_write(prepared),
                crate::apply_patch::Planned::Delete { path, expected_rev } => self.delete_locked(&path, &expected_rev),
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
            results.push(result);
        }
        Ok(results)
    }

    /// 开启文件修改批次（批次内不中途预检，commit_batch 时统一双层预检）。
    /// Begin a file-mutation batch (preflight is deferred until commit_batch).
    /// Caller holds the gateway mutex throughout. Never mix a standalone edit
    /// into the suspended script's journal or commit its pending changes.
    pub fn standalone<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let suspended = self.active_batch.take();
        let result = f(self);
        self.active_batch = suspended;
        result
    }

    pub fn begin_batch(&mut self, options: BatchOptions) -> Result<u64, ToolsError> {
        self.begin_batch_with_origin(options, None)
    }

    pub fn begin_batch_with_origin(
        &mut self,
        options: BatchOptions,
        bridge_origin: Option<(JobId, RunId)>,
    ) -> Result<u64, ToolsError> {
        if self.active_batch.is_some() {
            return Err(ToolsError::InvalidArgument("a batch is already active on this ToolGateway".to_owned()));
        }
        let batch_id = BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        self.active_batch = Some(ActiveBatch {
            batch_id,
            options,
            bridge_origin,
            entry_indices: Vec::new(),
            touched_files: Vec::new(),
            changes: Vec::new(),
        });
        Ok(batch_id)
    }

    /// 提交当前批次（SPEC 1.8 & 4.4）：
    /// - 只读批次（touched_files 为空）且未显式传入 squash_transaction=true：
    ///   返回 READONLY_TX_NO_AUTO_SQUASH 且 squash_allowed = false；
    /// - 有文件写入且 enable_silent_preflight 为 true 时执行双层静默预检：
    ///   - Passed / Skipped（超时）/ NotRun：写入保留，squash_allowed = true；
    ///   - Failed（真实语法/编译错误）：**文件写入保留落地、不回滚**，journal 快照保留供将来显式撤销；
    ///     返回 PREFLIGHT_FAILED_NO_SQUASH、squash_allowed = false 并附带预检报错行。
    ///
    /// Commit active batch (SPEC 1.8 & 4.4):
    /// - Readonly batch without squash_transaction=true -> READONLY_TX_NO_AUTO_SQUASH + squash_allowed=false;
    /// - Mutating batch with enable_silent_preflight=true -> runs two-tier preflight:
    ///   - Passed / Skipped (timeout) / NotRun -> writes stay landed, squash_allowed=true;
    ///   - Failed -> writes stay landed (no rollback), snapshots preserved, returns PREFLIGHT_FAILED_NO_SQUASH,
    ///     squash_allowed=false, and diagnostic error lines.
    pub fn commit_batch(&mut self) -> Result<BatchReport, ToolsError> {
        let batch = self
            .active_batch
            .take()
            .ok_or_else(|| ToolsError::InvalidArgument("no active batch to commit".to_owned()))?;

        if batch.touched_files.is_empty() {
            if !batch.options.squash_transaction {
                return Ok(BatchReport {
                    batch_id: batch.batch_id,
                    changes: batch.changes,
                    preflight: None,
                    squash_allowed: false,
                    rejection_code: Some(RejectionCode::ReadonlyTxNoAutoSquash),
                    diagnostics: Vec::new(),
                });
            }
            return Ok(BatchReport {
                batch_id: batch.batch_id,
                changes: batch.changes,
                preflight: None,
                squash_allowed: true,
                rejection_code: None,
                diagnostics: Vec::new(),
            });
        }

        if !self.features.enable_silent_preflight {
            return Ok(BatchReport {
                batch_id: batch.batch_id,
                changes: batch.changes,
                preflight: None,
                squash_allowed: true,
                rejection_code: None,
                diagnostics: Vec::new(),
            });
        }

        let run_tier2 =
            batch.options.run_tier2.unwrap_or(batch.options.squash_transaction || self.features.enable_tier2_preflight);
        let file_results = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let reporting =
            self.checker.reporting_files_with_tier2(Arc::clone(&file_results), self.features.enable_tier2_preflight);
        let tracked = reporting.is_some();
        let outcome = run_preflight_gate_arc(
            reporting.unwrap_or_else(|| Arc::clone(&self.checker)),
            &self.workspace_root,
            &batch.touched_files,
            batch.options.tier1_timeout,
            run_tier2,
            batch.options.tier2_timeout,
        );
        let results = tracked.then(|| file_results.lock().expect("preflight files").clone());
        self.journal.set_preflight_results(batch.batch_id, &batch.entry_indices, &outcome, results.as_ref());

        if outcome.status == PreflightStatus::Failed {
            let diagnostics = outcome.diagnostics.clone();
            return Ok(BatchReport {
                batch_id: batch.batch_id,
                changes: batch.changes,
                preflight: Some(outcome),
                squash_allowed: false,
                rejection_code: Some(RejectionCode::PreflightFailedNoSquash),
                diagnostics,
            });
        }

        let squash_allowed = outcome.allow_squash;
        let diagnostics = outcome.diagnostics.clone();
        Ok(BatchReport {
            batch_id: batch.batch_id,
            changes: batch.changes,
            preflight: Some(outcome),
            squash_allowed,
            rejection_code: None,
            diagnostics,
        })
    }

    /// 显式回滚当前活动批次内的全部已写文件（带 RESTORE_EXTERNAL_MODIFIED 防覆盖校验）。
    /// Explicitly roll back all applied changes in the active batch (with RESTORE_EXTERNAL_MODIFIED guard).
    pub fn rollback_batch(&mut self) -> Result<RollbackReport, ToolsError> {
        let batch = self
            .active_batch
            .take()
            .ok_or_else(|| ToolsError::InvalidArgument("no active batch to roll back".to_owned()))?;
        self.journal.rollback_entries(&batch.entry_indices)
    }

    /// 显式撤销已提交批次（通过 commit_batch 保留在 journal 中的 BLAKE3 快照精确恢复，带外部修改保护）。
    /// Explicitly undo/rewind a previously committed batch using preserved BLAKE3 snapshots (with external-edit guard).
    pub fn rollback_committed_batch(&mut self, batch_id: u64) -> Result<RollbackReport, ToolsError> {
        self.journal.rollback_batch(batch_id)
    }

    /// 闭包式执行事务性多文件修改批次：
    /// 若闭包内报错则先回滚已写步骤（保留外部修改）并返回原错误；
    /// 若闭包成功则自动触发 commit_batch 执行双层静默预检门禁。
    ///
    /// Execute a transactional multi-file batch via closure:
    /// rolls back partial writes on closure error, or runs commit_batch preflight gate on success.
    pub fn execute_batch<T, F>(&mut self, options: BatchOptions, f: F) -> Result<BatchOutcome<T>, ToolsError>
    where
        F: FnOnce(&mut BatchSession<'_>) -> Result<T, ToolsError>,
    {
        self.begin_batch(options)?;
        let res = {
            let mut session = BatchSession { gateway: self };
            f(&mut session)
        };
        match res {
            Ok(value) => {
                let report = self.commit_batch()?;
                Ok(BatchOutcome { value, report })
            }
            Err(err) => {
                let rb = self.rollback_batch()?;
                if !rb.all_restored {
                    return Err(ToolsError::rejected(
                        RejectionCode::RestoreExternalModified,
                        format!("batch aborted ({err}) and rollback refused to overwrite externally modified file(s)"),
                        json!({
                            "cause": err.to_string(),
                            "rollback": rb,
                        }),
                    ));
                }
                Err(err)
            }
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

    pub fn keeper_daemon_ready(
        gateway: &Mutex<Self>,
        id: &str,
        port: u16,
        timeout: Duration,
        checkpoint: impl FnMut() -> Result<(), ToolsError>,
    ) -> Result<bool, ToolsError> {
        let daemons = gateway.lock().unwrap().daemons.clone();
        Self::wait_daemon_ready(&daemons, id, port, timeout, checkpoint)
    }

    fn wait_daemon_ready(
        daemons: &DaemonManager,
        id: &str,
        port: u16,
        timeout: Duration,
        mut checkpoint: impl FnMut() -> Result<(), ToolsError>,
    ) -> Result<bool, ToolsError> {
        let started = std::time::Instant::now();
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        loop {
            checkpoint()?;
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero()
                || !daemons.status(id).is_ok_and(|s| s.state == harness_types::events::DaemonState::Running)
            {
                return Ok(false);
            }
            if std::net::TcpStream::connect_timeout(&addr, left.min(Duration::from_millis(100))).is_ok() {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(25).min(left));
        }
    }

    fn daemon_call(daemons: &DaemonManager, name: &str, args: Value) -> Result<Value, ToolsError> {
        match name {
            "daemon_start" | "h.daemon_start" => {
                #[derive(Deserialize)]
                struct Args {
                    id: String,
                    cmd: String,
                    #[serde(default)]
                    cwd: Option<String>,
                    #[serde(default)]
                    shell: BashShell,
                    #[serde(default)]
                    max_log_lines: Option<usize>,
                    #[serde(default)]
                    port: Option<u16>,
                    #[serde(default)]
                    persist: bool,
                    ready_timeout_ms: Option<u64>,
                }
                let a: Args = serde_json::from_value(args)?;
                if a.ready_timeout_ms.is_some() && a.port.is_none() {
                    return Err(ToolsError::InvalidArgument("ready_timeout_ms requires port".into()));
                }
                let res = daemons.start(
                    &a.id,
                    &a.cmd,
                    DaemonStartOptions {
                        cwd: a.cwd,
                        shell: a.shell,
                        max_log_lines: a.max_log_lines,
                        port: a.port,
                        persist: a.persist,
                        ..DaemonStartOptions::default()
                    },
                )?;
                let mut reply = serde_json::to_value(&res)?;
                if let (Some(ms), Some(port)) = (a.ready_timeout_ms, a.port) {
                    reply["ready"] =
                        json!(Self::wait_daemon_ready(daemons, &a.id, port, Duration::from_millis(ms), || Ok(()))?);
                }
                if res.job_id.is_some() {
                    reply["wait_hint"] = serde_json::json!("If the top-level job tool is available, use action=wait with this job_id to await this launch. Read logs with h.daemon_logs.");
                }
                Ok(reply)
            }
            "daemon_logs" | "h.daemon_logs" => {
                #[derive(Deserialize)]
                struct Args {
                    id: String,
                    #[serde(default)]
                    lines: Option<usize>,
                }
                let a: Args = serde_json::from_value(args)?;
                let res = daemons.logs(&a.id, DaemonLogsOptions { lines: a.lines })?;
                Ok(serde_json::to_value(res)?)
            }
            "daemon_stop" | "h.daemon_stop" => {
                #[derive(Deserialize)]
                struct Args {
                    id: String,
                }
                let a: Args = serde_json::from_value(args)?;
                let res = daemons.stop(&a.id)?;
                Ok(serde_json::to_value(res)?)
            }
            _ => Err(ToolsError::InvalidArgument("not a daemon tool".into())),
        }
    }

    /// 统一 JSON 工具分发入口（兼容 classic_tools 与 run_code h.* 工具名）。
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
                    #[serde(default, alias = "force_full")]
                    force: bool,
                    #[serde(default)]
                    fresh: bool,
                }
                let a: Args = serde_json::from_value(args)?;
                let res = self.read_with_cancel(
                    &a.path,
                    ReadOptions { start: a.start, end: a.end, outline_only: a.outline_only },
                    cancel.as_ref(),
                )?;
                let mut value = serde_json::to_value(res)?;
                if !(a.force || a.fresh) {
                    let cap = 32 * 1024;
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
                let a: Args = serde_json::from_value(args)?;
                let (edits, rev) = crate::files::resolve_edit_args(
                    self.workspace_root(),
                    &a.path,
                    a.edits,
                    a.expected_rev,
                    self.features().edit_by_string,
                )?;
                let res = self.edit(&a.path, edits, &rev)?;
                Ok(serde_json::to_value(res)?)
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
}

/// 活动批次作用域句柄，暴露 h.read / h.grep / h.edit / h.write。
/// Scoped handle for an active batch exposing h.read / h.grep / h.edit / h.write.
pub struct BatchSession<'a> {
    gateway: &'a mut ToolGateway,
}

impl<'a> BatchSession<'a> {
    pub fn read(&self, path: &str, opts: ReadOptions) -> Result<ReadResult, ToolsError> {
        self.gateway.read(path, opts)
    }

    pub fn grep(&self, pattern: &str, opts: GrepOptions) -> Result<GrepResult, ToolsError> {
        self.gateway.grep(pattern, opts)
    }

    pub fn edit(
        &mut self,
        path: &str,
        edits: Vec<EditHunk>,
        expected_rev: &str,
    ) -> Result<FileMutationResult, ToolsError> {
        self.gateway.edit(path, edits, expected_rev)
    }

    pub fn write(&mut self, path: &str, content: &str, opts: WriteOptions) -> Result<FileMutationResult, ToolsError> {
        self.gateway.write(path, content, opts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_store::StoreConfig;

    fn test_gateway() -> (tempfile::TempDir, PathBuf, ToolGateway) {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(tmp.path().join("store"))).unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let gw = ToolGateway::new(&ws, store, HarnessFeatures::default());
        (tmp, ws, gw)
    }

    #[test]
    fn bash_refuses_fields_that_play_no_part_in_the_run() {
        let advertised =
            json!({"cmd":"make","cwd":null,"timeout_ms":5,"rationale":"why","background":false,"foreground_wait_ms":3});
        assert_eq!(BashCall::parse(&advertised).unwrap().cmd, "make");
        for (args, why) in [
            (json!({"cmd":"make","path":["cargo test"]}), "unknown field `path`"),
            (json!({"cmd":"make","command":"cargo test"}), "unknown field `command`"),
            (json!({"cwd":"sub"}), "missing field `cmd`"),
        ] {
            let error = BashCall::parse(&args).unwrap_err().to_string();
            assert!(error.starts_with("invalid argument: bash: ") && error.contains(why), "{error}");
        }
        let twice = serde_json::from_str::<BashCall>(r#"{"cmd":"make","cmd":"cargo test"}"#).unwrap_err();
        assert!(twice.to_string().contains("duplicate field `cmd`"), "{twice}");
    }

    #[test]
    fn delete_locked_enforces_cas_and_rejects_symlinks_and_non_files() {
        let (_tmp, ws, mut gw) = test_gateway();
        let target = ws.join("victim.txt");
        std::fs::write(&target, b"original").unwrap();
        let (orig_full, orig_short) = crate::files::compute_blake3(b"original");

        // Stale revision rejected without deleting.
        let err = gw.delete_locked("victim.txt", "deadbeef").unwrap_err();
        assert_eq!(err.rejection_code(), Some(RejectionCode::StaleRevision));
        assert_eq!(std::fs::read(&target).unwrap(), b"original");

        // Pre-delete CAS helper rejects external modification under file_write_lock.
        std::fs::write(&target, b"external_edit").unwrap();
        let cas_err = crate::files::atomic_remove_file_cas(&target, &orig_full).unwrap_err();
        assert_eq!(cas_err.rejection_code(), Some(RejectionCode::StaleRevision));
        assert_eq!(std::fs::read(&target).unwrap(), b"external_edit");

        // Non-regular directory is rejected by both delete_locked and atomic_remove_file_cas.
        let dir = ws.join("adir");
        std::fs::create_dir(&dir).unwrap();
        let dir_err = gw.delete_locked("adir", &orig_short).unwrap_err();
        assert_eq!(dir_err.rejection_code(), Some(RejectionCode::StaleRevision));
        assert!(dir.is_dir());

        // Symlink target is rejected directly by atomic_remove_file_cas when OS allows symlinks.
        let real_file = ws.join("real.txt");
        std::fs::write(&real_file, b"keep-me").unwrap();
        let (real_full, _) = crate::files::compute_blake3(b"keep-me");
        let link = ws.join("link.txt");
        #[cfg(unix)]
        let link_created = std::os::unix::fs::symlink(&real_file, &link).is_ok();
        #[cfg(windows)]
        let link_created = std::os::windows::fs::symlink_file(&real_file, &link).is_ok();
        if link_created {
            let link_err = crate::files::atomic_remove_file_cas(&link, &real_full).unwrap_err();
            assert_eq!(link_err.rejection_code(), Some(RejectionCode::StaleRevision));
            assert!(std::fs::symlink_metadata(&link).is_ok());
            assert_eq!(std::fs::read(&real_file).unwrap(), b"keep-me");
        }

        // Valid current revision succeeds.
        let (cur_full, _) = crate::files::compute_blake3(b"external_edit");
        let res = gw.delete_locked("victim.txt", &cur_full).unwrap();
        assert_eq!(res.operation, ChangeOperation::Delete);
        assert!(!target.exists());
    }

    #[test]
    fn read_honors_force_force_full_and_fresh_flags() {
        let (_tmp, ws, mut gw) = test_gateway();
        let body = format!("HEAD\n{}\nTAIL\n", "a".repeat(40_000));
        std::fs::write(ws.join("big.txt"), body.as_bytes()).unwrap();

        // Default read clips > 32 KiB.
        let clipped = gw.call_tool("h.read", json!({ "path": "big.txt" })).unwrap();
        assert_eq!(clipped["output_truncated"], true);
        assert!(clipped["content"].as_str().unwrap().len() < body.len());

        // force: true, force_full: true, and fresh: true bypass the 32 KiB clipping shortcut.
        for flag in [
            json!({ "path": "big.txt", "force": true }),
            json!({ "path": "big.txt", "force_full": true }),
            json!({ "path": "big.txt", "fresh": true }),
        ] {
            let full = gw.call_tool("read", flag.clone()).unwrap();
            assert!(full.get("output_truncated").is_none(), "flag {flag} must bypass truncation");
            assert_eq!(full["content"].as_str().unwrap(), body);
        }

        // fresh: true reflects immediate disk updates and bypasses classic_read_preview truncation.
        let updated = format!("UPDATED\n{}\nEND\n", "b".repeat(40_000));
        std::fs::write(ws.join("big.txt"), updated.as_bytes()).unwrap();
        let fresh_val = gw.call_tool("h.read", json!({ "path": "big.txt", "fresh": true })).unwrap();
        assert_eq!(fresh_val["content"].as_str().unwrap(), updated);
        assert!(crate::model_view::classic_read_preview(
            "h.read",
            &json!({ "path": "big.txt", "fresh": true }),
            &fresh_val,
        )
        .is_none());
        assert!(crate::model_view::classic_read_preview(
            "read",
            &json!({ "path": "big.txt", "force": true }),
            &fresh_val,
        )
        .is_none());
    }
}
