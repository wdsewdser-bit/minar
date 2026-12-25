//! The lines the kit has to redact, in a file that is deleted with its directory.

use super::*;

/// A new directory that goes away with the value, the secret file and the bundle included. Only its owner can read it.
pub(super) fn unique_temp_dir() -> std::io::Result<TempDir> {
    let mut dir = tempfile::Builder::new();
    dir.prefix("minar-makefun-deliver-");
    #[cfg(unix)]
    dir.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    dir.tempdir()
}

/// One value per line (the format of the kit's --redact-secret-file): no duplicates, no very short values, a value with line breaks becomes
/// several lines.
pub(super) fn assemble_secret_lines(keypair_text: Option<&str>, extra: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        for l in s.lines() {
            let l = l.trim();
            if l.len() >= 8 && !lines.iter().any(|x| x == l) {
                lines.push(l.to_owned());
            }
        }
    };
    if let Some(text) = keypair_text {
        match serde_json::from_str::<Value>(text) {
            Ok(v) => {
                push(&v.to_string());
                fn leaves(v: &Value, out: &mut Vec<String>) {
                    match v {
                        Value::String(s) => out.push(s.clone()),
                        Value::Array(a) => a.iter().for_each(|x| leaves(x, out)),
                        Value::Object(o) => o.values().for_each(|x| leaves(x, out)),
                        _ => {}
                    }
                }
                let mut strs = Vec::new();
                leaves(&v, &mut strs);
                strs.iter().for_each(|s| push(s));
            }
            Err(_) => push(text),
        }
    }
    extra.iter().for_each(|s| push(s));
    lines
}

pub(super) fn write_secret_file(path: &Path, lines: &[String]) -> std::io::Result<()> {
    std::fs::write(path, lines.join("\n") + "\n")
}
