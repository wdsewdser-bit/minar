//! A lost connection: the screen, the keys and the draft stay while the client tries again.

use super::{Driver, Result, Rpc};
use std::{future::Future, pin::Pin, time::Duration};

const FIRST_DELAY: Duration = Duration::from_millis(250);
const LONGEST_DELAY: Duration = Duration::from_secs(5);
/// How often `receive` tries before it gives up. The full-screen client tries until the user quits.
const TRIES: usize = 6;

/// One try to build the client again on a new connection. It borrows nothing from the
/// client that shows the screen meanwhile.
pub(super) struct Reconnect {
    delay: Duration,
    attempt: Pin<Box<dyn Future<Output = Result<Driver>>>>,
}

impl Reconnect {
    fn after(delay: Duration, driver: &Driver) -> Self {
        let (url, token) = driver.rpc.address();
        let (selected, cwd) = (driver.state.selected.clone(), driver.cwd.clone());
        let attempt = Box::pin(async move {
            tokio::time::sleep(delay).await;
            Driver::new(Rpc::connect(&url, &token).await?, selected, Some(cwd)).await
        });
        Self { delay, attempt }
    }

    pub(super) fn again(self, driver: &Driver) -> Self {
        Self::after((self.delay * 2).min(LONGEST_DELAY), driver)
    }

    pub(super) async fn attempt(&mut self) -> Result<Driver> {
        self.attempt.as_mut().await
    }
}

impl Driver {
    pub(super) fn connection_lost(&mut self) -> Reconnect {
        self.cancel_hydrations();
        self.state.connected = false;
        Reconnect::after(FIRST_DELAY, self)
    }

    /// Takes the connection and the sessions of `replacement`, and keeps drafts and view.
    pub(super) fn adopt(&mut self, replacement: Self) {
        self.rpc = replacement.rpc;
        self.subscribed_session = replacement.subscribed_session;
        self.subscription_active = replacement.subscription_active;
        self.subscription_key = replacement.subscription_key;
        self.directory_dirty = replacement.directory_dirty;
        self.last_directory_refresh = replacement.last_directory_refresh;
        self.live_blocks = replacement.live_blocks;
        self.state.apply_reconnect(replacement.state.sessions, replacement.state.order, replacement.state.selected);
    }

    pub(super) async fn reconnect(&mut self) -> Result<()> {
        let mut reconnect = self.connection_lost();
        for _ in 1..TRIES {
            match reconnect.attempt().await {
                Ok(replacement) => {
                    self.adopt(replacement);
                    return Ok(());
                }
                Err(_) => reconnect = reconnect.again(self),
            }
        }
        let replacement = reconnect.attempt().await?;
        self.adopt(replacement);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use tokio::{net::TcpListener, sync::Notify, time::timeout};
    use tokio_tungstenite::tungstenite::{
        handshake::server::{Request, Response},
        Message,
    };

    /// Ends a wait that would never end; a call that waits for its answer needs 30 s.
    const AT_ONCE: Duration = Duration::from_secs(15);

    #[derive(Default)]
    struct Switch {
        down: AtomicBool,
        cut: Notify,
    }

    /// A server with one session. While it is down it takes no connection.
    async fn serve(listener: TcpListener, switch: Arc<Switch>) {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            if switch.down.load(Ordering::SeqCst) {
                continue;
            }
            let accept = |_: &Request, mut response: Response| {
                response.headers_mut().insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
                Ok(response)
            };
            let mut socket = tokio_tungstenite::accept_hdr_async(stream, accept).await.unwrap();
            loop {
                let frame = tokio::select! {
                    () = switch.cut.notified() => break,
                    frame = socket.next() => frame,
                };
                let Some(Ok(Message::Text(text))) = frame else { break };
                let call: Value = serde_json::from_str(&text).unwrap();
                let result = match call["method"].as_str() {
                    Some("session.list") => json!({"items":[{"session_id":"a","title":"A","model":"mock"}]}),
                    _ => json!({"log_epoch":"ep1"}),
                };
                let answer = json!({"jsonrpc":"2.0","id":call["id"],"result":result});
                socket.send(Message::Text(answer.to_string().into())).await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn the_draft_and_the_keys_work_while_the_client_tries_to_connect_again() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let switch = Arc::new(Switch::default());
        let server = tokio::spawn(serve(listener, switch.clone()));
        let mut driver = Driver::connect(&address, "tok", std::env::current_dir().unwrap()).await.unwrap();
        assert_eq!(driver.state.selected.as_deref(), Some("a"));

        switch.down.store(true, Ordering::SeqCst);
        switch.cut.notify_one();
        assert!(timeout(AT_ONCE, driver.rpc.events.recv()).await.unwrap().is_none());
        let mut reconnect = driver.connection_lost();
        assert!(!driver.state.connected);

        for (key, modifiers) in [
            (KeyCode::Char('h'), KeyModifiers::NONE),
            (KeyCode::Enter, KeyModifiers::SHIFT),
            (KeyCode::Enter, KeyModifiers::ALT),
            (KeyCode::Char('j'), KeyModifiers::CONTROL),
            (KeyCode::Char('i'), KeyModifiers::NONE),
        ] {
            assert!(!driver.handle_key(KeyEvent::new(key, modifiers)).await.unwrap());
        }
        assert_eq!(driver.state.input, "h\n\n\ni");
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(timeout(AT_ONCE, driver.handle_key(enter)).await.unwrap().is_err(), "a send fails at once");
        assert_eq!(driver.state.input, "h\n\n\ni", "and keeps the draft");

        assert!(timeout(AT_ONCE, reconnect.attempt()).await.unwrap().is_err());
        reconnect = reconnect.again(&driver);
        assert_eq!(reconnect.delay, FIRST_DELAY * 2);
        switch.down.store(false, Ordering::SeqCst);
        driver.adopt(timeout(AT_ONCE, reconnect.attempt()).await.unwrap().unwrap());
        assert!(driver.state.connected);
        assert_eq!(driver.state.input, "h\n\n\ni");

        // Without a connection the first press cannot stop anything, and the second one still exits.
        switch.down.store(true, Ordering::SeqCst);
        switch.cut.notify_one();
        assert!(timeout(AT_ONCE, driver.rpc.events.recv()).await.unwrap().is_none());
        let _reconnect = driver.connection_lost();
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let _ = timeout(AT_ONCE, driver.handle_key(ctrl_c)).await.unwrap();
        assert!(timeout(AT_ONCE, driver.handle_key(ctrl_c)).await.unwrap().unwrap());
        server.abort();
    }
}
