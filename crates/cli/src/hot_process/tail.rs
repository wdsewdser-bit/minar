//! The last bytes that a process wrote. A thread reads them, so a process never waits for a reader.

use harness_process::keeper::OutputChunk;
use std::{
    collections::VecDeque,
    io::{self, Read},
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

pub(super) const LOG_LIMIT: usize = 8 * 1024 * 1024;
pub(super) const READ_LIMIT: usize = 64 * 1024;

#[derive(Default)]
pub(super) struct ByteTail {
    pub(super) bytes: VecDeque<u8>,
    pub(super) start: u64,
    pub(super) eof: bool,
    pub(super) abandoned: bool,
}

impl ByteTail {
    pub(super) fn append(&mut self, bytes: &[u8]) {
        let evict = (self.bytes.len() + bytes.len()).saturating_sub(LOG_LIMIT);
        self.bytes.drain(..evict);
        self.start += evict as u64;
        self.bytes.extend(bytes);
    }

    pub(super) fn read(&self, offset: u64) -> io::Result<OutputChunk> {
        let last = self.start + self.bytes.len() as u64;
        if offset > last {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "offset beyond process output"));
        }
        let start = offset.max(self.start);
        let data: Vec<u8> = self.bytes.iter().skip((start - self.start) as usize).take(READ_LIMIT).copied().collect();
        let end = start + data.len() as u64;
        Ok(OutputChunk { start, end, data, eof: self.eof && end == last })
    }
}

pub(super) type Tail = Arc<(Mutex<ByteTail>, Condvar)>;

pub(super) fn drain(mut pipe: impl Read + Send + 'static, reliable: bool) -> Tail {
    let tail: Tail = Default::default();
    let writer = tail.clone();
    std::thread::spawn(move || {
        let mut buf = [0; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut tail = writer.0.lock().unwrap();
                    if reliable {
                        tail = writer
                            .1
                            .wait_while(tail, |tail| !tail.abandoned && tail.bytes.len() + n > LOG_LIMIT)
                            .unwrap();
                        if tail.abandoned {
                            return;
                        }
                    }
                    tail.append(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        writer.0.lock().unwrap().eof = true;
    });
    tail
}

#[cfg(any(windows, target_os = "linux"))]
pub(super) fn drain_background(mut read: impl FnMut(&mut [u8]) -> io::Result<Option<usize>> + Send + 'static) -> Tail {
    let tail: Tail = Default::default();
    let writer = tail.clone();
    std::thread::spawn(move || {
        let mut buf = [0; 8192];
        loop {
            if writer.0.lock().unwrap().abandoned {
                break;
            }
            match read(&mut buf) {
                Ok(Some(0)) | Err(_) => break,
                Ok(Some(n)) => writer.0.lock().unwrap().append(&buf[..n]),
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        writer.0.lock().unwrap().eof = true;
    });
    tail
}
