use super::*;
use crate::free_port::free_port;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicUsize;
use tokio::time::sleep;

const FAKE_MODE: &str = "HARNESS_TEST_GATEWAY_MODE";
const FAKE_PORT: &str = "HARNESS_TEST_GATEWAY_PORT";

// The test executable itself acts as the fake sidecar, so the Rust tests need
// neither Node nor Go, AGY, a certificate, or an existing server.
#[test]
fn fake_sidecar_child() {
    let Ok(mode) = std::env::var(FAKE_MODE) else {
        return;
    };
    if mode == "fail" {
        for i in 1..=10 {
            eprintln!("startup log {i}");
        }
        eprintln!("missing fake forwarder executable");
        std::process::exit(17);
    }
    std::thread::spawn(|| {
        let mut buffer = [0; 1];
        let _ = io::stdin().read(&mut buffer);
        std::process::exit(0);
    });
    if mode == "hang" {
        eprintln!("fake is not going to listen");
        loop {
            std::thread::park();
        }
    }
    let port: u16 = std::env::var(FAKE_PORT).unwrap().parse().unwrap();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let mut request = [0; 4096];
        if !matches!(stream.read(&mut request), Ok(1..)) {
            continue;
        }
        let body = if mode == "legacy" {
            r#"{"ok":true}"#.to_owned()
        } else {
            format!(r#"{{"ok":true,"pid":{}}}"#, std::process::id())
        };
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    }
}

fn fake(port: u16, mode: &str) -> ManagedChild {
    let mut command = harness_process::command(std::env::current_exe().unwrap());
    command
        .args(["--exact", "agy_gateway_sidecar::tests::fake_sidecar_child", "--nocapture"])
        .env(FAKE_MODE, mode)
        .env(FAKE_PORT, port.to_string());
    ManagedChild::spawn(&mut command).unwrap()
}

fn manager(mode: &'static str, startup_timeout: Duration) -> (AgyGatewaySidecar, Arc<AtomicUsize>) {
    let starts = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&starts);
    let manager = AgyGatewaySidecar::new(
        Box::new(move |port| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(fake(port, mode))
        }),
        startup_timeout,
    );
    (manager, starts)
}

fn url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

const TEST_WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn starts_on_first_request_and_stops_owned_child() {
    let (manager, starts) = manager("ready", TEST_WAIT);
    let port = free_port();
    assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
    manager.ensure_ready(&url(port), &CancellationToken::new()).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    manager.shutdown(TEST_WAIT).await;
    assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
}

#[tokio::test]
async fn reuses_external_gateway_without_stopping_it() {
    let (manager, starts) = manager("ready", TEST_WAIT);
    let port = free_port();
    let mut external = fake(port, "legacy");
    timeout(TEST_WAIT, async {
        while !manager.health.ready(port, None).await {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    manager.ensure_ready(&url(port), &CancellationToken::new()).await.unwrap();
    manager.shutdown(TEST_WAIT).await;
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert!(manager.health.ready(port, None).await);
    external.stop(TEST_WAIT).await;
}

#[tokio::test]
async fn concurrent_requests_share_one_launch() {
    let (manager, starts) = manager("ready", TEST_WAIT);
    let addr = url(free_port());
    let cancel = CancellationToken::new();
    let (a, b, c) = tokio::join!(
        manager.ensure_ready(&addr, &cancel),
        manager.ensure_ready(&addr, &cancel),
        manager.ensure_ready(&addr, &cancel)
    );
    a.unwrap();
    b.unwrap();
    c.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    manager.shutdown(TEST_WAIT).await;
}

#[tokio::test]
async fn concurrent_failures_share_one_launch_but_a_later_request_retries() {
    let (manager, starts) = manager("fail", TEST_WAIT);
    let addr = url(free_port());
    let cancel = CancellationToken::new();
    let (a, b) = tokio::join!(manager.ensure_ready(&addr, &cancel), manager.ensure_ready(&addr, &cancel));
    assert_eq!(a.unwrap_err(), b.unwrap_err());
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(manager.ensure_ready(&addr, &cancel).await.is_err());
    assert_eq!(starts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn early_exit_reports_reason_and_bounded_output_tail() {
    let (manager, _) = manager("fail", TEST_WAIT);
    let err = manager.ensure_ready(&url(free_port()), &CancellationToken::new()).await.unwrap_err().to_string();
    assert!(err.contains("exited before readiness") && err.contains("17"), "{err}");
    assert!(err.contains("missing fake forwarder executable") && err.contains("startup log 10"), "{err}");
    assert!(!err.contains("startup log 2"), "{err}");
}

#[tokio::test]
async fn timeout_reports_reason_and_output() {
    let (manager, _) = manager("hang", Duration::from_secs(1));
    let err = manager.ensure_ready(&url(free_port()), &CancellationToken::new()).await.unwrap_err().to_string();
    assert!(err.contains("timed out") && err.contains("fake is not going to listen"), "{err}");
}

#[tokio::test]
async fn occupied_port_is_not_replaced() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let (manager, starts) = manager("ready", TEST_WAIT);
    let err = manager
        .ensure_ready(&url(listener.local_addr().unwrap().port()), &CancellationToken::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("occupied"), "{err}");
    assert_eq!(starts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn healthy_fast_path_does_not_serialize_behind_state_mutex() {
    let (manager, starts) = manager("ready", TEST_WAIT);
    let port = free_port();
    let addr = url(port);
    let cancel = CancellationToken::new();
    manager.ensure_ready(&addr, &cancel).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);

    // Hold the async startup mutex explicitly; a healthy sidecar must STILL answer
    // concurrently without blocking behind `self.state`.
    let _held = manager.state.lock().await;
    timeout(Duration::from_secs(2), manager.ensure_ready(&addr, &cancel))
        .await
        .expect("healthy fast-path must not block on self.state mutex")
        .unwrap();
    drop(_held);
    manager.shutdown(TEST_WAIT).await;
}
