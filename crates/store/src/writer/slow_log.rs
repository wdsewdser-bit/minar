//! Reports slow reads and writes with the place in the code that asked for them.

use std::panic::Location;
use std::time::Duration;

/// 读连接等了这么久才拿到就记一行 / Log a read that waited this long for a connection.
const SLOW_READ_WAIT: Duration = Duration::from_millis(100);
/// 读连接被占用这么久就记一行 / Log a read that held its connection this long.
const SLOW_READ_HOLD: Duration = Duration::from_millis(250);
/// 写入从排队到回执超过这么久就记一行 / Log a write whose queue-to-ack time exceeds this.
const SLOW_WRITE_TOTAL: Duration = Duration::from_millis(500);

/// 慢读的日志行：只有调用位置和时长，不含 SQL 与参数。等待久说明池被占满，持有久说明这次读本身慢。
/// Log line for a slow read: call site and durations only, never SQL or parameters. A long wait
/// means the pool was exhausted; a long hold means this read itself is slow.
pub(super) fn slow_read_line(wait: Duration, hold: Duration, pool_size: usize, at: &Location<'_>) -> Option<String> {
    (wait >= SLOW_READ_WAIT || hold >= SLOW_READ_HOLD).then(|| {
        format!(
            "Store read slow: wait_ms={} hold_ms={} pool={} at={}:{}",
            wait.as_millis(),
            hold.as_millis(),
            pool_size,
            at.file(),
            at.line()
        )
    })
}

#[cfg(test)]
static SLOW_LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(super) fn report_slow(line: String) {
    #[cfg(test)]
    SLOW_LINES.lock().unwrap_or_else(|e| e.into_inner()).push(line.clone());
    eprintln!("{line}");
}

pub(super) fn slow_write_line(total: Duration, at: &Location<'_>) -> Option<String> {
    (total >= SLOW_WRITE_TOTAL)
        .then(|| format!("Store write slow: total_ms={} at={}:{}", total.as_millis(), at.file(), at.line()))
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::writer::{Store, StoreConfig};

    #[test]
    fn slow_read_line_reports_wait_or_hold_with_call_site() {
        let at = Location::caller();
        let ms = Duration::from_millis;
        assert_eq!(slow_read_line(ms(99), ms(249), 4, at), None);
        let waited = slow_read_line(ms(100), ms(0), 4, at).unwrap();
        assert!(waited.starts_with("Store read slow: wait_ms=100 hold_ms=0 pool=4 at="), "{waited}");
        assert!(waited.contains(file!()), "{waited}");
        assert!(slow_read_line(ms(0), ms(250), 4, at).unwrap().contains("hold_ms=250"));
        assert_eq!(slow_write_line(ms(499), at), None);
        assert!(slow_write_line(ms(500), at).unwrap().starts_with("Store write slow: total_ms=500 at="));
    }

    #[test]
    fn slow_read_and_write_are_reported_at_the_call_site() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let pause = |limit: Duration| {
            thread::sleep(limit + Duration::from_millis(20));
            Ok(())
        };
        // The log names the line of the call, so the call and line!() must share one.
        let (read_line, _) = (line!(), store.read_with(|_| pause(SLOW_READ_HOLD)).unwrap());
        let (write_line, _) = (line!(), store.write_with(move |_, _| pause(SLOW_WRITE_TOTAL)).unwrap());
        let (fast_line, _) = (line!(), store.read_with(|_| Ok(())).unwrap());
        let lines = SLOW_LINES.lock().unwrap().clone();
        let here = |line: u32| format!("at={}:{line}", file!());
        assert!(
            lines.iter().any(|l| l.starts_with("Store read slow: wait_ms=0 hold_ms=") && l.ends_with(&here(read_line))),
            "{lines:#?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("Store write slow: total_ms=") && l.ends_with(&here(write_line))),
            "{lines:#?}"
        );
        // Other tests of this process may log slow calls of their own.
        assert!(!lines.iter().any(|l| l.ends_with(&here(fast_line))), "fast reads stay silent: {lines:#?}");
        store.shutdown().unwrap();
    }
}
