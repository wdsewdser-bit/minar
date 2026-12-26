use super::*;
use crate::agy_gateway_sidecar::process::{gateway_command, spawn};
use crate::{free_port::free_port, temp_dir::TempDir};
use std::net::TcpStream;
use std::process::Command;
use tokio::time::timeout;

const TEST_WAIT: Duration = Duration::from_secs(5);

#[test]
fn a_port_in_use_is_replaced_by_another_free_one() {
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let taken = [taken.local_addr().unwrap().port(), DEFAULT_PROXY_PORT, DEFAULT_UPSTREAM_PORT];
    let used = HashSet::from([DEFAULT_PROXY_PORT, DEFAULT_UPSTREAM_PORT]);
    let ports = pick_ports(taken, &used).unwrap();
    assert!(ports.iter().all(|port| !taken.contains(port)), "{ports:?}");
    assert_eq!(HashSet::from(ports).len(), 3);

    // A process that another test starts holds a copy of every socket for a moment, so a free port can look taken.
    let kept = |free| pick_ports(free, &used).unwrap() == free;
    assert!((0..20).any(|_| kept([free_port(), free_port(), free_port()])));
}

/// Real Node gateways for `KeeperAgyGatewayPool`. The command is the production one; only the
/// state dir, the `agy` and forwarder executables and the preferred ports are replaced, so a
/// test never touches ~/.harness or the default 18877/18878 of a gateway in use.
struct RealGateways {
    root: Arc<TempDir>,
    ports: Arc<Mutex<Vec<u16>>>,
}

impl RealGateways {
    fn new() -> Self {
        let root = Arc::new(TempDir::new());
        std::fs::create_dir_all(root.join("state/tls")).unwrap();
        std::fs::create_dir_all(root.join("accounts")).unwrap();
        // Only read at startup; a handshake would need a real pair.
        for name in ["state/tls/leaf.key", "state/tls/leaf.crt"] {
            std::fs::write(root.join(name), "unused by these tests").unwrap();
        }
        let gateways = Self { root, ports: Default::default() };
        gateways.build("agy", "fn main() {}");
        gateways.build(
            "forwarder",
            r#"fn main() {
                let addr = std::env::args().nth(2).unwrap();
                for _ in std::net::TcpListener::bind(addr).unwrap().incoming() {}
            }"#,
        );
        gateways
    }

    fn build(&self, name: &str, source: &str) {
        std::fs::write(self.root.join(name).with_extension("rs"), source).unwrap();
        let mut rustc = harness_process::command("rustc");
        rustc.args(["--edition=2021", &format!("{name}.rs")]).current_dir(&**self.root);
        assert!(rustc.status().unwrap().success());
    }

    /// A release dir: `old` is the gateway of 8c4c4eae as shipped, otherwise the current one.
    fn release(&self, name: &str, old: bool) -> PathBuf {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let from = if old {
            manifest.join("tests/fixtures/agy-gateway-8c4c4eae")
        } else {
            manifest.join("../../sidecars/agy-gateway")
        };
        let to = self.root.join(name);
        std::fs::create_dir_all(&to).unwrap();
        for file in ["server.mjs", "protocol.mjs"] {
            std::fs::copy(from.join(file), to.join(file)).unwrap();
        }
        to
    }

    /// `tweak` sees the finished production command and the forwarder port it was given.
    fn pool(&self, tweak: impl Fn(&mut Command, u16) + Send + Sync + 'static) -> Arc<KeeperAgyGatewayPool> {
        let root = Arc::clone(&self.root);
        let ports = Arc::clone(&self.ports);
        let program = |root: &Path, name: &str| root.join(name).with_extension(std::env::consts::EXE_EXTENSION);
        Arc::new(KeeperAgyGatewayPool {
            launcher: Box::new(move |dir, port, proxy, upstream| {
                let mut command = gateway_command(dir, port, Some((proxy, upstream)))?;
                command
                    .env("AGY_GW_STATE", root.join("state"))
                    .env("AGY_GW_ACCOUNTS_ROOT", root.join("accounts"))
                    .env("AGY_GW_BIN", program(&root, "agy"))
                    .env("AGY_GW_FORWARD_EXE", program(&root, "forwarder"));
                tweak(&mut command, upstream);
                ports.lock().unwrap().push(upstream);
                spawn(&mut command)
            }),
            internal_ports: (free_port(), free_port()),
            ..KeeperAgyGatewayPool::new()
        })
    }

    fn forwarder_ports(&self) -> Vec<u16> {
        self.ports.lock().unwrap().clone()
    }
}

fn listening(port: u16) -> bool {
    TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok()
}

