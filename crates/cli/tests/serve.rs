//! 使用临时目录验证真实二进制入口 / Exercise the real binary exclusively with temporary directories.
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Stdio},
    time::{Duration, Instant},
};
const SERVE_START_DEADLINE: Duration = Duration::from_secs(30);
struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[test]
fn serve_binds_loopback_and_uses_supplied_directories() {
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("auth");
    let data = dir.path().join("data");
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = ChildGuard(
        harness_process::command(env!("CARGO_BIN_EXE_harness"))
            .args(["serve", "--no-open", "--port", &port.to_string(), "--auth-dir"])
            .arg(&auth)
            .arg("--data-dir")
            .arg(&data)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // 冷启动在监听前串行做 provider 探测（claude auth status、SDK 模型发现）和 claude-bridge 自检，空闲时约 5 秒，并行跑全量测试时会翻倍。
    // Cold start runs provider probes and the claude-bridge self-check before binding: ~5s idle, roughly double under a parallel full test run.
    let deadline = Instant::now() + SERVE_START_DEADLINE;
    let mut stream = loop {
        if let Ok(s) = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)) {
            break s;
        }
        assert!(Instant::now() < deadline, "serve did not start");
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "serve exited before listening"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    write!(
        stream,
        "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.contains("\"protocol_major\":1"));
    assert!(auth.join("auth.key").is_file());
    assert!(data.join("database.sqlite").is_file());
    drop(child);
}
#[test]
fn saved_lan_without_cli_override_and_no_open_survives_missing_interface() {
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("auth");
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    harness_cli::config::AppConfig::save_lan(&auth.join("config.json"), &["10.255.255.254".parse().unwrap()]).unwrap();
    let log_path = dir.path().join("serve.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut child = ChildGuard(harness_process::command(env!("CARGO_BIN_EXE_harness"))
        .args(["serve", "--no-open", "--port", &port.to_string(), "--auth-dir"])
        .arg(&auth).arg("--data-dir").arg(dir.path().join("data"))
        .stdout(Stdio::null()).stderr(Stdio::from(log)).spawn().unwrap());
    let deadline = Instant::now() + SERVE_START_DEADLINE;
    loop {
        if TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).is_ok() { break; }
        assert!(Instant::now() < deadline);
        assert!(child.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(50));
    }
    // 等待一次实际 LAN 绑定尝试记录，不等待重试间隔 / Wait for the first bind attempt, not the retry interval.
    loop {
        let log = std::fs::read_to_string(&log_path).unwrap();
        if log.contains("LAN pending") { break; }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(25));
    }
    let log = std::fs::read_to_string(log_path).unwrap();
    assert!(log.contains("10.255.255.254"));
    assert!(!log.contains("browser launch command"));
    assert!(!log.contains("#local="));
}
#[test]
fn invalid_subcommand_and_zero_port_do_not_create_auth_files() {
    assert!(!harness_process::command(env!("CARGO_BIN_EXE_harness"))
        .arg("unknown")
        .output()
        .unwrap()
        .status
        .success());
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("not-created");
    assert!(!harness_process::command(env!("CARGO_BIN_EXE_harness"))
        .args(["serve", "--port", "0", "--auth-dir"])
        .arg(&auth)
        .output()
        .unwrap()
        .status
        .success());
    assert!(!auth.exists());
}
