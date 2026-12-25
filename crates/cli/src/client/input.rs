//! The lines of the terminal.

use std::io::BufRead;
use tokio::sync::mpsc;

/// Detached OS reader: unlike tokio stdin, it does not prevent Ctrl+C shutdown on a blocked read.
pub(super) struct Input {
    pub(super) lines: mpsc::Receiver<String>,
    pub(super) eof: bool,
    auth_reader: Option<mpsc::Sender<String>>,
}
impl Input {
    pub(super) fn start() -> Self {
        let (tx, lines) = mpsc::channel(64);
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if tx.blocking_send(line).is_err() {
                    break;
                }
            }
        });
        Self { lines, eof: false, auth_reader: None }
    }
    pub(super) fn auth_only() -> Self {
        let (sender, lines) = mpsc::channel(1);
        Self { lines, eof: false, auth_reader: Some(sender) }
    }
    pub(super) async fn recv(&mut self) -> Option<String> {
        if let Some(sender) = self.auth_reader.take() {
            std::thread::spawn(move || {
                let mut line = String::new();
                if std::io::stdin().read_line(&mut line).ok().is_some_and(|n| n > 0) {
                    let _ = sender.blocking_send(line);
                }
            });
        }
        let line = self.lines.recv().await;
        self.eof |= line.is_none();
        line
    }
}
