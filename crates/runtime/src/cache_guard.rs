//! 缓存失效守卫：按「模型 + 通道（后端 ID）+ 能力表版本」动态监控并跨会话持久化 `lossless_thinking_switch` 降级。
//! Cache invalidation guard: per-(model, backend-channel, capability-table-version) runtime monitoring
//! and cross-session atomic JSON persistence for `lossless_thinking_switch` downgrades.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use harness_types::{EphemeralNotification, PersistentEvent, ProviderId};
use serde::{Deserialize, Serialize};

/// 缓存失效守卫触发动态降级时发出的 `server.warning` 事件码（SPEC 1.5）。
/// Warning code emitted via `EphemeralNotification::ServerWarning` on cache downgrade.
pub const CACHE_INVALIDATION_WARNING_CODE: &str = "CACHE_INVALIDATION_GUARD_DOWNGRADED";

/// 持久化文件损坏时发出的 `server.warning` 事件码 / Warning code when downgrade store JSON is corrupted.
pub const CAPABILITY_DOWNGRADE_FILE_CORRUPTED_WARNING_CODE: &str =
    "CAPABILITY_DOWNGRADE_STORE_CORRUPTED";

/// 持久化写入失败时发出的 `server.warning` 事件码 / Warning code when store persistence fails.
pub const CAPABILITY_DOWNGRADE_PERSIST_FAILED_WARNING_CODE: &str =
    "CAPABILITY_DOWNGRADE_STORE_PERSIST_FAILED";

/// 能力名称常量 / Capability name recorded in `backend.capability_downgraded` events and store records.
pub const CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH: &str = "lossless_thinking_switch";

/// 默认能力表版本 / Default capability table version when caller does not supply one.
pub const DEFAULT_CAPABILITY_TABLE_VERSION: &str = "v1";

/// 降级记录跨会话保留 TTL：7 天（毫秒）/ Cross-session downgrade retention TTL: 7 days (ms).
pub const CAPABILITY_DOWNGRADE_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// 跨进程文件锁默认等待截止时间，防止无限阻塞工作线程 / Default bounded file-lock wait timeout.
pub const DEFAULT_CAPABILITY_STORE_LOCK_TIMEOUT: Duration = Duration::from_millis(500);

/// 动态降级触发的最小下跌比例阈值（超过 50%，即 `actual * 2 < expected`）。
/// Percentage drop threshold (> 50%) that triggers downgrade.
pub const CACHE_DROP_THRESHOLD_PERCENT: u64 = 50;

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// 推荐的默认持久状态文件路径（基于用户家目录）：`<home>/.harness/state/capability_downgrades.json`。
/// Recommended default path relative to a user's home directory.
pub fn default_capability_downgrades_path(home_dir: &Path) -> PathBuf {
    home_dir
        .join(".harness")
        .join("state")
        .join("capability_downgrades.json")
}

/// 可注入时钟抽象（用于 7 天过期策略与确定性测试）/ Injectable clock trait for TTL evaluation.
pub trait Clock: Send + Sync + 'static {
    fn now_ms(&self) -> i64;
}

/// 系统实时时钟 / Wall-clock implementation backed by `SystemTime`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// 可控模拟时钟（测试用）/ Controllable manual clock for deterministic TTL tests.
#[derive(Debug)]
pub struct ManualClock {
    now_ms: AtomicI64,
}

impl ManualClock {
    pub fn new(now_ms: i64) -> Self {
        Self {
            now_ms: AtomicI64::new(now_ms),
        }
    }

    pub fn set_ms(&self, now_ms: i64) {
        self.now_ms.store(now_ms, Ordering::SeqCst);
    }

    pub fn advance_ms(&self, delta_ms: i64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }

    pub fn advance_days(&self, days: i64) {
        self.advance_ms(days * 24 * 60 * 60 * 1000);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

/// 「模型 + 通道（后端 ID）」内存键 / Per-model, per-backend-channel key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ModelChannelKey {
    pub provider_id: ProviderId,
    pub model_id: String,
}

impl ModelChannelKey {
    pub fn new(provider_id: ProviderId, model_id: impl Into<String>) -> Self {
        Self {
            provider_id,
            model_id: model_id.into(),
        }
    }
}

/// 跨会话持久化的降级复合键：`(provider_id, model_id, capability_table_version)`。
/// Cross-session persistence key for a capability downgrade entry.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CapabilityDowngradeKey {
    pub provider_id: ProviderId,
    pub model_id: String,
    pub capability_table_version: String,
}

