use crate::ToolsError;

#[derive(Clone, Copy)]
pub(crate) enum Encoding {
    Utf8,
    Bom,
    Utf16(bool),
    Gbk,
}

fn invalid() -> ToolsError {
    ToolsError::InvalidArgument("Invalid text or unrepresentable character in original file encoding".into())
}

pub(crate) fn decode(bytes: &[u8]) -> Result<(String, Encoding), ToolsError> {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.starts_with(&[0xfe, 0xff]) {
        if !bytes.len().is_multiple_of(2) {
            return Err(invalid());
        }
        let le = bytes[0] == 0xff;
        let words = bytes[2..].as_chunks::<2>().0.iter().map(|p| {
            if le {
                u16::from_le_bytes([p[0], p[1]])
            } else {
                u16::from_be_bytes([p[0], p[1]])
            }
        });
        let text = char::decode_utf16(words).collect::<Result<String, _>>().map_err(|_| invalid())?;
        return Ok((text, Encoding::Utf16(le)));
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok(match text.strip_prefix('\u{feff}') {
            Some(body) => (body.to_owned(), Encoding::Bom),
            None => (text.to_owned(), Encoding::Utf8),
        });
    }
    let text = gbk_decode(bytes).ok_or_else(invalid)?;
    if gbk_encode(&text).as_deref() != Some(bytes) {
        return Err(invalid());
    }
    Ok((text, Encoding::Gbk))
}

impl Encoding {
    pub(crate) fn encode(self, text: &str) -> Result<Vec<u8>, ToolsError> {
        Ok(match self {
            Self::Utf8 => text.as_bytes().to_vec(),
            Self::Bom => format!("\u{feff}{}", text.strip_prefix('\u{feff}').unwrap_or(text)).into_bytes(),
            Self::Utf16(le) => std::iter::once(0xfeff)
                .chain(text.encode_utf16())
                .flat_map(|w| if le { w.to_le_bytes() } else { w.to_be_bytes() })
                .collect(),
            Self::Gbk => gbk_encode(text).filter(|v| gbk_decode(v).as_deref() == Some(text)).ok_or_else(invalid)?,
        })
    }
}

#[cfg(windows)]
fn gbk_decode(bytes: &[u8]) -> Option<String> {
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, MB_ERR_INVALID_CHARS};
    if bytes.is_empty() {
        return Some(String::new());
    }
    let len = i32::try_from(bytes.len()).ok()?;
    let mut wide = vec![0; bytes.len()];
    // CP936 produces at most one UTF-16 unit per input byte.
    let n = unsafe { MultiByteToWideChar(936, MB_ERR_INVALID_CHARS, bytes.as_ptr(), len, wide.as_mut_ptr(), len) };
    if n == 0 {
        return None;
    }
    String::from_utf16(&wide[..n as usize]).ok()
}

#[cfg(windows)]
fn gbk_encode(text: &str) -> Option<Vec<u8>> {
    use windows_sys::Win32::Globalization::{WideCharToMultiByte, WC_NO_BEST_FIT_CHARS};
    if text.is_empty() {
        return Some(Vec::new());
    }
    let wide: Vec<_> = text.encode_utf16().collect();
    let len = i32::try_from(wide.len()).ok()?;
    let cap = len.checked_mul(2)?;
    let mut bytes = vec![0; cap as usize];
    let mut substituted = 0;
    let n = unsafe {
        WideCharToMultiByte(
            936,
            WC_NO_BEST_FIT_CHARS,
            wide.as_ptr(),
            len,
            bytes.as_mut_ptr(),
            cap,
            std::ptr::null(),
            &mut substituted,
        )
    };
    if n == 0 || substituted != 0 {
        return None;
    }
    bytes.truncate(n as usize);
    Some(bytes)
}

#[cfg(unix)]
fn convert(input: &[u8], to: &std::ffi::CStr, from: &std::ffi::CStr) -> Option<Vec<u8>> {
    use std::ffi::{c_char, c_void};
    #[cfg_attr(target_os = "macos", link(name = "iconv"))]
    unsafe extern "C" {
        fn iconv_open(to: *const c_char, from: *const c_char) -> *mut c_void;
        fn iconv(cd: *mut c_void, src: *mut *const u8, n: *mut usize, dst: *mut *mut u8, m: *mut usize) -> usize;
        fn iconv_close(cd: *mut c_void) -> i32;
    }
    let mut out = vec![0; input.len().checked_mul(3)?];
    let (mut n, mut m) = (input.len(), out.len());
    // Both encodings are stateless. iconv advances the pointers within the supplied bounds.
    unsafe {
        let cd = iconv_open(to.as_ptr(), from.as_ptr());
        if cd as isize == -1 {
            return None;
        }
        let rc = iconv(cd, &mut input.as_ptr(), &mut n, &mut out.as_mut_ptr(), &mut m);
        iconv_close(cd);
        if rc != 0 || n != 0 {
            return None;
        }
    }
    out.truncate(out.len() - m);
    Some(out)
}
#[cfg(unix)]
fn gbk_decode(bytes: &[u8]) -> Option<String> {
    String::from_utf8(convert(bytes, c"UTF-8", c"GBK")?).ok()
}
#[cfg(unix)]
fn gbk_encode(text: &str) -> Option<Vec<u8>> {
    convert(text.as_bytes(), c"GBK", c"UTF-8")
}

/// Line diff in bounded time. The exact one takes time with the square of the change: 1 s for 4,000 rewritten
/// lines, minutes for a regenerated lock file. After the limit the rest is one coarse block, still a valid diff.
pub(crate) fn diff_lines<'a>(before: &'a str, after: &'a str) -> similar::TextDiff<'a, 'a, 'a, str> {
    similar::TextDiff::configure().timeout(std::time::Duration::from_millis(250)).diff_lines(before, after)
}

pub(crate) fn match_eol(original: &str, new: &str) -> String {
    if !original.contains('\n') {
        return new.to_owned();
    }
    let lf = new.replace("\r\n", "\n");
    let crlf = original.matches("\r\n").count();
    if crlf == 0 {
        return lf;
    }
    if crlf == original.matches('\n').count() {
        return lf.replace('\n', "\r\n");
    }
    // Align logical lines before restoring their individual terminators, so an
    // insertion does not shift every subsequent CRLF/LF choice.
    let before = original.replace("\r\n", "\n");
    let endings: Vec<_> = original.split_inclusive('\n').map(|s| s.ends_with("\r\n")).collect();
    let lines: Vec<_> = lf.split_inclusive('\n').collect();
    let mut out = String::with_capacity(new.len());
    for op in diff_lines(&before, &lf).ops() {
        let old = op.old_range();
        for (offset, index) in op.new_range().enumerate() {
            let line = lines[index];
            let source = (old.start + offset).min(old.end.saturating_sub(1));
            if line.ends_with('\n') && endings.get(source).copied().unwrap_or(false) {
                out.push_str(&line[..line.len() - 1]);
                out.push_str("\r\n");
            } else {
                out.push_str(line);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn new_text_gets_the_line_ends_of_the_old_one() {
        for (old, new, expected) in [
            ("a", "x\r\ny\n", "x\r\ny\n"),
            ("a\nb\n", "a\r\nc\r\n", "a\nc\n"),
            ("a\r\nb", "a\nb\nc", "a\r\nb\r\nc"),
            ("a\r\nb\nc\r\n", "a\nnew\nb\nc\n", "a\r\nnew\r\nb\nc\r\n"),
        ] {
            assert_eq!(super::match_eol(old, new), expected, "{old:?} -> {new:?}");
        }
    }
}
