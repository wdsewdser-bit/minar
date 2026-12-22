//! 按触发顺序验证探针生命周期 / Probe lifecycle regressions in trigger order.
use harness_providers::agy_bridge::{
    parse_agy_usage_json, run_usage_command, AgyBridge, AgyBridgeConfig, AgyCommandRunner,
    SpawnedAgyTurn,
};
use harness_types::ProviderError;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;
struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        // 并行测试可能取到同一时刻，先结束的会删掉别人的目录 / Parallel tests can read the same clock value; the first to finish would delete the others' directory.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "agy-usage-review-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Hanging {
    script: PathBuf,
    marker: PathBuf,
    calls: AtomicUsize,
}
impl AgyCommandRunner for Hanging {
    fn version(&self, _: &Path) -> Result<String, ProviderError> {
        Ok("fake".into())
    }
    fn usage(&self, _: &Path) -> Result<String, ProviderError> {
        unreachable!()
    }
    fn usage_controlled(
        &self,
        _: &Path,
        cancel: &CancellationToken,
        timeout: Duration,
    ) -> Result<String, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        run_usage_command(
            || {
                let mut c = harness_process::command("node");
                c.arg(&self.script).arg(&self.marker);
                c
            },
            cancel,
            timeout,
        )
    }
    fn mcp_add(&self, _: &Path, _: &str) -> Result<(), ProviderError> {
        Ok(())
    }
    fn spawn_turn(
        &self,
        _: &Path,
        _: &[String],
        _: &Path,
        _: &str,
        _: &[(String, String)],
    ) -> Result<SpawnedAgyTurn, ProviderError> {
        unreachable!()
    }
}
async fn started(marker: &Path) -> Vec<u32> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(s) = std::fs::read_to_string(marker) {
                if let Ok(pids) = serde_json::from_str(&s) {
                    return pids;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}
async fn assert_reaped(pids: &[u32]) {
    // Job 计数和 PID 查询的退出通知可相差几个调度片；有界等待内核信号 / Job accounting and PID exit notification can differ by a scheduling slice.
    tokio::time::timeout(Duration::from_secs(3), async {
        while pids.iter().any(|pid| harness_tools::is_process_alive(*pid)) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("usage child survived cleanup");
    assert!(pids
        .iter()
        .all(|pid| !harness_tools::is_process_alive(*pid)));
}

async fn lifecycle(shutdown: bool) {
    let dir = Dir::new();
    let script = dir.0.join("fake-agy.mjs");
    let marker = dir.0.join("pids.json");
    // 父子均永不退出，模拟挂死 AGY 和它的子进程 / Both processes hang forever, simulating AGY and its child.
    std::fs::write(&script,"import fs from 'node:fs'; import {spawn} from 'node:child_process'; const c=spawn(process.execPath,['-e','setInterval(()=>{},1000)'],{stdio:'inherit'});fs.writeFileSync(process.argv[2],JSON.stringify([process.pid,c.pid]));setInterval(()=>{},1000);").unwrap();
    let runner = Arc::new(Hanging {
        script,
        marker: marker.clone(),
        calls: AtomicUsize::new(0),
    });
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig {
            usage_timeout: if shutdown {
                Duration::from_secs(60)
            } else {
                Duration::from_secs(2)
            },
            ..Default::default()
        },
        runner.clone(),
    ));
    // 1 查询启动后台探针；2 并发网页/调用共享同一个探针 / Start probe, then concurrent callers share it.
    assert!(bridge.cached_usage().refreshing);
    let pids = started(&marker).await;
    assert!(pids.iter().all(|p| harness_tools::is_process_alive(*p)));
    for _ in 0..20 {
        assert!(bridge.cached_usage().refreshing);
    }
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
    let waiting = {
        let bridge = bridge.clone();
        tokio::spawn(async move { bridge.query_usage().await })
    };
    waiting.abort();
    let _ = waiting.await;
    // 3 超时或 shutdown；4 完成返回前，父子已经终止且 Child 已 wait / Deadline or shutdown; all children reaped before completion.
    if shutdown {
        tokio::time::timeout(
            Duration::from_secs(10),
            bridge.shutdown(Duration::from_secs(1)),
        )
        .await
        .unwrap();
    }
    let result = tokio::time::timeout(Duration::from_secs(10), bridge.query_usage())
        .await
        .unwrap();
    assert!(result.is_err());
    assert!(bridge.cached_usage().error.is_some(),"quota error must be available to explain missing values");
    assert_reaped(&pids).await;
    for _ in 0..20 {
        assert!(!bridge.cached_usage().refreshing);
    }
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
    bridge.shutdown(Duration::from_secs(1)).await;
}
#[tokio::test]
async fn hanging_usage_deadline_kills_and_reaps_tree_single_flight() {
    lifecycle(false).await;
}
#[tokio::test]
async fn hanging_usage_shutdown_kills_and_reaps_tree() {
    lifecycle(true).await;
}
#[tokio::test]
async fn orphaned_child_cannot_outlive_usage_completion() {
    let dir = Dir::new();
    let script = dir.0.join("fake-agy.mjs");
    let marker = dir.0.join("child.json");
    std::fs::write(&script,"import fs from 'node:fs';import {spawn} from 'node:child_process';const c=spawn(process.execPath,['-e','setInterval(()=>{},1000)'],{stdio:'inherit'});fs.writeFileSync(process.argv[2],JSON.stringify([c.pid]));process.exit(0);").unwrap();
    let path = script.clone();
    let output = marker.clone();
    let worker = tokio::task::spawn_blocking(move || {
        run_usage_command(
            || {
                let mut c = harness_process::command("node");
                c.arg(&path).arg(&output);
                c
            },
            &CancellationToken::new(),
            Duration::from_secs(2),
        )
    });
    let child = started(&marker).await;
    let result = tokio::time::timeout(Duration::from_secs(10), worker)
        .await
        .unwrap()
        .unwrap();
    if let Ok(raw) = result {
        assert!(parse_agy_usage_json(&raw).is_err());
    }
    assert_reaped(&child).await;
}

/// 没登录的 AGY，每次被叫起来都想打开浏览器 / A signed-out AGY that tries to open a browser whenever it is started.
#[cfg(windows)]
#[tokio::test]
async fn a_signed_out_agy_says_so_and_cannot_open_a_browser() {
    let dir = Dir::new();
    let agy = dir.0.join("agy.cmd");
    // 另起一个进程写标记，代表打开浏览器 / A second process writes the mark; it stands for the browser.
    std::fs::write(&agy, "@echo off\r\necho %*>>\"%~dp0calls\"\r\ncmd /c echo opened^>\"%~dp0browser\"\r\necho Error: Please sign in to view account usage.>&2\r\nexit /b 1\r\n").unwrap();
    let bridge = AgyBridge::new(AgyBridgeConfig {
        agy_bin: Some(agy),
        ..Default::default()
    });
    let error = bridge.query_usage().await.unwrap_err();
    assert!(
        !dir.0.join("browser").exists(),
        "the quota probe opened a browser"
    );
    assert!(
        matches!(error, ProviderError::AuthRequired { .. }),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.0.join("calls")).unwrap().trim(),
        "usage --json"
    );
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[cfg(windows)]
#[tokio::test]
async fn each_account_reports_its_own_quota() {
    let dir = Dir::new();
    // 按登录目录给出不同余量；账号查询必须带隔离令牌存储 / Quota depends on the login directory; an account query needs isolated token storage.
    // 纯批处理：查额度时不许再起别的进程 / Plain batch: a quota probe may not start another process.
    let fake = r#"@echo off
set "login="
set "left=0.1"
set "name=default"
for /f "tokens=1,* delims==" %%a in ("%~1") do if "%%a"=="--gemini_dir" set "login=%%b"
if defined login if not "%AGY_CLI_FORCE_FILE_TOKEN_STORAGE%"=="1" exit /b 3
if not defined login if defined AGY_CLI_FORCE_FILE_TOKEN_STORAGE exit /b 3
if defined login set /p left=<"%login%\left"
if defined login for %%d in ("%login%") do set "name=%%~nxd"
<nul set /p "=%name% ">>"%~dp0calls"
echo {"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":%left%}]}]}}}
"#;
    let agy = dir.0.join("agy.cmd");
    std::fs::write(&agy, fake.replace('\n', "\r\n")).unwrap();
    let account = |name: &str, left: &str| {
        let login = dir.0.join(name);
        std::fs::create_dir_all(&login).unwrap();
        std::fs::write(login.join("left"), left).unwrap();
        login
    };
    let (a, b) = (account("acc-a", "0.8"), account("acc-b", "0.5"));
    let bridge = AgyBridge::new(AgyBridgeConfig {
        agy_bin: Some(agy),
        ..Default::default()
    });
    let mut left = Vec::new();
    for login in [None, Some(a.as_path()), Some(b.as_path())] {
        let queried = bridge.query_usage_for(login).await.unwrap();
        let cached = bridge.cached_usage_for(login);
        assert!(!cached.stale && cached.snapshot.as_ref() == Some(&queried));
        left.push(queried.gemini.five_hour.unwrap().remaining_fraction);
    }
    assert_eq!(left, [0.1, 0.8, 0.5]);
    bridge.query_usage().await.unwrap();
    // 每个登录只启动一次进程；关停后账号探针也不再启动 / One process per login; after shutdown no account probe starts either.
    assert_eq!(
        std::fs::read_to_string(dir.0.join("calls")).unwrap(),
        "default acc-a acc-b "
    );
    bridge.shutdown(Duration::from_secs(1)).await;
    let late = bridge.query_usage_for(Some(&account("acc-c", "1"))).await;
    assert!(matches!(late, Err(ProviderError::Cancelled)), "{late:?}");
}

