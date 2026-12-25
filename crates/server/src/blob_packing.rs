//! Packs the blob files of earlier versions in the background.

use std::time::{Duration, Instant};

use harness_store::{Store, StoreError};
use tokio::{sync::watch, task::spawn_blocking, time::sleep};

/// How much one step reads. The stop of the server waits for the step that runs.
const STEP_BYTES: u64 = 4 * 1024 * 1024;
const PAUSE_AFTER_ERROR: Duration = Duration::from_secs(600);

/// Returns when all files are packed. A fifth of the time goes into the work, the rest leaves the disk to the user.
pub(crate) async fn pack_old_files(store: Store, stop: watch::Receiver<bool>) {
    pack_in_steps(store, stop, STEP_BYTES).await;
}

async fn pack_in_steps(store: Store, mut stop: watch::Receiver<bool>, step_bytes: u64) {
    loop {
        let (started, worker) = (Instant::now(), store.clone());
        let step = spawn_blocking(move || worker.pack_old_blob_files(step_bytes)).await;
        let pause = match step.expect("the supervisor of this loop handles a panic") {
            Ok(false) | Err(StoreError::ChannelClosed) => return,
            Ok(true) => started.elapsed() * 4,
            Err(error) => {
                eprintln!("Cannot pack the blob files of earlier versions: {error}; tried again in 10 min");
                PAUSE_AFTER_ERROR
            }
        };
        tokio::select! {
            biased;
            _ = stop.wait_for(|stop| *stop) => return,
            _ = sleep(pause) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use harness_store::StoreConfig;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_packing_ends_at_a_stop_or_when_all_files_are_packed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let mut files = Vec::new();
        for n in 0..3 {
            let text = format!("text {n}, the same words again and again; ").repeat(4_000);
            let blob = store.put_blob(text.as_bytes(), "text/plain").unwrap();
            files.push(dir.path().join("blobs").join(blob.blake3));
            fs::write(&files[n], text).unwrap();
        }
        let plain = || files.iter().filter(|file| fs::metadata(file).unwrap().len() > 100_000).count();

        let (stop, stopped) = watch::channel(true);
        pack_in_steps(store.clone(), stopped, 1).await;
        assert_eq!(plain(), 2, "the stop comes after one step");
        stop.send_replace(false);
        pack_in_steps(store, stop.subscribe(), 1).await;
        assert_eq!(plain(), 0);
    }
}