/// 持久化文件中的单条降级记录 / Persisted capability downgrade entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DowngradeRecord {
    pub provider_id: ProviderId,
    pub model_id: String,
    pub capability_table_version: String,
    pub capability: String,
    pub downgraded_at_ms: i64,
    pub expected_cache_read: u64,
    pub actual_cache_read: u64,
}

impl DowngradeRecord {
    pub fn key(&self) -> CapabilityDowngradeKey {
        CapabilityDowngradeKey {
            provider_id: self.provider_id.clone(),
            model_id: self.model_id.clone(),
            capability_table_version: self.capability_table_version.clone(),
        }
    }

    pub fn is_valid_for(&self, current_table_version: &str, now_ms: i64) -> bool {
        self.capability_table_version == current_table_version
            && now_ms.saturating_sub(self.downgraded_at_ms) <= CAPABILITY_DOWNGRADE_TTL_MS
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CapabilityDowngradeFile {
    schema_version: u32,
    entries: Vec<DowngradeRecord>,
}

impl Default for CapabilityDowngradeFile {
    fn default() -> Self {
        Self {
            schema_version: 1,
            entries: Vec::new(),
        }
    }
}

/// 从 `CapabilityDowngradeStore` 加载的结果（含文件损坏告警）/ Result of loading downgraded capabilities.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CapabilityDowngradeLoadResult {
    pub entries: Vec<DowngradeRecord>,
    pub warnings: Vec<EphemeralNotification>,
}

/// 能力降级跨会话存储抽象 / Cross-session persistence trait for capability downgrades.
pub trait CapabilityDowngradeStore: Send + Sync + 'static {
    /// 加载当前能力表版本下未过期（<= 7 天）的降级记录；文件损坏时返回空列表并附带告警，绝不崩溃。
    fn load(&self, current_table_version: &str, now_ms: i64) -> CapabilityDowngradeLoadResult;

    /// 写入或更新一条降级记录，并在写入时顺带清除过期或版本不匹配的条目。
    fn upsert(
        &self,
        record: DowngradeRecord,
        current_table_version: &str,
        now_ms: i64,
    ) -> std::io::Result<()>;

    /// 手动清除指定 `(provider_id, model_id)` 的降级记录（并清理过期/旧版本条目）。
    fn clear_channel(
        &self,
        provider_id: &ProviderId,
        model_id: &str,
        current_table_version: &str,
        now_ms: i64,
    ) -> std::io::Result<()>;

    /// 手动清除全部降级记录 / Manually clear all persisted downgrade entries.
    fn clear_all(&self) -> std::io::Result<()>;
}

/// 测试用写入前故障注入钩子（在写入临时文件后、原子 `rename` 之前调用）。
/// Fault-injection hook invoked after writing the temp file and before atomic `rename`.
pub type BeforeRenameHook = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

// Locks cover individual synchronous transactions, never an Actor lifetime.
// Only weak entries are registered; the last store instance removes its entry.
static PATH_LOCKS: OnceLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> = OnceLock::new();

