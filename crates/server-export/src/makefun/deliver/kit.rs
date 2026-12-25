//! The kit of a competition: where it is, and running one of its commands.

use super::*;

pub(super) fn find_auto_dir(repo: &Path) -> PathBuf {
    if let Ok(dir) = std::env::var("MAKEFUN_AUTO_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    for dir in repo.ancestors().skip(1) {
        let cand = dir.join(".auto");
        if cand.join("makefun-keypair.json").is_file() {
            return cand;
        }
    }
    match harness_process::harness_home() {
        Some(home) => home.join("makefun").join(".auto"),
        None => repo.parent().unwrap_or(repo).join(".auto"),
    }
}

pub(super) fn discover_kit(repo: &Path) -> Option<PathBuf> {
    for dir in repo.ancestors().skip(1).take(3) {
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        let mut names: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        names.sort();
        for p in names {
            let is_kit = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with("-kit") || n == "kit");
            if is_kit && p.join("cli/makefun.mjs").is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub(super) fn is_strict(kit: &Path) -> bool {
    std::fs::read_to_string(kit.join("competition.yaml")).is_ok_and(|text| {
        text.lines().any(|l| {
            let l = l.trim();
            l.strip_prefix("strict_transcripts:")
                .is_some_and(|v| v.split('#').next().unwrap_or("").trim().eq_ignore_ascii_case("true"))
        })
    })
}

pub(super) struct StepOut {
    pub(super) code: Option<i32>,
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) timed_out: bool,
    pub(super) cancelled: bool,
}

pub(super) fn run_step(
    program: &str,
    args: &[String],
    cwd: &Path,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<StepOut> {
    let mut child = harness_process::command(program)
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = out.read_to_end(&mut b);
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = err.read_to_end(&mut b);
        b
    });
    let (mut timed_out, mut was_cancelled) = (false, false);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if cancelled() {
            was_cancelled = true;
        } else if Instant::now() >= deadline {
            timed_out = true;
        }
        if timed_out || was_cancelled {
            harness_process::kill_process_tree(child.id());
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let stdout = String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&t_err.join().unwrap_or_default()).into_owned();
    Ok(StepOut { code: status.and_then(|s| s.code()), stdout, stderr, timed_out, cancelled: was_cancelled })
}
