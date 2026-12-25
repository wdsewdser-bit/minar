//! Programs that live longer than a call: a dev server and the browser.

use std::fs;
use std::net::SocketAddrV4;
use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

use super::rig::{Play, Releases, Rig};
use super::PROMPT;
use crate::support::{http_raw, local};

const DEV_SERVER: (&str, &str) = ("dev-server.cjs", include_str!("dev-server.cjs"));

/// The dev server that the model started.
struct DevServer(SocketAddrV4);

impl DevServer {
    fn of(rig: &Rig) -> Self {
        let port = fs::read_to_string(rig.work.join("dev-port.txt")).unwrap();
        Self(local(port.parse().unwrap()))
    }

    fn ask(&self, method: &str, path: &str) -> String {
        let answer = http_raw(self.0, method, path, None, None);
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{answer}");
        body.to_owned()
    }

    fn pid(&self) -> String {
        self.ask("GET", "/pid")
    }
}

/// The model starts both, asks for the switch, and uses both after it. No line of the dev server is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node, the packages of bridge/claude, and Chrome or Edge"]
async fn a_dev_server_and_a_page_of_the_browser_go_on_through_the_switch() {
    let play = Play { script: "daemon_and_browser", browser: true, files: &[DEV_SERVER], ..Default::default() };
    let mut rig = Releases::stage().start(play).await;
    rig.send(PROMPT).await;
    rig.script_at("before_switch").await;
    let dev_server = DevServer::of(&rig);
    let before = (dev_server.pid(), browser_pid(&rig.browser_profile).await);
    rig.go_on("before_switch", "");

    // Now the new server has the turn. The dev server wrote its lines all the time.
    rig.script_at("after_switch").await;
    assert_eq!((dev_server.pid(), browser_pid(&rig.browser_profile).await), before);
    let lines: u32 = dev_server.ask("POST", "/freeze").parse().unwrap();
    assert!(lines >= 2, "the dev server wrote nothing during the switch");
    rig.go_on("after_switch", &lines.to_string());
    rig.finished().await;
    assert_eq!(rig.end().history.turns(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node and the packages of bridge/claude"]
async fn a_wait_for_a_daemon_ends_early_and_the_next_one_sees_its_end() {
    let play = Play { script: "wait_for_daemon", files: &[DEV_SERVER], ..Default::default() };
    let mut rig = Releases::stage().start(play).await;
    rig.send(PROMPT).await;
    rig.script_at("waiting").await;
    let dev_server = DevServer::of(&rig);
    let pid = dev_server.pid();
    rig.switch().await;
    assert_eq!(dev_server.pid(), pid, "the dev server started again");
    assert_eq!(dev_server.ask("POST", "/finish"), "the dev server ends");
    rig.finished().await;
    assert_eq!(rig.end().history.turns(), 1);
}

/// The process of the browser itself, as it says.
async fn browser_pid(profile: &Path) -> u64 {
    let active = fs::read_to_string(profile.join("DevToolsActivePort")).unwrap();
    let (port, path) = active.trim().split_once('\n').unwrap();
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}{path}", port.trim())).await.unwrap();
    let ask = json!({"id": 1, "method": "SystemInfo.getProcessInfo"}).to_string();
    ws.send(Message::Text(ask.into())).await.unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let message = ws.next().await.expect("the browser is there").unwrap();
            let Message::Text(text) = message else { continue };
            let answer: Value = serde_json::from_str(&text).unwrap();
            if answer["id"] == 1 {
                return answer;
            }
        }
    });
    let answer = answer.await.expect("the browser answers");
    let processes = answer["result"]["processInfo"].as_array().unwrap_or_else(|| panic!("no processes: {answer}"));
    let browser = processes.iter().find(|process| process["type"] == "browser");
    browser.and_then(|process| process["id"].as_u64()).unwrap_or_else(|| panic!("no browser: {answer}"))
}