fn path_lock_key(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut base = absolute.as_path();
    let mut suffix = Vec::new();
    let mut resolved = loop {
        if let Ok(path) = base.canonicalize() {
            break path;
        }
        match (base.file_name(), base.parent()) {
            (Some(name), Some(parent)) => {
                suffix.push(name.to_owned());
                base = parent;
            }
            _ => {
                suffix.clear();
                break absolute.clone();
            }
        }
    };
    for component in suffix.into_iter().rev() {
        resolved.push(component);
    }
    let key = resolved.to_string_lossy().into_owned();
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

struct PathIoLock {
    key: String,
    inner: Arc<Mutex<()>>,
}
impl PathIoLock {
    fn new(path: &Path) -> Self {
        let key = path_lock_key(path);
        let mut locks = PATH_LOCKS
            .get_or_init(Default::default)
            .lock()
            .expect("path lock registry");
        let inner = locks.get(&key).and_then(Weak::upgrade).unwrap_or_else(|| {
            let lock = Arc::new(Mutex::new(()));
            locks.insert(key.clone(), Arc::downgrade(&lock));
            lock
        });
        Self { key, inner }
    }
}
impl std::ops::Deref for PathIoLock {
    type Target = Mutex<()>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl Drop for PathIoLock {
    fn drop(&mut self) {
        let mut locks = PATH_LOCKS
            .get_or_init(Default::default)
            .lock()
            .expect("path lock registry");
        // New instances take this same registry lock before upgrading the Weak.
        if Arc::strong_count(&self.inner) == 1 {
            locks.remove(&self.key);
        }
    }
}

/// 基于本地 JSON 文件的默认 `CapabilityDowngradeStore`（临时文件 + `rename` 原子替换）。
/// Default local JSON `CapabilityDowngradeStore` using temp-file + `rename` atomic replacement.
pub struct FileCapabilityDowngradeStore {
    path: PathBuf,
    io_lock: PathIoLock,
    before_rename_hook: Option<BeforeRenameHook>,
    lock_timeout: Duration,
}

impl FileCapabilityDowngradeStore {
    /// 使用指定状态文件路径构造存储实例（推荐路径见 `default_capability_downgrades_path`）。
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self {
            io_lock: PathIoLock::new(&path),
            path,
            before_rename_hook: None,
            lock_timeout: DEFAULT_CAPABILITY_STORE_LOCK_TIMEOUT,
        }
    }

    /// 注入 `rename` 前故障钩子（用于验证半途失败不破坏旧文件）/ Attach pre-rename fault hook.
    pub fn with_before_rename_hook(mut self, hook: BeforeRenameHook) -> Self {
        self.before_rename_hook = Some(hook);
        self
    }

    /// 设置跨进程文件锁等待上限 / Configure bounded deadline for acquiring the cross-process lock.
    pub fn with_lock_timeout(mut self, timeout: Duration) -> Self {
        self.lock_timeout = timeout;
        self
    }

    /// 返回绑定的文件路径 / Return the target JSON file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 返回同目录旁路锁文件路径 / Return the sidecar lock file path.
    pub fn lock_path(&self) -> PathBuf {
        self.lock_file_path()
    }

    /// 直接读取磁盘原始条目（用于测试验证过期/旧版本条目在下次写入时已被物理清除）。
    pub fn read_raw_entries(&self) -> std::io::Result<Vec<DowngradeRecord>> {
        let _guard = self.io_lock.lock().expect("store io_lock");
        let _file_lock = self.acquire_process_lock()?;
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = self.read_to_string_with_retry()?;
        let parsed: CapabilityDowngradeFile = serde_json::from_str(&raw)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        Ok(parsed.entries)
    }

    fn lock_file_path(&self) -> PathBuf {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let stem = self
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("capability_downgrades");
        parent.join(format!(".{stem}.lock"))
    }

    /// 以带截止时间的 `try_lock` 轮询获取跨进程独占文件锁，超时返回 `TimedOut` 而非无限阻塞。
    /// Acquire OS-level cross-process lock via bounded `try_lock` retries, returning `TimedOut` on expiry.
    fn acquire_process_lock(&self) -> std::io::Result<File> {
        let lock_path = self.lock_file_path();
        if let Some(parent) = lock_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        let deadline = Instant::now() + self.lock_timeout;
        loop {
            match lock_file.try_lock() {
                Ok(()) => return Ok(lock_file),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!(
                                "timed out after {:?} waiting for lock file {}",
                                self.lock_timeout,
                                lock_path.display()
                            ),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(std::fs::TryLockError::Error(err)) => return Err(err),
            }
        }
    }

    fn read_to_string_with_retry(&self) -> std::io::Result<String> {
        let mut last_err = None;
        for attempt in 0..5 {
            match fs::read_to_string(&self.path) {
                Ok(content) => return Ok(content),
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied && attempt < 4 => {
                    last_err = Some(err);
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| std::io::Error::other("read retry exhausted")))
    }

    /// 写路径严格读取：若文件已存在但最终读取或解析失败，直接返回错误以中止写回，严禁把读失败当空集合覆盖旧文件。
    /// Strict read used on write paths: returns `Err` on read/parse failure so existing entries are never wiped.
    fn read_existing_strict_locked(&self) -> std::io::Result<Vec<DowngradeRecord>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = self.read_to_string_with_retry()?;
        let parsed: CapabilityDowngradeFile = serde_json::from_str(&raw)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if parsed.schema_version != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "unsupported capability downgrade schema_version={}",
                    parsed.schema_version
                ),
            ));
        }
        Ok(parsed.entries)
    }

    fn read_existing_or_empty_locked(
        &self,
    ) -> (Vec<DowngradeRecord>, Option<EphemeralNotification>) {
        if !self.path.exists() {
            return (Vec::new(), None);
        }
        match self.read_to_string_with_retry() {
            Ok(raw) => match serde_json::from_str::<CapabilityDowngradeFile>(&raw) {
                Ok(parsed) if parsed.schema_version == 1 => (parsed.entries, None),
                Ok(parsed) => (
                    Vec::new(),
                    Some(EphemeralNotification::ServerWarning {
                        code: CAPABILITY_DOWNGRADE_FILE_CORRUPTED_WARNING_CODE.to_string(),
                        message: format!(
                            "能力降级状态文件 {} schema_version={} 不受支持，已按无降级处理",
                            self.path.display(),
                            parsed.schema_version
                        ),
                    }),
                ),
                Err(err) => (
                    Vec::new(),
                    Some(EphemeralNotification::ServerWarning {
                        code: CAPABILITY_DOWNGRADE_FILE_CORRUPTED_WARNING_CODE.to_string(),
                        message: format!(
                            "能力降级状态文件 {} 已损坏（{}），已按无降级处理",
                            self.path.display(),
                            err
                        ),
                    }),
                ),
            },
            Err(err) => (
                Vec::new(),
                Some(EphemeralNotification::ServerWarning {
                    code: CAPABILITY_DOWNGRADE_FILE_CORRUPTED_WARNING_CODE.to_string(),
                    message: format!(
                        "读取能力降级状态文件 {} 失败（{}），已按无降级处理",
                        self.path.display(),
                        err
                    ),
                }),
            ),
        }
    }

    fn write_atomic_locked(&self, data: &CapabilityDowngradeFile) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let bytes = serde_json::to_vec_pretty(data)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = self
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("capability_downgrades.json");
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

        {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            if let Err(err) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
                drop(file);
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
        }

        if let Some(hook) = &self.before_rename_hook {
            if let Err(err) = hook(&tmp_path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
        }

        let mut rename_err = None;
        for attempt in 0..5 {
            match fs::rename(&tmp_path, &self.path) {
                Ok(()) => {
                    rename_err = None;
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied && attempt < 4 => {
                    rename_err = Some(err);
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => {
                    rename_err = Some(err);
                    break;
                }
            }
        }
        if let Some(err) = rename_err {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        Ok(())
    }
}

impl CapabilityDowngradeStore for FileCapabilityDowngradeStore {
    fn load(&self, current_table_version: &str, now_ms: i64) -> CapabilityDowngradeLoadResult {
        let _guard = self.io_lock.lock().expect("store io_lock");
        let _file_lock = match self.acquire_process_lock() {
            Ok(f) => Some(f),
            Err(err) => {
                return CapabilityDowngradeLoadResult {
                    entries: Vec::new(),
                    warnings: vec![EphemeralNotification::ServerWarning {
                        code: CAPABILITY_DOWNGRADE_FILE_CORRUPTED_WARNING_CODE.to_string(),
                        message: format!("获取降级存储文件锁失败（{err}），已按无降级处理"),
                    }],
                };
            }
        };
        let (raw_entries, warning) = self.read_existing_or_empty_locked();
        let valid_entries = raw_entries
            .into_iter()
            .filter(|rec| rec.is_valid_for(current_table_version, now_ms))
            .collect();
        CapabilityDowngradeLoadResult {
            entries: valid_entries,
            warnings: warning.into_iter().collect(),
        }
    }

    fn upsert(
        &self,
        record: DowngradeRecord,
        current_table_version: &str,
        now_ms: i64,
    ) -> std::io::Result<()> {
        let _guard = self.io_lock.lock().expect("store io_lock");
        let _file_lock = self.acquire_process_lock()?;
        let existing = self.read_existing_strict_locked()?;
        let target_key = record.key();
        let mut next_entries: Vec<DowngradeRecord> = existing
            .into_iter()
            .filter(|rec| {
                rec.is_valid_for(current_table_version, now_ms) && rec.key() != target_key
            })
            .collect();
        next_entries.push(record);

        self.write_atomic_locked(&CapabilityDowngradeFile {
            schema_version: 1,
            entries: next_entries,
        })
    }

    fn clear_channel(
        &self,
        provider_id: &ProviderId,
        model_id: &str,
        current_table_version: &str,
        now_ms: i64,
    ) -> std::io::Result<()> {
        let _guard = self.io_lock.lock().expect("store io_lock");
        let _file_lock = self.acquire_process_lock()?;
        if !self.path.exists() {
            return Ok(());
        }
        let existing = self.read_existing_strict_locked()?;
        let next_entries: Vec<DowngradeRecord> = existing
            .into_iter()
            .filter(|rec| {
                rec.is_valid_for(current_table_version, now_ms)
                    && !(rec.provider_id == *provider_id && rec.model_id == model_id)
            })
            .collect();
        self.write_atomic_locked(&CapabilityDowngradeFile {
            schema_version: 1,
            entries: next_entries,
        })
    }

    fn clear_all(&self) -> std::io::Result<()> {
        let _guard = self.io_lock.lock().expect("store io_lock");
        let _file_lock = self.acquire_process_lock()?;
        if !self.path.exists() {
            return Ok(());
        }
        self.write_atomic_locked(&CapabilityDowngradeFile::default())
    }
}

/// 待核验的同模型原位切思考记录 / Pending post-switch cache read verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSwitchCheck {
    pub key: ModelChannelKey,
    pub expected_cache_read: u64,
    /// 该切换是否为临时越级（`Once`/`Turn`）；`Pinned` 为 `false`，不受回合结束清理影响。
    pub is_temporary: bool,
}

/// 动态降级告警记录（同时携带持久事件 `backend.capability_downgraded` 与瞬时 `server.warning`）。
/// Structured downgrade alert carrying both the persistent event and ephemeral warning notification.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CacheDowngradeEvent {
    pub key: ModelChannelKey,
    pub capability_table_version: String,
    pub expected_cache_read: u64,
    pub actual_cache_read: u64,
    pub drop_percent: u64,
    pub persistent_event: PersistentEvent,
    pub notification: EphemeralNotification,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist_warning: Option<EphemeralNotification>,
}

