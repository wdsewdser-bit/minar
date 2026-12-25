//! What a child process writes, line by line.

use std::io::{BufRead, BufReader, Read, Result};

/// The lines up to the end of the output, without their line ends. Bytes that are not UTF-8 are replaced: one broken
/// character must not end a turn.
pub(crate) fn lines(output: impl Read) -> impl Iterator<Item = Result<String>> {
    let mut reader = BufReader::new(output);
    std::iter::from_fn(move || {
        let mut line = Vec::new();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => None,
            Ok(_) => Some(Ok(String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_owned())),
            Err(error) => Some(Err(error)),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::lines;

    #[test]
    fn a_broken_character_costs_no_line() {
        let output: &[u8] = b"{\"a\":1}\r\n\n\"\xff caf\xc3\xa9\"\nlast";
        let lines: Vec<_> = lines(output).map(Result::unwrap).collect();
        assert_eq!(lines, ["{\"a\":1}", "", "\"\u{fffd} caf\u{e9}\"", "last"]);
    }
}
