//! What `agy login` prints.

/// Takes the next line from `unread`: up to a line break, or all of it when the output ended or asks for the number of
/// a plan, which comes without a line break.
pub(super) fn next_login_line(unread: &mut Vec<u8>, ended: bool) -> Option<String> {
    let end = match unread.iter().position(|byte| *byte == b'\n') {
        Some(line_break) => line_break + 1,
        None if unread.is_empty() => return None,
        None if ended || parse_plan_number_prompt(&String::from_utf8_lossy(unread)).is_some() => unread.len(),
        None => return None,
    };
    let line: Vec<u8> = unread.drain(..end).collect();
    Some(String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_owned())
}

pub(super) fn extract_oauth_url(line: &str) -> Option<String> {
    let start = line.find("https://accounts.google.com/")?;
    let tail = &line[start..];
    let end = tail.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')')).unwrap_or(tail.len());
    let candidate = tail[..end].trim_end_matches(['.', ',', ';']);
    if candidate.len() > "https://accounts.google.com/".len() {
        Some(candidate.to_owned())
    } else {
        None
    }
}

pub(super) fn extract_logged_in_email(line: &str) -> Option<String> {
    for prefix in [
        "Logged in as ",
        "authenticated successfully as ",
        "Authenticated as ",
        "Signed in as ",
        "Signed in (",
        "Select a plan for ",
    ] {
        if let Some(pos) = line.find(prefix) {
            let rest = line[pos + prefix.len()..].trim();
            let token = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c| matches!(c, '.' | ',' | ';' | ':' | '"' | '\'' | ')' | '('));
            if token.contains('@') && token.len() >= 3 {
                return Some(token.to_owned());
            }
        }
    }
    None
}

pub(super) fn parse_plan_number_prompt(text: &str) -> Option<u32> {
    let marker = "Enter plan number (1-";
    let pos = text.find(marker)?;
    let rest = &text[pos + marker.len()..];
    let digits_end = rest.find(|c: char| !c.is_ascii_digit())?;
    if digits_end == 0 {
        return None;
    }
    let max_num = rest[..digits_end].parse::<u32>().ok()?;
    if rest[digits_end..].contains(':') {
        Some(max_num)
    } else {
        None
    }
}

pub(super) fn parse_plan_option_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let digits_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 || digits_len > 2 {
        return None;
    }
    let rest = &trimmed[digits_len..];
    if rest.starts_with(". ") || rest.starts_with(") ") {
        let label = rest[2..].trim();
        if !label.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}