/// 同步执行的降级写入事务 / Synchronous downgrade write transaction.
#[derive(Clone)]
pub struct PersistDowngradeTask {
    store: Arc<dyn CapabilityDowngradeStore>,
    record: DowngradeRecord,
    capability_table_version: String,
}

impl PersistDowngradeTask {
    /// 同步完成读、合并与原子写回；调用返回后无后台存储操作。
    /// Complete persistence synchronously, with no detached I/O after return.
    pub fn execute(self) -> std::io::Result<()> {
        self.store.upsert(
            self.record.clone(),
            &self.capability_table_version,
            self.record.downgraded_at_ms,
        )
    }

    /// 返回目标 `provider_id` / Return target `provider_id`.
    pub fn provider_id(&self) -> &ProviderId {
        &self.record.provider_id
    }

    /// 返回目标 `model_id` / Return target `model_id`.
    pub fn model_id(&self) -> &str {
        &self.record.model_id
    }

    /// 构造持久化失败时的瞬时告警通知 / Construct warning notification when persistence fails.
    pub fn make_persist_failed_warning(
        provider_id: &ProviderId,
        model_id: &str,
        err: &dyn std::fmt::Display,
    ) -> EphemeralNotification {
        EphemeralNotification::ServerWarning {
            code: CAPABILITY_DOWNGRADE_PERSIST_FAILED_WARNING_CODE.to_string(),
            message: format!(
                "持久化 {}/{} 能力降级记录失败（{}），当前进程内降级仍生效",
                provider_id.0, model_id, err
            ),
        }
    }
}

