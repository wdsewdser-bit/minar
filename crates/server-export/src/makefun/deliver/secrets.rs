//! The lines the kit has to redact, in a file that is deleted with its directory.

use super::*;

/// 临时目录守卫：Drop 时连同 secret 文件和 bundle 一起删除。
/// Temp dir guard: removed on drop, secret file and bundle included.
pub(super) struct TempDir(pub(super) PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn unique_temp_dir() -> std::io::Result<TempDir> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("minar-makefun-deliver-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(TempDir(dir))
}

/// 一行一个值（kit 的 --redact-secret-file 格式）：去重，丢掉过短值，值内换行拆成多行。
/// One value per line (the kit's --redact-secret-file format).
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
