//! 已绑定入口回归测试 / Bound-entry regression tests.
use super::*;

fn fixture() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = harness_store::StoreConfig::new(dir.path().join("data"));
    config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(config).unwrap();
    let allowlist = Allowlist::new(vec!["127.0.0.1:8787".into()], vec!["http://127.0.0.1:8787".into()]).unwrap();
    let server = Server::new(store, allowlist).unwrap();
    *server.lan_entries.write().unwrap() = vec![None, None];
    (server, dir)
}

#[tokio::test]
async fn first_unavailable_second_bound_pair_link_uses_second() {
    let (server, _dir) = fixture();
    // 占用端口确保首项绑定失败，不依赖本机网卡 / Reserve a port for deterministic bind failure without relying on NICs.
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    assert!(tokio::net::TcpListener::bind(occupied.local_addr().unwrap()).await.is_err());
    let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    server.register_lan_listener(1, &second).unwrap();
    let info = server.phone_pair_info("ABCD-EFGH", 123);
    assert_eq!(info["phone_entry_ready"], true);
    assert_eq!(info["pair_url"], format!("http://{}/#p=ABCDEFGH", second.local_addr().unwrap()));
    // 较早配置的入口稍后上线时恢复优先级 / An earlier configured entry takes priority when it later binds.
    server.register_lan_listener(0, &occupied).unwrap();
    assert_eq!(server.phone_pair_info("ABCD-EFGH", 123)["lan_url"], format!("http://{}", occupied.local_addr().unwrap()));
}

#[tokio::test]
async fn both_unavailable_pair_entry_is_explicitly_not_ready() {
    let (server, _dir) = fixture();
    let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    for listener in [&first, &second] {
        assert!(tokio::net::TcpListener::bind(listener.local_addr().unwrap()).await.is_err());
    }
    let info = server.phone_pair_info("ABCD-EFGH", 123);
    assert_eq!(info["phone_entry_ready"], false);
    assert!(info["pair_url"].is_null());
    assert!(info["lan_url"].is_null());
}
