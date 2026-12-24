//! Ctrl+C presses from now on.

use std::io;

/// Unlike `tokio::signal::ctrl_c()`, which hears only while it is awaited, this keeps a
/// press that comes while the client works on something else.
pub(super) struct CtrlC {
    #[cfg(unix)]
    presses: tokio::signal::unix::Signal,
    #[cfg(windows)]
    presses: tokio::signal::windows::CtrlC,
}

impl CtrlC {
    pub(super) fn listen() -> io::Result<Self> {
        #[cfg(unix)]
        let presses = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        #[cfg(windows)]
        let presses = tokio::signal::windows::ctrl_c()?;
        Ok(Self { presses })
    }

    pub(super) async fn pressed(&mut self) {
        self.presses.recv().await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_press_while_nobody_waits_is_kept() {
        let mut ctrl_c = CtrlC::listen().unwrap();
        assert_eq!(unsafe { libc::raise(libc::SIGINT) }, 0);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        tokio::time::timeout(std::time::Duration::from_secs(10), ctrl_c.pressed()).await.unwrap();
    }
}