/// 运行时 `CacheInvalidationGuard` 状态机 / Runtime `CacheInvalidationGuard` state machine.
#[derive(Clone)]
pub struct CacheInvalidationGuard {
    capability_table_version: String,
    clock: Arc<dyn Clock>,
    store: Option<Arc<dyn CapabilityDowngradeStore>>,
    downgraded: BTreeSet<ModelChannelKey>,
    last_cache_read: BTreeMap<ModelChannelKey, u64>,
    pending_check: Option<PendingSwitchCheck>,
    startup_warnings: Vec<EphemeralNotification>,
}

impl std::fmt::Debug for CacheInvalidationGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheInvalidationGuard")
            .field("capability_table_version", &self.capability_table_version)
            .field("has_store", &self.store.is_some())
            .field("downgraded", &self.downgraded)
            .field("pending_check", &self.pending_check)
            .field("startup_warnings", &self.startup_warnings)
            .finish()
    }
}

impl Default for CacheInvalidationGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl CacheInvalidationGuard {
    /// 创建纯内存版缓存失效守卫 / Create an in-memory `CacheInvalidationGuard`.
    pub fn new() -> Self {
        Self {
            capability_table_version: DEFAULT_CAPABILITY_TABLE_VERSION.to_string(),
            clock: Arc::new(SystemClock),
            store: None,
            downgraded: BTreeSet::new(),
            last_cache_read: BTreeMap::new(),
            pending_check: None,
            startup_warnings: Vec::new(),
        }
    }

