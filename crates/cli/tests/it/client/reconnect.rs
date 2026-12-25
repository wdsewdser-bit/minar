//! A run goes on in the server when its client loses the connection. The client comes back and shows all of it.

use std::collections::HashSet;
use std::net::SocketAddrV4;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use harness_server::auth::{now_ms, Auth};
use harness_store::Store;
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::support::{connect_token, local, Client, TestServer, WsConn};

/// Stands between the client and the server.
struct Proxy {
    listener: TcpListener,
    server: SocketAddrV4,
}

fn parsed(frame: &Message) -> Value {
    frame.to_text().ok().and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default()
}

impl Proxy {
    /// The next connection of the client, and one to the server for it.
    async fn accept(&self) -> (WebSocketStream<TcpStream>, WsConn) {
        loop {
            let (stream, _) = self.listener.accept().await.unwrap();
            let mut token = String::new();
            let client = tokio_tungstenite::accept_hdr_async(stream, |request: &Request, mut reply: Response| {
                token = request.headers()["authorization"].to_str().unwrap().replace("Bearer ", "");
                reply.headers_mut().insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
                Ok(reply)
            });
            // A client that waited for too long has hung up. It comes again.
            if let Ok(client) = client.await {
                return (client, connect_token(self.server, &token).await);
            }
        }
    }

    /// Loses the connection as soon as the client has a part of the answer. Returns the place of this part.
    async fn break_off(&self) -> Value {
        let (mut client, mut server) = self.accept().await;
        loop {
            tokio::select! {
                frame = client.next() => server.send(frame.unwrap().unwrap()).await.unwrap(),
                frame = server.next() => {
                    let frame = frame.unwrap().unwrap();
                    let event = parsed(&frame)["params"].take();
                    client.send(frame).await.unwrap();
                    if event["type"] == "message.part" {
                        return event["gseq"].clone();
                    }
                }
            }
        }
    }

    /// Lets the client back in, until it has all. Returns how it asked for the events. If they have expired it hears
    /// so instead of getting them.
    async fn resume(&self, last: &Value, expired: bool) -> Vec<Value> {
        let (mut client, mut server) = self.accept().await;
        let mut asked = Vec::new();
        loop {
            tokio::select! {
                frame = client.next() => {
                    let Some(Ok(frame)) = frame else {
                        if !asked.is_empty() {
                            return asked;
                        }
                        (client, server) = self.accept().await;
                        continue;
                    };
                    let call = parsed(&frame);
                    if call["method"] == "event.subscribe" {
                        asked.push(call["params"]["mode"].clone());
                        if call["params"]["mode"] == "resume" {
                            assert_eq!(call["params"]["cursor"]["gseq"], *last);
                            if expired {
                                let error = json!({"code": -32012, "message": "CURSOR_EXPIRED"});
                                let reply = json!({"jsonrpc": "2.0", "id": call["id"], "error": error}).to_string();
                                client.send(Message::Text(reply.into())).await.unwrap();
                                continue;
                            }
                        }
                    }
                    server.send(frame).await.unwrap();
                }
                frame = server.next() => {
                    // The client may have all that it wants already.
                    let _ = client.send(frame.unwrap().unwrap()).await;
                }
            }
        }
    }
}

fn count(store: &Store, session: &str, kind: &str) -> u64 {
    let sql = "SELECT count(*) FROM event WHERE stream_id=?1 AND type=?2";
    store.read_with(|c| Ok(c.query_row(sql, [session, kind], |row| row.get(0))?)).unwrap()
}

async fn lose_the_connection(expired: bool) {
    let server = TestServer::start(None).await;
    let session = server.chat("browser", "vanilla_classic").await.session_id;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(listener.local_addr().unwrap().port());
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (_, token) = Auth::new(server.store.clone()).login_local_cli(now_ms()).unwrap();
    std::fs::write(client.home.path().join("cli-token"), json!({"url": url, "token": token}).to_string()).unwrap();
    let go_on: oneshot::Sender<()> = server.model.push_held("the first half", " and the rest");

    let proxy = Proxy { listener, server: local(server.port) };
    let between = async {
        let last = proxy.break_off().await;
        assert_eq!(count(&server.store, &session, "run.finished"), 0, "the client was not gone before the end");
        go_on.send(()).unwrap();
        // Nobody listens to the end of the run.
        let ended = tokio::time::timeout(Duration::from_secs(60), async {
            while count(&server.store, &session, "run.finished") == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        ended.await.expect("the run ends without its client");
        proxy.resume(&last, expired).await
    };
    let run = ["run", "Work for long", "--session", &session, "--json", "--no-autostart"];
    let (ran, asked) = tokio::join!(client.run(&run, ""), between);
    assert_eq!(asked, if expired { vec!["resume", "baseline"] } else { vec!["resume"] });
    assert_eq!(ran.code, Some(0), "{}", ran.notices);
    assert!(ran.notices.contains("subscription disconnected"), "{}", ran.notices);

    let events: Vec<Value> = ran.json().into_iter().filter(|event| event["method"] == "event").collect();
    let all = |kind: &str| events.iter().filter(|event| event["params"]["type"] == kind).collect::<Vec<_>>();
    assert_eq!(all("run.started").len(), 1);
    assert_eq!(all("message.finalized").last().unwrap()["params"]["data"]["text"], "the first half and the rest");
    let ends = all("run.finished");
    assert_eq!((ends.len(), &ends[0]["params"]["data"]["status"]), (1, &json!("succeeded")));
    let mut seen = HashSet::new();
    assert!(events.iter().all(|event| seen.insert(event["params"]["event_id"].to_string())), "{}", ran.output);
    assert_eq!(count(&server.store, &session, "input.enqueued"), 1, "the question was sent again");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_shows_what_came_while_the_client_was_away() {
    lose_the_connection(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_reads_the_history_when_it_was_away_for_too_long() {
    lose_the_connection(true).await;
}
