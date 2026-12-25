//! Loops that run as long as the server does.
use std::{future::Future, panic::AssertUnwindSafe, time::Duration};

use futures_util::FutureExt;
use tokio::{
    sync::watch,
    time::{sleep, Instant},
};

const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// Runs a loop that returns only when `stop` says so, and starts it again after a panic. Otherwise one row that nobody
/// expected or one poisoned lock switches all automations off until the next start of the server, and nothing says so.
/// The pause before a restart doubles while the loop keeps failing soon.
pub(crate) async fn supervised<Run: Future<Output = ()>>(
    name: &str,
    mut stop: watch::Receiver<bool>,
    run: impl Fn(watch::Receiver<bool>) -> Run,
) {
    let mut pause = FIRST_PAUSE;
    loop {
        let started = Instant::now();
        if AssertUnwindSafe(run(stop.clone())).catch_unwind().await.is_ok() {
            return;
        }
        if started.elapsed() > LONGEST_PAUSE {
            pause = FIRST_PAUSE;
        }
        eprintln!("{name} panicked and starts again in {} s", pause.as_secs());
        tokio::select! {
            biased;
            _ = stop.wait_for(|stop| *stop) => return,
            _ = sleep(pause) => {}
        }
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Starts a loop that panics as often as `panics` says and then runs until the stop.
    fn start(panics: usize) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<u64>>>) {
        let (stop, stopped) = watch::channel(false);
        let starts = Arc::new(Mutex::new(Vec::new()));
        let (seen, began) = (starts.clone(), Instant::now());
        let task = tokio::spawn(async move {
            supervised("test loop", stopped, |mut stop| {
                let count = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(began.elapsed().as_secs());
                    seen.len()
                };
                async move {
                    assert!(count > panics, "expected by the test");
                    let _ = stop.wait_for(|stop| *stop).await;
                }
            })
            .await;
        });
        (stop, task, starts)
    }

    #[tokio::test(start_paused = true)]
    async fn a_loop_that_panics_starts_again_and_then_runs_until_the_stop() {
        let (stop, task, starts) = start(2);
        sleep(Duration::from_secs(3600)).await;
        assert!(!task.is_finished());
        assert_eq!(*starts.lock().unwrap(), [0, 1, 3]);
        stop.send(true).unwrap();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_pause_grows_to_a_minute_and_the_stop_ends_it() {
        let (stop, task, starts) = start(usize::MAX);
        sleep(Duration::from_secs(190)).await;
        let stopped_at = Instant::now();
        stop.send(true).unwrap();
        task.await.unwrap();
        assert_eq!(stopped_at.elapsed(), Duration::ZERO);
        assert_eq!(*starts.lock().unwrap(), [0, 1, 3, 7, 15, 31, 63, 123, 183]);
    }
}