    /// 从持久化存储加载有效降级条目构造守卫（损坏文件不崩溃，告警保留在 `startup_warnings`）。
    /// Construct a guard loaded from a `CapabilityDowngradeStore`.
    pub fn with_store(
        capability_table_version: impl Into<String>,
        clock: Arc<dyn Clock>,
        store: Arc<dyn CapabilityDowngradeStore>,
    ) -> Self {
        let version = capability_table_version.into();
        let loaded = store.load(&version, clock.now_ms());
        let mut downgraded = BTreeSet::new();
        for rec in loaded.entries {
            downgraded.insert(ModelChannelKey::new(rec.provider_id, rec.model_id));
        }
        Self {
            capability_table_version: version,
            clock,
            store: Some(store),
            downgraded,
            last_cache_read: BTreeMap::new(),
            pending_check: None,
            startup_warnings: loaded.warnings,
        }
    }

    /// 返回当前能力表版本 / Return active capability table version.
    pub fn capability_table_version(&self) -> &str {
        &self.capability_table_version
    }

    /// 返回启动加载时产生的告警（如持久化文件损坏）/ Return startup warnings from store loading.
    pub fn startup_warnings(&self) -> &[EphemeralNotification] {
        &self.startup_warnings
    }

    /// 取出并清空启动加载告警 / Drain startup warnings.
    pub fn take_startup_warnings(&mut self) -> Vec<EphemeralNotification> {
        std::mem::take(&mut self.startup_warnings)
    }

    /// 返回指定「模型 + 通道」的有效 `lossless_thinking_switch` 值。
    pub fn effective_lossless_thinking_switch(
        &self,
        provider_id: &ProviderId,
        model_id: &str,
        declared: bool,
    ) -> bool {
        if !declared {
            return false;
        }
        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        !self.downgraded.contains(&key)
    }

    /// 判断指定「模型 + 通道」是否已被动态降级 / Return `true` if this model+channel was downgraded.
    pub fn is_downgraded(&self, provider_id: &ProviderId, model_id: &str) -> bool {
        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        self.downgraded.contains(&key)
    }

    /// 返回全部已被降级的「模型 + 通道」键列表 / Return all downgraded `(provider_id, model_id)` keys.
    pub fn downgraded_channels(&self) -> Vec<ModelChannelKey> {
        self.downgraded.iter().cloned().collect()
    }

    /// 返回当前挂起的切换后核验状态（如有）/ Return pending verification check.
    pub fn pending_check(&self) -> Option<&PendingSwitchCheck> {
        self.pending_check.as_ref()
    }

    /// 清除挂起的切换核验 / Clear pending switch check.
    pub fn clear_pending(&mut self) {
        self.pending_check = None;
    }

    /// 仅清除由临时越级（`Once`/`Turn`）挂起的核验，保留 `Pinned` 跨回合切思考核验。
    /// Clear only temporary (`Once`/`Turn`) pending checks, preserving `Pinned` cross-turn checks.
    pub fn clear_temporary_pending(&mut self) {
        if self.pending_check.as_ref().is_some_and(|p| p.is_temporary) {
            self.pending_check = None;
        }
    }

    /// 在发生 `Rewind-Squash` 或 `Skeletal Handoff` 等上下文压缩后调用，重置基线并清除挂起核验，
    /// 避免窗口变小造成 `cache_read` 下跌误判。
    /// Reset cached baseline and pending check after context compaction (`Rewind-Squash` / `Skeletal Handoff`).
    pub fn on_context_compacted(&mut self, provider_id: &ProviderId, model_id: &str) {
        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        self.last_cache_read.remove(&key);
        if self.pending_check.as_ref().is_some_and(|p| p.key == key) {
            self.pending_check = None;
        }
    }

    /// 在整个会话发生上下文折叠后重置全部模型基线 / Reset all cache baselines after session compaction.
    pub fn on_all_context_compacted(&mut self) {
        self.last_cache_read.clear();
        self.pending_check = None;
    }

    /// 将在后台阻塞线程加载完成的结果注入守卫（供 `SessionActor` 异步启动使用）。
    /// Hydrate guard with a synchronously loaded store result.
    pub fn apply_loaded_state(
        &mut self,
        capability_table_version: impl Into<String>,
        clock: Arc<dyn Clock>,
        store: Arc<dyn CapabilityDowngradeStore>,
        load_result: CapabilityDowngradeLoadResult,
    ) {
        self.capability_table_version = capability_table_version.into();
        self.clock = clock;
        self.store = Some(store);
        self.downgraded = load_result
            .entries
            .into_iter()
            .map(|r| ModelChannelKey::new(r.provider_id, r.model_id))
            .collect();
        self.startup_warnings = load_result.warnings;
    }