#[tokio::test]
async fn old_and_new_gateways_run_side_by_side_across_a_hot_deploy() {
    let fixture = RealGateways::new();
    let (old, new) = (fixture.release("old", true), fixture.release("new", false));
    let pool = fixture.pool(|_, _| {});
    let preferred = free_port();

    // A stream still running on the old release keeps its gateway while the new one starts.
    let first = pool.ensure_gateway(old.clone(), Some(preferred)).await.unwrap();
    pool.acquire_gen(&first.gen_id);
    let second = pool.ensure_gateway(new, Some(preferred)).await.unwrap();
    pool.acquire_gen(&second.gen_id);
    // Rolling back runs the old entry point next to both.
    let third = pool.ensure_gateway(old, Some(preferred)).await.unwrap();

    for gateway in [&first, &second, &third] {
        assert!(pool.health.ready(gateway.port, None).await, "{gateway:?}");
    }
    let forwarders = fixture.forwarder_ports();
    assert_eq!(forwarders.len(), 3, "no launch needed a second attempt");
    assert!(forwarders.iter().all(|port| listening(*port)));

    pool.release_gen(&first.gen_id);
    timeout(TEST_WAIT, async {
        while listening(first.port) {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the drained old gateway stops with its last stream");
    assert!(pool.health.ready(second.port, None).await);
    assert!(pool.health.ready(third.port, None).await);
    pool.shutdown(TEST_WAIT).await;
}

/// Signed out, agy opens a browser by itself through the rundll32 on PATH; in a turn the first
/// one it finds must be empty. This agy only asks `where`, it never runs it.
#[cfg(windows)]
#[tokio::test]
async fn a_turn_gives_agy_no_way_to_open_a_browser() {
    let fixture = RealGateways::new();
    fixture.build(
        "agy",
        r#"fn main() {
            let found = std::process::Command::new("where").arg("rundll32").output().unwrap();
            let exe = std::env::current_exe().unwrap();
            std::fs::write(exe.with_file_name("found"), found.stdout).unwrap();
        }"#,
    );
    let pool = fixture.pool(|_, _| {});
    let gateway = pool.ensure_gateway(fixture.release("new", false), Some(free_port())).await.unwrap();
    let answer = reqwest::Client::new()
        .post(format!("{}/v1beta/models/gemini-4-hydrogen-low:generateContent", gateway.url))
        .body(r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#)
        .send()
        .await
        .unwrap();
    let answer = answer.text().await.unwrap();
    let found = std::fs::read_to_string(fixture.root.join("found")).expect(&answer);
    let first = std::fs::read(found.lines().next().unwrap()).unwrap();
    assert_eq!(first.len(), 0, "{found}");
    pool.shutdown(TEST_WAIT).await;
}

/// The keeper outlives hot deploys: one started from 8c4c4eae launches the new entry point but
/// names the forwarder port only as AGY_GW_UPSTREAM_PORT.
#[tokio::test]
async fn new_gateways_run_side_by_side_under_an_old_keeper() {
    let fixture = RealGateways::new();
    let pool = fixture.pool(|command, _| {
        command.env_remove("AGY_GW_FORWARD_PORT");
    });
    let preferred = free_port();
    let first = pool.ensure_gateway(fixture.release("a", false), Some(preferred)).await.unwrap();
    pool.acquire_gen(&first.gen_id);
    let second = pool.ensure_gateway(fixture.release("b", false), Some(preferred)).await.unwrap();
    assert!(pool.health.ready(first.port, None).await);
    assert!(pool.health.ready(second.port, None).await);
    let forwarders = fixture.forwarder_ports();
    assert_eq!(forwarders.len(), 2);
    assert!(forwarders.iter().all(|port| listening(*port)));
    pool.shutdown(TEST_WAIT).await;
}

/// Another process grabs a port after it was picked and before the gateway binds it.
#[tokio::test]
async fn a_port_taken_during_startup_is_replaced_instead_of_failing_the_turn() {
    let fixture = RealGateways::new();
    let releases = [fixture.release("new", false), fixture.release("old", true)];
    let ports = ["AGY_GW_PORT", "AGY_GW_PROXY_PORT", "AGY_GW_FORWARD_PORT"];
    for (release, wanted) in releases.iter().flat_map(|release| ports.map(|port| (release, port))) {
        let taken: Arc<Mutex<Option<TcpListener>>> = Default::default();
        let slot = Arc::clone(&taken);
        let pool = fixture.pool(move |command, _| {
            let (_, port) = command.get_envs().find(|(name, _)| *name == wanted).unwrap();
            let port = port.unwrap().to_str().unwrap().parse().unwrap();
            let mut slot = slot.lock().unwrap();
            if slot.is_none() {
                // Someone else can be the one that has it. The gateway then moves on, and the next port is taken here.
                *slot = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
                    Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => None,
                    bound => Some(bound.unwrap()),
                };
            }
        });
        let gateway = pool
            .ensure_gateway(release.clone(), Some(free_port()))
            .await
            .unwrap_or_else(|e| panic!("{wanted} in {}: {e}", release.display()));
        let held = taken.lock().unwrap().as_ref().map(|listener| listener.local_addr().unwrap().port());
        assert_ne!(Some(gateway.port), held);
        assert!(pool.health.ready(gateway.port, None).await);
        pool.shutdown(TEST_WAIT).await;
    }
}
