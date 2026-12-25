//! Files that another program holds open.

use std::{io, thread, time::Duration};

/// Windows refuses to rename or delete a file while a virus scanner, an indexer or an editor has it open without
/// sharing. That is over in a moment, so such a refusal is not final: try again for about 0.6 s.
pub fn retry_while_held<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut pause = Duration::from_millis(10);
    loop {
        match operation() {
            Err(error) if is_held(&error) && pause <= Duration::from_millis(320) => thread::sleep(pause),
            result => return result,
        }
        pause *= 2;
    }
}

/// Whether this error can come from another program that has the file open.
pub fn is_held(error: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION, ERROR_USER_MAPPED_FILE
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33 | 1224))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_that_waiting_cannot_change_is_returned_at_once() {
        let mut calls = 0;
        let result = retry_while_held(|| {
            calls += 1;
            Err::<(), _>(io::ErrorKind::NotFound.into())
        });
        assert_eq!((result.unwrap_err().kind(), calls), (io::ErrorKind::NotFound, 1));
    }

    #[cfg(windows)]
    #[test]
    fn a_held_file_is_tried_until_it_is_free_or_the_time_is_up() {
        let mut calls = 0;
        let freed = retry_while_held(|| {
            calls += 1;
            if calls < 4 {
                Err(io::Error::from_raw_os_error(32))
            } else {
                Ok(calls)
            }
        });
        assert_eq!(freed.unwrap(), 4);

        let mut calls = 0;
        let held = retry_while_held(|| {
            calls += 1;
            Err::<(), _>(io::Error::from_raw_os_error(5))
        });
        assert_eq!((held.unwrap_err().raw_os_error(), calls), (Some(5), 7));
    }
}
