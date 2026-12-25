//! The real program in the local network. Ignored, because it needs an address there, and because Windows asks its user
//! whether the program may listen: cargo test --locked -p harness-cli --test it -- --ignored lan::

use std::net::SocketAddrV4;

use harness_server::lan;
use serde_json::json;

use crate::support::{connect_ws, free_port, hello, http_raw, pair_web, Program};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "listens in the local network"]
async fn the_printed_link_lets_a_phone_in_and_the_saved_address_keeps_it_in() {
    let dir = tempfile::tempdir().unwrap();
    let entry = SocketAddrV4::new(lan::primary_lan_address().expect("an address in the local network"), free_port());
    let mut server = Program::serve(dir.path(), entry.port(), |command| {
        command.args(["--lan-address", &entry.ip().to_string(), "--save-lan"]);
    });
    server.listens_on(entry);
    let log = server.says("/#p=");
    assert!(log.contains(&format!("Harness LAN entry / 手机入口: http://{entry}")), "{log}");
    assert!(!log.contains("#local="), "the log signs in whoever reads it");

    let with_key = json!({"code_or_token": server.key(), "label": "phone", "client_kind": "web"}).to_string();
    let origin = format!("http://{entry}");
    let refused = http_raw(entry, "POST", "/auth/pair/consume", Some(&origin), Some(&with_key));
    assert!(refused.starts_with("HTTP/1.1 401") && refused.contains("MASTER_KEY_LOOPBACK_ONLY"), "{refused}");

    let code = log.split("/#p=").nth(1).unwrap().lines().next().unwrap();
    let cookie = pair_web(entry, code, "phone");
    hello(&mut connect_ws(entry, &cookie).await, "phone").await;
    drop(server);

    // Without an option it listens at the saved address, and the phone needs no new code.
    let mut server = Program::serve(dir.path(), entry.port(), |_| ());
    server.listens_on(entry);
    hello(&mut connect_ws(entry, &cookie).await, "phone").await;
}
