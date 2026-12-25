//! A lost connection: the screen, the keys and the draft stay while the client tries again.

use super::{hydration::Hydrations, Driver, Result, Rpc};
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
        self.hydrations = Hydrations::default();
        self.state.connected = false;
        Reconnect::after(FIRST_DELAY, self)
    }

    /// Takes the connection and the sessions of `replacement`, and keeps drafts and view.
    pub(super) fn adopt(&mut self, replacement: Self) {
        self.rpc = replacement.rpc;
        self.subscribed_session = replacement.subscribed_session;
        self.subscription_key = replacement.subscription_key;
        self.directory_dirty = replacement.directory_dirty;
        self.last_directory_refresh = replacement.last_directory_refresh;
        self.live_blocks = replacement.live_blocks;
        self.state.apply_reconnect(replacement.state);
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
    use crate::client::tui::tests::{alt, at_once, control, press, shown, type_text, MockServer};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    /// The server goes away, and the client notices it.
    async fn lose_connection(server: &MockServer, driver: &mut Driver) -> Reconnect {
        server.set_down(true);
        server.cut();
        assert!(at_once(driver.rpc.events.recv()).await.is_none());
        let reconnect = driver.connection_lost();
        assert!(!driver.state.connected);
        reconnect
    }

    #[tokio::test]
    async fn the_draft_and_the_keys_work_while_the_client_tries_to_connect_again() {
        let server = MockServer::start(&["a"]).await;
        let mut driver = server.driver().await;
        let mut reconnect = lose_connection(&server, &mut driver).await;

        press(
            &mut driver,
            [
                KeyCode::Char('h').into(),
                KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
                alt(KeyCode::Enter),
                control('j'),
                KeyCode::Char('i').into(),
            ],
        )
        .await;
        assert_eq!(driver.state.input, "h\n\n\ni");
        assert!(at_once(driver.handle_key(KeyCode::Enter.into())).await.is_err(), "a send fails at once");
        assert_eq!(driver.state.input, "h\n\n\ni", "and keeps the draft");

        assert!(at_once(reconnect.attempt()).await.is_err());
        reconnect = reconnect.again(&driver);
        assert_eq!(reconnect.delay, FIRST_DELAY * 2);
        server.set_down(false);
        driver.adopt(at_once(reconnect.attempt()).await.unwrap());
        assert!(driver.state.connected);
        assert_eq!(driver.state.input, "h\n\n\ni");
    }

    #[tokio::test]
    async fn without_a_connection_the_second_ctrl_c_still_ends_the_client() {
        let server = MockServer::start(&["a"]).await;
        let mut driver = server.driver().await;
        let _reconnect = lose_connection(&server, &mut driver).await;
        assert!(!at_once(driver.handle_key(control('c'))).await.unwrap());
        assert!(at_once(driver.handle_key(control('c'))).await.unwrap());
    }

    #[tokio::test]
    async fn every_draft_and_its_cursor_survive_a_lost_connection() {
        let server = MockServer::start(&["a", "b"]).await;
        let mut driver = server.driver().await;
        type_text(&mut driver, "hello world").await;
        press(&mut driver, [KeyCode::Left; 5]).await;
        press(&mut driver, [alt(KeyCode::Down)]).await;
        type_text(&mut driver, "draft b").await;
        press(&mut driver, [alt(KeyCode::Up)]).await;
        server.cut();
        while server.calls("initialize").len() < 2 {
            at_once(driver.receive()).await.unwrap();
        }
        assert!(driver.state.connected);
        assert_eq!((shown(&driver), driver.state.input_cursor), ((Some("a"), "hello world"), 6));
        press(&mut driver, [alt(KeyCode::Down)]).await;
        assert_eq!(shown(&driver), (Some("b"), "draft b"));
    }
}