    /// 仅更新内存降级集合并返回同步清理凭据。
    pub fn clear_channel_in_memory(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
    ) -> Option<(Arc<dyn CapabilityDowngradeStore>, String, i64)> {
        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        self.downgraded.remove(&key);
        self.store.as_ref().map(|s| {
            (
                Arc::clone(s),
                self.capability_table_version.clone(),
                self.clock.now_ms(),
            )
        })
    }

    /// 仅清空内存降级集合并返回同步清理句柄。
    pub fn clear_all_in_memory(&mut self) -> Option<Arc<dyn CapabilityDowngradeStore>> {
        self.downgraded.clear();
        self.store.as_ref().map(Arc::clone)
    }

    /// 手动清除指定 `(provider_id, model_id)` 的降级标记并同步更新持久化存储。
    /// Manually clear downgrade state for `(provider_id, model_id)` in memory and store.
    pub fn clear_channel(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
    ) -> std::io::Result<()> {
        if let Some((store, version, now_ms)) = self.clear_channel_in_memory(provider_id, model_id)
        {
            store.clear_channel(provider_id, model_id, &version, now_ms)?;
        }
        Ok(())
    }

    /// 手动清除全部降级标记并同步清空持久化存储。
    /// Manually clear all downgrade entries in memory and store.
    pub fn clear_all(&mut self) -> std::io::Result<()> {
        if let Some(store) = self.clear_all_in_memory() {
            store.clear_all()?;
        }
        Ok(())
    }

    /// 当发生「同模型、仅改思考强度」的原位切换时调用（默认按临时切换 `is_temporary = true` 挂起）。
    pub fn arm_in_place_thinking_switch(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
        declared_lossless: bool,
    ) {
        self.arm_in_place_thinking_switch_with_kind(provider_id, model_id, declared_lossless, true);
    }

    /// 当发生「同模型、仅改思考强度」的原位切换时调用，按 `is_temporary` 区分临时越级与 `Pinned` 跨回合切换。
    pub fn arm_in_place_thinking_switch_with_kind(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
        declared_lossless: bool,
        is_temporary: bool,
    ) {
        if !self.effective_lossless_thinking_switch(provider_id, model_id, declared_lossless) {
            self.pending_check = None;
            return;
        }

        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        let expected_cache_read = self.last_cache_read.get(&key).copied().unwrap_or(0);
        if expected_cache_read == 0 {
            self.pending_check = None;
            return;
        }

        self.pending_check = Some(PendingSwitchCheck {
            key,
            expected_cache_read,
            is_temporary,
        });
    }

    /// 仅执行内存态观测与降级裁决，返回供调用者同步执行的持久化事务。
    /// Observe in-memory usage and return a transaction for synchronous execution.
    pub fn observe_usage_deferred(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
        cache_read_tokens: u64,
    ) -> Option<(CacheDowngradeEvent, Option<PersistDowngradeTask>)> {
        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        self.last_cache_read.insert(key.clone(), cache_read_tokens);

        let pending = self.pending_check.take()?;
        if pending.key != key || pending.expected_cache_read == 0 {
            return None;
        }

        let expected = pending.expected_cache_read;
        if (cache_read_tokens as u128) * 2 < (expected as u128) {
            self.downgraded.insert(key.clone());
            let drop_percent =
                (((expected - cache_read_tokens) as u128 * 100) / (expected as u128)) as u64;
            let now_ms = self.clock.now_ms();

            let persist_task = self.store.as_ref().map(|store| PersistDowngradeTask {
                store: Arc::clone(store),
                record: DowngradeRecord {
                    provider_id: key.provider_id.clone(),
                    model_id: key.model_id.clone(),
                    capability_table_version: self.capability_table_version.clone(),
                    capability: CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH.to_string(),
                    downgraded_at_ms: now_ms,
                    expected_cache_read: expected,
                    actual_cache_read: cache_read_tokens,
                },
                capability_table_version: self.capability_table_version.clone(),
            });

            let persistent_event = PersistentEvent::BackendCapabilityDowngraded {
                provider_id: key.provider_id.clone(),
                model_id: key.model_id.clone(),
                capability: CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH.to_string(),
                expected_cache_read: expected,
                actual_cache_read: cache_read_tokens,
                capability_table_version: self.capability_table_version.clone(),
            };

            let message = format!(
                "检测到 {}/{} 同模型切换思考后 cache_read 由 {} 跌至 {}（下跌 {}% > {}%），已将 lossless_thinking_switch 动态降级为 false",
                key.provider_id.0,
                key.model_id,
                expected,
                cache_read_tokens,
                drop_percent,
                CACHE_DROP_THRESHOLD_PERCENT
            );
            let notification = EphemeralNotification::ServerWarning {
                code: CACHE_INVALIDATION_WARNING_CODE.to_string(),
                message,
            };

            Some((
                CacheDowngradeEvent {
                    key,
                    capability_table_version: self.capability_table_version.clone(),
                    expected_cache_read: expected,
                    actual_cache_read: cache_read_tokens,
                    drop_percent,
                    persistent_event,
                    notification,
                    persist_warning: None,
                },
                persist_task,
            ))
        } else {
            None
        }
    }