#[tokio::test]
async fn cache_returns_immediately_preserves_snapshot_and_cools_down_failures() {
    struct Sequence(AtomicUsize);
    impl AgyCommandRunner for Sequence {
        fn version(&self, _: &Path) -> Result<String, ProviderError> {
            Ok("fake".into())
        }
        fn usage(&self, _: &Path) -> Result<String, ProviderError> {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            if n > 0 {
                return Err(ProviderError::Cancelled);
            }
            Ok(serde_json::json!({"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0.75}]}]}}}).to_string())
        }
        fn mcp_add(&self, _: &Path, _: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        fn spawn_turn(
            &self,
            _: &Path,
            _: &[String],
            _: &Path,
            _: &str,
            _: &[(String, String)],
        ) -> Result<SpawnedAgyTurn, ProviderError> {
            unreachable!()
        }
    }
    let runner = Arc::new(Sequence(AtomicUsize::new(0)));
    let bridge = AgyBridge::with_runner(
        AgyBridgeConfig {
            usage_cache_ttl: Duration::from_millis(100),
            ..Default::default()
        },
        runner.clone(),
    );
    // 1 未查询为空且立即返回；2 完成后缓存真实值 / Empty immediate snapshot, then successful cache.
    let first = bridge.cached_usage();
    assert!(first.stale);
    bridge.query_usage().await.unwrap();
    let good = bridge.cached_usage();
    assert!(!good.stale);
    assert!(!good.refreshing);
    assert!(good.observed_at_ms.is_some());
    assert_eq!(
        good.snapshot
            .as_ref()
            .unwrap()
            .gemini
            .five_hour
            .as_ref()
            .unwrap()
            .remaining_fraction,
        0.75
    );
    for _ in 0..20 {
        bridge.cached_usage();
    }
    assert_eq!(runner.0.load(Ordering::SeqCst), 1);
    // 3 过期触发刷新失败；4 保留旧值并标 stale，不连续拉起失败探针 / Expired refresh fails; preserve old value, mark stale and cool down.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(bridge.query_usage().await.is_err());
    let stale = bridge.cached_usage();
    assert!(stale.stale);
    assert!(!stale.refreshing);
    assert_eq!(stale.observed_at_ms, good.observed_at_ms);
    assert_eq!(stale.snapshot, good.snapshot);
    for _ in 0..20 {
        bridge.cached_usage();
    }
    assert_eq!(runner.0.load(Ordering::SeqCst), 2);
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test(start_paused = true)]
async fn polling_keeps_a_sample_for_minutes_and_a_refresh_does_not_wait() {
    #[derive(Default)]
    struct Counting {
        probes: AtomicUsize,
        error: std::sync::Mutex<Option<ProviderError>>,
    }
    impl AgyCommandRunner for Counting {
        fn version(&self, _: &Path) -> Result<String, ProviderError> {
            Ok("fake".into())
        }
        fn usage(&self, _: &Path) -> Result<String, ProviderError> {
            self.probes.fetch_add(1, Ordering::SeqCst);
            if let Some(error) = self.error.lock().unwrap().clone() {
                return Err(error);
            }
            Ok(serde_json::json!({"command":{"name":"usage","data":{"groups":[]}}}).to_string())
        }
        fn mcp_add(&self, _: &Path, _: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        fn spawn_turn(
            &self,
            _: &Path,
            _: &[String],
            _: &Path,
            _: &str,
            _: &[(String, String)],
        ) -> Result<SpawnedAgyTurn, ProviderError> {
            unreachable!()
        }
    }
    let runner = Arc::new(Counting::default());
    let bridge = AgyBridge::with_runner(AgyBridgeConfig::default(), runner.clone());
    let probes = || runner.probes.load(Ordering::SeqCst);
    // 1 额度自动化每 5 秒读一次缓存，持续一小时；每次探测都是一个约 200 MB 的进程 / Quota automation reads the cache every 5 seconds for an hour; each probe is a process of about 200 MB.
    for _ in 0..720 {
        if bridge.cached_usage().refreshing {
            bridge.query_usage().await.unwrap();
        }
        tokio::time::advance(Duration::from_secs(5)).await;
    }
    assert_eq!(probes(), 20);
    // 2 手动刷新不等缓存到期；3 主动查询（解释限流）只认半分钟内的样本 / A manual refresh ignores the cache; an explicit query (explaining a rate limit) wants a sample from the last half minute.
    assert!(bridge.refresh_usage_for(None).refreshing);
    bridge.query_usage().await.unwrap();
    assert_eq!(probes(), 21);
    tokio::time::advance(Duration::from_secs(30)).await;
    assert!(!bridge.cached_usage().refreshing);
    bridge.query_usage().await.unwrap();
    assert_eq!(probes(), 22);
    // 4 失败半分钟后就重试，不等几分钟 / A failure is retried after half a minute, not after minutes.
    *runner.error.lock().unwrap() = Some(ProviderError::Cancelled);
    bridge.refresh_usage_for(None);
    assert!(bridge.query_usage().await.is_err());
    tokio::time::advance(Duration::from_secs(29)).await;
    assert!(!bridge.cached_usage().refreshing);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(bridge.cached_usage().refreshing);
    // 5 没登录不会自己变，等缓存到期再查 / Being signed out does not change by itself: wait for the cache to expire.
    let message = "Please sign in".to_owned();
    *runner.error.lock().unwrap() = Some(ProviderError::AuthRequired { message });
    let _ = bridge.query_usage().await;
    bridge.refresh_usage_for(None);
    assert!(bridge.query_usage().await.is_err());
    tokio::time::advance(Duration::from_secs(179)).await;
    assert!(!bridge.cached_usage().refreshing);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(bridge.cached_usage().refreshing);
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[test]
fn invalid_remaining_fraction_is_unknown_not_exhausted() {
    use serde_json::{json, Value};
    // 1 结构有效；2 某个桶字段漂移；3 另一个桶仍可读 / Valid envelope, one malformed bucket, other bucket remains readable.
    for invalid in [
        None,
        Some(Value::Null),
        Some(json!("0.5")),
        Some(json!(false)),
        Some(json!(-0.1)),
        Some(json!(1.1)),
    ] {
        let mut b = json!({"id":"gemini-5h","name":"Five Hour","window":"5h"});
        if let Some(v) = invalid {
            b["remaining_fraction"] = v;
        }
        let raw = json!({"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[b,{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.5}]},{"name":"Argon Models","buckets":[{"id":"argon-weekly","window":"weekly","remaining_fraction":0.5}]}]}}});
        let snapshot = parse_agy_usage_json(&raw.to_string()).unwrap();
        assert!(snapshot.gemini.five_hour.is_none());
        assert!(snapshot.gemini.weekly.is_none());
        assert!(!snapshot.gemini.is_exhausted());
        assert_eq!(snapshot.argon.weekly.unwrap().remaining_fraction, 0.5);
    }
    let zero = json!({"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0}]}]}}});
    assert!(parse_agy_usage_json(&zero.to_string())
        .unwrap()
        .gemini
        .is_exhausted());
}
