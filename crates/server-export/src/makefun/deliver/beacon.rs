//! The root commit with a fresh beacon that a delivery needs, on a branch of its own.

use super::*;

pub(super) fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = harness_process::command("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("git failed to start: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub(super) const DELIVERY_BRANCH: &str = "makefun/delivery";
pub(super) const BEACON_FILE: &str = ".makefun/freshness.json";

pub(super) fn git_env(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
    let mut c = harness_process::command("git");
    c.arg("-C").arg(repo).args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.output().map_err(|e| format!("git failed to start: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The root commit of rev's history if it is a beacon root (tree holds only .makefun/freshness.json).
pub(super) fn beacon_root_of(repo: &Path, rev: &str) -> Option<String> {
    let roots = git(repo, &["rev-list", "--max-parents=0", rev]).ok()?;
    roots
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .find(|root| {
            git(repo, &["ls-tree", "-r", "--name-only", root])
                .is_ok_and(|t| t.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>() == [BEACON_FILE])
        })
        .map(str::to_owned)
}

/// Makes sure that the commit to hand in stands on a beacon root. Without one, init of the kit makes it, and the history of HEAD is replayed
/// tree by tree onto the branch makefun/delivery; only .makefun/freshness.json is added.
/// Only plumbing commands and a temporary index file are used: the current branch, the index and the working tree stay as they are.
/// Returns (commit to hand in, note for the log).
pub(super) fn ensure_beacon_delivery(
    repo: &Path,
    head: &str,
    kit_cli: &Path,
    slug: &str,
    cfg: &DeliverConfig,
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<(String, String), String> {
    if beacon_root_of(repo, head).is_some() {
        return Ok((head.to_owned(), "HEAD history already has a beacon root; delivering HEAD".to_owned()));
    }
    let branch_ref = format!("refs/heads/{DELIVERY_BRANCH}");
    let existing = git(repo, &["rev-parse", "--verify", "-q", &branch_ref]).ok().map(|s| s.trim().to_owned());
    let reused = existing.as_deref().and_then(|b| beacon_root_of(repo, b));
    let (beacon, created) = match reused {
        Some(b) => (b, false),
        None => {
            let tmp = unique_temp_dir().map_err(|e| format!("无法创建临时目录：{e}"))?;
            git(tmp.path(), &["init", "-q", "-b", "main"])?;
            let argv: Vec<String> = vec![
                kit_cli.to_string_lossy().into_owned(),
                "init".into(),
                "--competition".into(),
                slug.to_owned(),
                "--license".into(),
                "MIT".into(),
                "--keypair".into(),
                cfg.keypair.to_string_lossy().into_owned(),
            ];
            let out = run_step(&cfg.node, &argv, tmp.path(), deadline, cancelled)
                .map_err(|e| format!("无法启动 node：{e}"))?;
            if out.timed_out {
                return Err(format!("init 超时（合计上限 {} 秒），已终止", cfg.timeout.as_secs()));
            }
            if out.cancelled {
                return Err("init 被取消，已终止".to_owned());
            }
            if out.code != Some(0) {
                return Err(format!("kit init 失败：{}{}", out.stdout.trim(), out.stderr.trim()));
            }
            // init commits the beacon root first and LICENSE on top of it. Only the first root commit is the beacon; the LICENSE commit is dropped,
            // because the history of the work has its own.
            git(repo, &["fetch", "-q", &tmp.path().to_string_lossy(), "HEAD"])?;
            let sha = git(tmp.path(), &["rev-list", "--max-parents=0", "HEAD"])?
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_owned();
            if beacon_root_of(repo, &sha).as_deref() != Some(sha.as_str()) {
                return Err("kit init 产生的提交不是 beacon 根".to_owned());
            }
            (sha, true)
        }
    };
    let beacon_blob = git(repo, &["rev-parse", &format!("{beacon}:{BEACON_FILE}")])?.trim().to_owned();
    let beacon_time: i64 = git(repo, &["log", "-1", "--format=%ct", &beacon])?.trim().parse().unwrap_or(0);
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let commit_time = format!("{} +0000", now.max(beacon_time + 1));
    let prefix = &beacon[..beacon.len().min(12)];
    let map_ref = |orig: &str| format!("refs/makefun/map/{prefix}/{orig}");
    let index_tmp = unique_temp_dir().map_err(|e| format!("无法创建临时目录：{e}"))?;
    let index_file = index_tmp.path().join("index");
    let index_s = index_file.to_string_lossy().into_owned();
    let order = git(repo, &["rev-list", "--reverse", "--topo-order", head])?;
    let mut mapped = 0usize;
    let mut made = 0usize;
    for orig in order.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if git(repo, &["rev-parse", "--verify", "-q", &map_ref(orig)]).is_ok() {
            mapped += 1;
            continue;
        }
        let meta = git(repo, &["log", "-1", "--format=%P%n%an%n%ae%n%aI%n%cn%n%ce", orig])?;
        let mut ml = meta.lines();
        let parents: Vec<String> = ml.next().unwrap_or("").split_whitespace().map(str::to_owned).collect();
        let (an, ae, ad, cn, ce) = (
            ml.next().unwrap_or(""),
            ml.next().unwrap_or(""),
            ml.next().unwrap_or(""),
            ml.next().unwrap_or(""),
            ml.next().unwrap_or(""),
        );
        let msg = git(repo, &["log", "-1", "--format=%B", orig])?;
        let envs = [("GIT_INDEX_FILE", index_s.as_str())];
        git_env(repo, &["read-tree", orig], &envs)?;
        git_env(
            repo,
            &["update-index", "--add", "--cacheinfo", &format!("100644,{beacon_blob},{BEACON_FILE}")],
            &envs,
        )?;
        let tree = git_env(repo, &["write-tree"], &envs)?.trim().to_owned();
        let mut args: Vec<String> = vec!["commit-tree".into(), tree];
        if parents.is_empty() {
            args.extend(["-p".into(), beacon.clone()]);
        }
        for p in &parents {
            let np = git(repo, &["rev-parse", &map_ref(p)])?.trim().to_owned();
            args.extend(["-p".into(), np]);
        }
        args.extend(["-m".into(), msg.trim_end().to_owned()]);
        let argr: Vec<&str> = args.iter().map(String::as_str).collect();
        let new = git_env(
            repo,
            &argr,
            &[
                ("GIT_AUTHOR_NAME", an),
                ("GIT_AUTHOR_EMAIL", ae),
                ("GIT_AUTHOR_DATE", ad),
                ("GIT_COMMITTER_NAME", cn),
                ("GIT_COMMITTER_EMAIL", ce),
                ("GIT_COMMITTER_DATE", &commit_time),
            ],
        )?
        .trim()
        .to_owned();
        git(repo, &["update-ref", &map_ref(orig), &new])?;
        made += 1;
    }
    let tip = git(repo, &["rev-parse", &map_ref(head)])?.trim().to_owned();
    git(repo, &["update-ref", &branch_ref, &tip])?;
    let note = format!(
        "beacon root {} {} ({}); replayed {made} new commit(s), {mapped} already mapped; delivered {tip} on {DELIVERY_BRANCH} (HEAD was {head})",
        beacon,
        if created { "created" } else { "reused" },
        BEACON_FILE
    );
    Ok((tip, note))
}