    /// 观测某一步模型返回的 `cache_read_tokens`，更新基线并在命中 >50% 暴跌时降级、同步写持久化存储并发出双通道事件。
    pub fn observe_usage(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
        cache_read_tokens: u64,
    ) -> Option<CacheDowngradeEvent> {
        let (mut event, persist_task) =
            self.observe_usage_deferred(provider_id, model_id, cache_read_tokens)?;
        if let Some(task) = persist_task {
            let pid = task.record.provider_id.clone();
            let mid = task.record.model_id.clone();
            if let Err(err) = task.execute() {
                event.persist_warning = Some(PersistDowngradeTask::make_persist_failed_warning(
                    &pid, &mid, &err,
                ));
            }
        }
        Some(event)
    }
}

#[cfg(test)]
mod path_lock_tests {
    use super::*;
    use crate::{
        FakeBackend, FakeToolRunner, SessionActorConfig, SessionActorHandle, TierRouterConfig,
    };
    use harness_types::{
        HarnessFeatures, RequestCapabilities, SessionId, ThinkingLevel, Tier, TierBindingInfo,
        TierBindingTarget,
    };

    fn actor(path: &Path) -> SessionActorHandle {
        let session_id = SessionId("path-lock-cycle".into());
        let config = TierRouterConfig {
            session_id: session_id.clone(),
            baseline_tier: Tier::Low,
            tier_bindings: vec![TierBindingInfo {
                tier: Tier::Low,
                primary: TierBindingTarget {
                    provider_id: ProviderId("test".into()),
                    model_id: "model".into(),
                    default_thinking: ThinkingLevel::Off,
                },
                fallback: None,
            }],
            enabled_pool: Vec::new(),
        };
        SessionActorHandle::spawn(
            SessionActorConfig::new(session_id, HarnessFeatures::default(), config)
                .with_downgrade_store(
                    Arc::new(FileCapabilityDowngradeStore::new(path)),
                    "v1",
                    Arc::new(ManualClock::new(0)),
                ),
            Arc::new(FakeBackend::new(RequestCapabilities::default())),
            Arc::new(FakeToolRunner::new()),
        )
        .expect("spawn")
    }

    #[tokio::test]
    async fn alternating_same_path_actors_reuse_one_lock_and_registry_returns_to_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.json");
        let key = path_lock_key(&path);
        let mut a = actor(&path);
        for _ in 0..32 {
            let b = actor(&path);
            b.snapshot().await.expect("b initializes while a lives");
            a.clear_all_capability_downgrades().await.expect("a write");
            b.clear_all_capability_downgrades().await.expect("b write");
            a.shutdown().await.expect("close a");
            drop(a);
            let c = actor(&path);
            c.snapshot().await.expect("c initializes while b lives");
            b.shutdown().await.expect("close b");
            drop(b);
            let locks = PATH_LOCKS.get().expect("registry").lock().expect("locks");
            let entry = locks.get(&key).expect("one active path entry");
            assert_eq!(
                entry.strong_count(),
                1,
                "only the surviving store owns this lock"
            );
            drop(locks);
            a = c;
        }
        a.shutdown().await.expect("final close");
        drop(a);
        assert!(
            !PATH_LOCKS
                .get()
                .expect("registry")
                .lock()
                .expect("locks")
                .contains_key(&key),
            "no per-path entry remains after all actors exit"
        );
    }

    #[test]
    fn same_path_instances_share_lock_but_other_paths_are_independent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.json");
        let a = FileCapabilityDowngradeStore::new(&path);
        let b = FileCapabilityDowngradeStore::new(dir.path().join(".").join("state.json"));
        let other = FileCapabilityDowngradeStore::new(dir.path().join("other.json"));
        assert!(Arc::ptr_eq(&a.io_lock.inner, &b.io_lock.inner));
        assert!(!Arc::ptr_eq(&a.io_lock.inner, &other.io_lock.inner));
        let _guard = a.io_lock.lock().expect("a lock");
        assert!(b.io_lock.try_lock().is_err());
        assert!(other.io_lock.try_lock().is_ok());
    }
}
