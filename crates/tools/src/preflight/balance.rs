//! The check of brackets that takes over when the tool of a language is missing.

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LexicalBalance {
    Clean,
    Uncertain,
    Error { line: usize, message: String },
}

/// Conservative lexical delimiter fallback when native tool is unavailable:
/// yields Uncertain (skipped) on any ambiguous construct (Rust raw strings/single-quote, JS template/regex).
pub(super) fn check_delimiter_balance_conservative(src: &str, is_rust: bool) -> LexicalBalance {
    #[derive(Clone, Copy)]
    enum State {
        Normal,
        LineComment,
        BlockComment { depth: usize, start_line: usize },
        DoubleQuote { start_line: usize },
        SingleQuote { start_line: usize },
    }

    let bytes = src.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut state = State::Normal;
    let mut stack: Vec<(u8, usize)> = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
        }

        match state {
            State::Normal => {
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    state = State::LineComment;
                    i += 2;
                    continue;
                }
                if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    state = State::BlockComment { depth: 1, start_line: line };
                    i += 2;
                    continue;
                }
                if !is_rust && b == b'/' {
                    return LexicalBalance::Uncertain;
                }
                if is_rust && looks_like_rust_raw_string(bytes, i) {
                    return LexicalBalance::Uncertain;
                }
                if b == b'\'' {
                    if !is_rust {
                        state = State::SingleQuote { start_line: line };
                        i += 1;
                        continue;
                    }
                    return LexicalBalance::Uncertain;
                }
                if b == b'\x60' {
                    return LexicalBalance::Uncertain;
                }
                if b == b'"' {
                    state = State::DoubleQuote { start_line: line };
                    i += 1;
                    continue;
                }

                match b {
                    b'(' | b'[' | b'{' => stack.push((b, line)),
                    b')' | b']' | b'}' => {
                        let expected = match b {
                            b')' => b'(',
                            b']' => b'[',
                            _ => b'{',
                        };
                        match stack.pop() {
                            Some((open, _)) if open == expected => {}
                            Some((open, open_line)) => {
                                return LexicalBalance::Error {
                                    line,
                                    message: format!(
                                        "mismatched closing '{}' (expected match for '{}' from line {})",
                                        b as char, open as char, open_line
                                    ),
                                };
                            }
                            None => {
                                return LexicalBalance::Error {
                                    line,
                                    message: format!("unmatched closing delimiter '{}'", b as char),
                                };
                            }
                        }
                    }
                    _ => {}
                }
            }
            State::LineComment => {
                if b == b'\n' {
                    state = State::Normal;
                }
            }
            State::BlockComment { depth, start_line } => {
                if is_rust && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    state = State::BlockComment { depth: depth + 1, start_line };
                    i += 2;
                    continue;
                }
                if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    if depth <= 1 {
                        state = State::Normal;
                    } else {
                        state = State::BlockComment { depth: depth - 1, start_line };
                    }
                    i += 2;
                    continue;
                }
            }
            State::DoubleQuote { .. } => {
                if b == b'\\' && i + 1 < bytes.len() {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    state = State::Normal;
                }
            }
            State::SingleQuote { .. } => {
                if b == b'\\' && i + 1 < bytes.len() {
                    if bytes[i + 1] == b'\n' {
                        line += 1;
                    }
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    state = State::Normal;
                }
            }
        }
        i += 1;
    }

    match state {
        State::BlockComment { start_line, .. } => {
            LexicalBalance::Error { line: start_line, message: "unclosed block comment".to_owned() }
        }
        State::DoubleQuote { start_line } | State::SingleQuote { start_line } => {
            LexicalBalance::Error { line: start_line, message: "unclosed string literal".to_owned() }
        }
        State::Normal | State::LineComment => {
            if let Some((open, open_line)) = stack.pop() {
                LexicalBalance::Error {
                    line: open_line,
                    message: format!("unclosed opening delimiter '{}'", open as char),
                }
            } else {
                LexicalBalance::Clean
            }
        }
    }
}

fn looks_like_rust_raw_string(bytes: &[u8], idx: usize) -> bool {
    if idx > 0 {
        let prev = bytes[idx - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' {
            return false;
        }
    }
    let mut p = idx;
    if bytes[p] == b'b' || bytes[p] == b'c' {
        p += 1;
        if p >= bytes.len() {
            return false;
        }
    }
    if bytes[p] != b'r' {
        return false;
    }
    p += 1;
    while p < bytes.len() && bytes[p] == b'#' {
        p += 1;
    }
    p < bytes.len() && bytes[p] == b'"'
}
