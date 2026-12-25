//! The request to stop: Ctrl+C, a service manager, a closed terminal or a logout.

use std::io;

#[cfg(windows)]
pub(crate) async fn requested() -> io::Result<()> {
    use tokio::signal::windows;
    let (mut interrupt, mut stop) = (windows::ctrl_c()?, windows::ctrl_break()?);
    let (mut closed, mut power_off) = (windows::ctrl_close()?, windows::ctrl_shutdown()?);
    tokio::select! {
        _ = interrupt.recv() => (),
        _ = stop.recv() => (),
        _ = closed.recv() => (),
        _ = power_off.recv() => (),
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) async fn requested() -> io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    // A handler would undo what `nohup` set up.
    let mut hangup = if hangup_ignored() { None } else { Some(signal(SignalKind::hangup())?) };
    let closed = async {
        match &mut hangup {
            Some(hangup) => drop(hangup.recv().await),
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = interrupt.recv() => (),
        _ = terminate.recv() => (),
        _ = closed => (),
    }
    Ok(())
}

#[cfg(unix)]
fn hangup_ignored() -> bool {
    // SAFETY: a zeroed `sigaction` is valid, and without a new action the call only fills it in.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut current) == 0 && current.sa_sigaction == libc::SIG_IGN
    }
}
