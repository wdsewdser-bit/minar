use super::sessions::{claude_uuids, effort_declarable, family_ids, repo_authors};
use super::{beacon::beacon_root_of, checks::is_session_check, *};

#[test]
fn session_thinking_level_is_declared_as_effort_unless_placeholder() {
    for level in ["persistent", "max", "high", "none", "minimal"] {
        assert!(effort_declarable(level), "{level}");
    }
    for level in ["", "auto", "default", "unknown", "custom", "null", "n/a"] {
        assert!(!effort_declarable(level), "{level}");
    }
}

/// The smallest valid transcript of Claude: one input of the user and one assistant message.
const VALID_JSONL: &str = concat!(
    r#"{"type":"user","uuid":"u","sessionId":"s","timestamp":"2026-12-15T05:00:01.000Z","message":{"role":"user","content":"hi"}}"#,
    "\n",
    r#"{"type":"assistant","uuid":"a","sessionId":"s","timestamp":"2026-12-15T05:00:02.000Z","message":{"id":"m","model":"claude-x","usage":{"input_tokens":1,"output_tokens":1},"content":[{"type":"text","text":"ok"}]}}"#,
    "\n",
);

const FAKE_CLI: &str = r#"
import fs from 'node:fs';
import path from 'node:path';
const a = process.argv.slice(2);
const kit = path.resolve(path.dirname(process.argv[1]), '..');
const cfg = JSON.parse(fs.readFileSync(path.join(kit, 'fake.json'), 'utf8'));
const arg = (n) => { const i = a.indexOf(n); return i < 0 ? null : a[i + 1]; };
fs.appendFileSync(path.join(kit, 'calls.log'), a.join(' ') + '\n');
if (a[0] === 'init') {
  const { execFileSync } = await import('node:child_process');
  fs.mkdirSync('.makefun');
  fs.writeFileSync('.makefun/freshness.json', '{"beacon":true}\n');
  execFileSync('git', ['add', '-A']);
  execFileSync('git', ['-c', 'user.name=kit', '-c', 'user.email=k@k', '-c', 'commit.gpgsign=false', 'commit', '-q', '-m', 'beacon']);
} else if (a[0] === 'bundle') {
  if (cfg.hang) { await new Promise((r) => setTimeout(r, 30000)); }
  const sf = arg('--redact-secret-file');
  fs.writeFileSync(path.join(kit, 'seen-secrets.txt'), fs.readFileSync(sf));
  fs.writeFileSync(path.join(kit, 'seen-path.txt'), sf);
  fs.writeFileSync(arg('--out'), 'B');
  console.log('bundled SECRET-TRANSCRIPT-TEXT');
} else if (a[0] === 'check') {
  console.log(JSON.stringify(cfg.check));
  process.exit(cfg.check.ok ? 0 : 1);
} else if (a[0] === 'submit') {
  console.log(JSON.stringify({ submission_id: 'sub-123' }));
}
"#;

struct Fx {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    kit: PathBuf,
    cfg: DeliverConfig,
}

fn sh(dir: &Path, args: &[&str]) {
    let out = harness_process::command("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn fixture(check: Value, extra: impl FnOnce(&Path)) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let repo = root.join("work/repo");
    let kit = root.join("work/demo-kit");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(kit.join("cli")).unwrap();
    std::fs::write(kit.join("cli/makefun.mjs"), FAKE_CLI).unwrap();
    std::fs::write(kit.join("fake.json"), json!({ "check": check, "hang": false }).to_string()).unwrap();
    std::fs::create_dir_all(root.join("auto")).unwrap();
    std::fs::write(root.join("auto/makefun-keypair.json"), "[11,22,33,44,55,66,77,88,99]").unwrap();
    std::fs::write(repo.join("main.ts"), "console.log(1)\n").unwrap();
    sh(&repo, &["init", "-q"]);
    sh(&repo, &["add", "-A"]);
    sh(
        &repo,
        &["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"],
    );
    extra(&kit);
    let cfg = DeliverConfig {
        sessions: None,
        keypair: root.join("auto/makefun-keypair.json"),
        log_dir: root.join("auto/deliver-logs"),
        secrets: vec!["sk-provider-secret-value".to_owned()],
        timeout: Duration::from_secs(60),
        node: "node".to_owned(),
    };
    Fx { _tmp: tmp, repo, kit, cfg }
}

fn call(fx: &Fx, mode: &str) -> Value {
    let args = json!({ "competition": "demo-comp", "repo": fx.repo, "mode": mode, "title": "T" });
    deliver(&args, &fx.cfg, &|| false).unwrap()
}

fn ok_report() -> Value {
    json!({ "ok": true, "checks": [{ "check": "entrypoint", "status": "pass" }] })
}

fn mixed_report() -> Value {
    json!({ "ok": false, "checks": [
        { "check": "screenshot_caps", "status": "fail", "reason": "r", "fix": "Add a fourth screenshot under screenshots/." },
        { "check": "thinking_policy", "status": "fail", "reason": "r", "fix": "SESSION-FIX-TEXT rebuild thinking" },
        { "check": "transcripts_present", "status": "fail", "reason": "r", "fix": "SESSION-FIX-TEXT bundle again" },
        { "check": "license_osi", "status": "pass", "fix": null }
    ]})
}

#[test]
fn explicit_sessions_are_passed_with_no_discover_and_counted() {
    let mut fx = fixture(ok_report(), |_| {});
    fx.cfg.sessions = Some(SessionPlan {
        atif: vec![("minar-x.claude.atif.json".into(), "{}".into()), ("minar-y.atif.json".into(), "{}".into())],
        skipped: vec!["c: 非 Claude 通道，未包含".into()],
        effort: Some("high".into()),
        family_notes: vec!["家族 x：测试".into()],
        mcp_server: Some("harness=stdio:node /x/harness-tools.mjs".into()),
    });
    let v = call(&fx, "check");
    assert_eq!(v["ok"], true);
    assert_eq!(v["sessions_included"], 2);
    assert_eq!(v["sessions_skipped"], 1);
    let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
    let bundle = calls.lines().find(|l| l.starts_with("bundle ")).unwrap();
    assert!(
        bundle.contains("--no-discover")
            && bundle.contains("--session")
            && bundle.contains("--effort high")
            && bundle.contains("minar-x.claude.atif.json")
            && bundle.contains("minar-y.atif.json")
            && !bundle.contains(".jsonl")
            && bundle.contains("--mcp harness=stdio:node /x/harness-tools.mjs")
    );
    // Exported files are in a temporary directory, removed after use, and not in the log.
    let log0 = std::fs::read_to_string(v["log"].as_str().unwrap()).unwrap();
    assert!(!log0.contains("\"{}\""));
    let log = std::fs::read_to_string(v["log"].as_str().unwrap()).unwrap();
    assert!(log.contains("未包含"));
    // Without any session file bundle does not run: that counts as a failure of the session records.
    fx.cfg.sessions = Some(SessionPlan::default());
    let v = call(&fx, "check");
    assert_eq!(v["session_notice"], SESSION_MSG);
}

#[test]
fn hundreds_of_sessions_do_not_hit_the_command_line_limit() {
    let mut fx = fixture(ok_report(), |_| {});
    let atif = (0..600).map(|n| (format!("minar-{n:03}-{}.claude.atif.json", "x".repeat(40)), "{}".into())).collect();
    fx.cfg.sessions = Some(SessionPlan { atif, ..Default::default() });
    let v = call(&fx, "check");
    assert_eq!(v["ok"], true, "{v}");
    let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
    let bundle = calls.lines().find(|l| l.starts_with("bundle ")).unwrap();
    assert!(bundle.len() > 32_767);
    assert_eq!(bundle.matches("--session ").count(), 600);
}

#[test]
fn makefun_system_step_omits_missing_prompt_gap() {
    let mut fx = fixture(ok_report(), |_| {});
    let prompt =
        json!({"steps":[{"step_id":1,"source":"system","message":"real prompt","extra":{"system_prompt":true}}]});
    fx.cfg.sessions =
        Some(SessionPlan { atif: vec![("minar-s.atif.json".into(), prompt.to_string())], ..Default::default() });
    assert_eq!(call(&fx, "check")["ok"], true);
    let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
    assert!(!calls.lines().find(|l| l.starts_with("bundle ")).unwrap().contains("--gap system-prompt="));
    fx.cfg.sessions = Some(SessionPlan {
        atif: vec![("minar-s.atif.json".into(), json!({"steps":[]}).to_string())],
        ..Default::default()
    });
    assert_eq!(call(&fx, "check")["ok"], true);
    let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
    assert!(calls.lines().rev().find(|l| l.starts_with("bundle ")).unwrap().contains("--gap system-prompt="));
}

#[test]
fn family_and_claude_uuid_lookup() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE session(id TEXT, parent_session_id TEXT, current_thinking TEXT);
             CREATE TABLE meta(key TEXT PRIMARY KEY, value_json TEXT);
             INSERT INTO session VALUES('root',NULL,'high'),('kid',  'root','low'),('grand','kid','low'),('other',NULL,'low'),('codex-kid','root','low');
             INSERT INTO meta VALUES('provider_resume:claude-bridge:root','{\"native_ref\":\"aaaa-1111\"}'),
               ('provider_resume:claude-bridge:kid','{\"native_ref\":\"bbbb-2222\"}'),
               ('provider_resume:claude-bridge:grand','{\"native_ref\":\"cccc-3333\"}'),
               ('provider_resume:claude-bridge:other','{\"native_ref\":\"dddd-4444\"}');",
    )
    .unwrap();
    let mut fam = family_ids(&db, "grand").unwrap();
    fam.sort();
    assert_eq!(fam, vec!["codex-kid", "grand", "kid", "root"]);
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("projects/p1");
    std::fs::create_dir_all(&proj).unwrap();
    for u in ["aaaa-1111", "cccc-3333"] {
        std::fs::write(proj.join(format!("{u}.jsonl")), VALID_JSONL).unwrap();
    }
    let plan = plan_sessions(&db, dir.path(), "root", Some(dir.path()), None);
    assert_eq!(plan.atif.len(), 2);
    assert_eq!(plan.skipped.len(), 2); // the file of kid is missing, codex-kid is not Claude
    assert_eq!(plan.effort.as_deref(), Some("high"));
    assert!(plan.skipped.iter().any(|s| s.contains("codex-kid") && s.contains("未包含")));
}

#[test]
fn author_families_are_included_and_other_dirs_are_not() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE session(id TEXT, parent_session_id TEXT, current_thinking TEXT);
             CREATE TABLE meta(key TEXT PRIMARY KEY, value_json TEXT);
             CREATE TABLE event(gseq INTEGER PRIMARY KEY AUTOINCREMENT, stream_id TEXT, type TEXT, payload_json TEXT);
             INSERT INTO session VALUES('a',NULL,'high'),('a1','a','low'),('b',NULL,'high'),('c',NULL,'low'),('c1','c','low');
             INSERT INTO meta VALUES('provider_resume:claude-bridge:a','{\"native_ref\":\"aaaa-1\"}'),
               ('provider_resume:claude-bridge:a1','{\"native_ref\":\"aaaa-2\"}'),
               ('provider_resume:claude-bridge:b','{\"native_ref\":\"bbbb-1\"}'),
               ('provider_resume:claude-bridge:c','{\"native_ref\":\"cccc-1\"}'),
               ('provider_resume:claude-bridge:c1','{\"native_ref\":\"cccc-2\"}');
             INSERT INTO event(stream_id,type,payload_json) VALUES
               ('a1','file.change','{\"phase\":\"applied\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\"Comp/REPO/game/x.js\"}'),
               ('a1','file.change','{\"phase\":\"applied\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\"Comp\\\\repo\\\\game\\\\y.js\"}'),
               ('a1','file.change','{\"phase\":\"prepared\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\"Comp/repo/game/z.js\"}'),
               ('b','file.change','{\"phase\":\"applied\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\"Comp/repo/main.ts\"}'),
               ('c1','file.change','{\"phase\":\"applied\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\"Comp/repo-other/q.js\"}'),
               ('c','file.change','{\"phase\":\"applied\",\"workspace_id\":\"D:\\\\Make.fun\\\\W\",\"path_key\":\".tmp/scratch.js\"}');",
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("projects/p");
    std::fs::create_dir_all(&proj).unwrap();
    for u in ["aaaa-1", "aaaa-2", "bbbb-1", "cccc-1", "cccc-2"] {
        std::fs::write(proj.join(format!("{u}.jsonl")), VALID_JSONL).unwrap();
    }
    let repo = Path::new("d:/make.fun/w/comp/repo");
    let authors = repo_authors(&db, repo).unwrap();
    assert_eq!(authors, vec![("a1".to_owned(), 2), ("b".to_owned(), 1)]);
    let plan = plan_sessions(&db, dir.path(), "b", Some(dir.path()), Some(repo));
    let names: Vec<String> = plan.atif.iter().map(|(n, _)| n.clone()).collect();
    assert_eq!(names.len(), 3, "{names:?}");
    for n in ["minar-a.claude.atif.json", "minar-a1.claude.atif.json", "minar-b.claude.atif.json"] {
        assert!(names.contains(&n.to_owned()), "{n} missing");
    }
    assert!(!names.iter().any(|n| n.starts_with("minar-c")));
    assert!(plan.family_notes.iter().any(|n| n.contains("a1") && n.contains("2 个仓库文件")));
    assert!(plan.family_notes.iter().any(|n| n.contains("b 写过 1 个仓库文件")));
    // Without a repository only the family of the caller is included.
    let solo = plan_sessions(&db, dir.path(), "b", Some(dir.path()), None);
    assert_eq!(solo.atif.len(), 1);
}

#[test]
fn every_claude_window_of_a_session_is_exported_once() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        r#"CREATE TABLE session(id TEXT, parent_session_id TEXT, current_thinking TEXT);
             CREATE TABLE meta(key TEXT PRIMARY KEY, value_json TEXT);
             CREATE TABLE run(id TEXT, session_id TEXT, backend_id TEXT, started_at_ms INTEGER, ended_at_ms INTEGER);
             CREATE TABLE event(gseq INTEGER PRIMARY KEY AUTOINCREMENT, stream_id TEXT, seq INTEGER, type TEXT, run_id TEXT, payload_json TEXT);
             INSERT INTO session VALUES('s',NULL,'high'),('t',NULL,'high');
             INSERT INTO run VALUES('r1','s','claude-bridge',1,2);
             INSERT INTO meta VALUES('provider_resume:claude-bridge:s','{"native_ref":"cccc-3"}');
             INSERT INTO event(stream_id,seq,type,run_id,payload_json) VALUES
               ('s',1,'checkpoint.sealed','r1','{"backend_checkpoint_ref":"line-0"}'),
               ('s',2,'context.bridge_ledger','r1','{"native":"aaaa-1"}'),
               ('s',3,'context.bridge_handoff','r1','{"old_native_session":"bbbb-2","new_native_session":"cccc-3"}'),
               ('t',1,'context.bridge_ledger','r9','{"native":"dddd-4"}');"#,
    )
    .unwrap();
    assert_eq!(claude_uuids(&db, "s"), vec!["aaaa-1", "bbbb-2", "cccc-3"]);
    let dir = tempfile::tempdir().unwrap();
    let proj = dir.path().join("projects/p");
    std::fs::create_dir_all(&proj).unwrap();
    let turn = |n: &str, min: u32| {
        VALID_JSONL
            .replace(r#""uuid":"a""#, &format!(r#""uuid":"line-{n}""#))
            .replace(r#""id":"m""#, &format!(r#""id":"m{n}""#))
            .replace("T05:00", &format!("T05:{min:02}"))
    };
    std::fs::write(proj.join("eeee-0.jsonl"), turn("0", 0)).unwrap(); // only the sealed anchor knows it
    std::fs::write(proj.join("aaaa-1.jsonl"), turn("1", 1)).unwrap();
    std::fs::write(proj.join("bbbb-2.jsonl"), turn("2", 2)).unwrap();
    std::fs::write(proj.join("cccc-3.jsonl"), turn("2", 2) + &turn("3", 3)).unwrap(); // a fork: copies the history of the window before
    std::fs::write(proj.join("dddd-4.jsonl"), turn("4", 4).replace("hi", "quotes line-0")).unwrap(); // another session whose text quotes the anchor
    let plan = plan_sessions(&db, dir.path(), "s", Some(dir.path()), None);
    let ids: Vec<Vec<String>> = plan
        .atif
        .iter()
        .map(|(_, d)| {
            let v: Value = serde_json::from_str(d).unwrap();
            v["steps"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|s| s["source"] == "agent")
                .map(|s| s["extra"]["message_id"].as_str().unwrap().to_owned())
                .collect()
        })
        .collect();
    assert_eq!(ids, vec![vec!["m0"], vec!["m1"], vec!["m2"], vec!["m3"]]);
    let names: std::collections::HashSet<&String> = plan.atif.iter().map(|(n, _)| n).collect();
    assert_eq!(names.len(), 4);
    assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
    // A file of an old window that is gone is noted, never left out in silence.
    std::fs::remove_file(proj.join("aaaa-1.jsonl")).unwrap();
    let plan = plan_sessions(&db, dir.path(), "s", Some(dir.path()), None);
    assert_eq!(plan.atif.len(), 3);
    assert!(plan.skipped.iter().any(|s| s.contains("aaaa-1")));
}

#[test]
fn instruction_args_follow_what_the_workspace_really_holds() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(instruction_args(dir.path()), vec!["--instructions", "none"]);
    std::fs::write(dir.path().join("CLAUDE.md"), "x").unwrap();
    let a = instruction_args(dir.path());
    assert_eq!(a[0], "--context");
    assert!(a[1].ends_with("CLAUDE.md"));
    let other = tempfile::tempdir().unwrap();
    std::fs::create_dir(other.path().join(".claude")).unwrap();
    assert!(instruction_args(other.path()).is_empty());
}

#[test]
fn classify_separates_work_and_session_checks() {
    let c = classify_checks(&mixed_report());
    assert!(c.session_failed);
    assert_eq!(c.work.len(), 1);
    assert_eq!(c.work[0]["check"], "screenshot_caps");
    assert!(c.work[0]["fix"].as_str().unwrap().contains("fourth screenshot"));
    for id in ["thinking_x", "transcripts_present", "session_ids", "recording_missing", "bad_transcript_form"] {
        assert!(is_session_check(id), "{id}");
    }
    for id in ["play_link", "entry_size", "offline", "dossier_size"] {
        assert!(!is_session_check(id), "{id}");
    }
}

#[test]
fn classify_surfaces_kit_starter_entrypoint_as_work_check_without_leaking_raw_fix() {
    let report = json!({
        "checks": [
            {
                "check": "thinking_reproduces",
                "status": "fail",
                "reason": "the agent's own writing accounts for 5038 of 5051 counted lines (99.7%: 5038 authored, 0 copied, 6 pasted, 0 read, 7 absent; left out: 1 kit starter file as handed out); 7 of 5051 counted lines of text files are unwritten (0.1%: 7 absent, 0 read in files an import command brought in), at most 20% allowed; the entrypoint main.ts is not counted (kit): it is the kit's starter main.ts as handed out, byte for byte, so your agent wrote no line of it",
                "fix": "SECRET_KIT_INTERNAL_GUIDANCE_MUST_NOT_LEAK"
            }
        ]
    });
    let c = classify_checks(&report);
    assert!(!c.session_failed, "starter-only entrypoint issue should not trigger session_notice");
    assert_eq!(c.work.len(), 1);
    assert_eq!(c.work[0]["check"], "entrypoint_authored");
    let fix = c.work[0]["fix"].as_str().unwrap();
    assert!(fix.contains("main.ts"), "{fix}");
    assert!(!fix.contains("SECRET_KIT_INTERNAL_GUIDANCE_MUST_NOT_LEAK"), "raw kit fix must never leak");
}

#[test]
fn classify_keeps_session_failed_when_reproduces_share_also_fails() {
    let report = json!({
        "checks": [
            {
                "check": "thinking_reproduces",
                "status": "fail",
                "reason": "the agent's own writing accounts for 10 of 100 counted lines (10.0%: 10 authored), under the 50% required; the entrypoint main.ts is not counted (kit): it is the kit's starter main.ts",
                "fix": "INTERNAL_SHARE_FIX"
            }
        ]
    });
    let c = classify_checks(&report);
    assert!(c.session_failed);
    assert_eq!(c.work.len(), 1);
    assert_eq!(c.work[0]["check"], "entrypoint_authored");
    assert!(!c.work[0]["fix"].as_str().unwrap().contains("INTERNAL_SHARE_FIX"));
}

#[test]
fn classify_keeps_pure_share_failure_as_session_only() {
    let report = json!({
        "checks": [
            {
                "check": "thinking_reproduces",
                "status": "fail",
                "reason": "the agent's own writing accounts for 10 of 100 counted lines (10.0%), under the 50% required",
                "fix": "INTERNAL_ONLY"
            }
        ]
    });
    let c = classify_checks(&report);
    assert!(c.session_failed);
    assert!(c.work.is_empty());
}

#[test]
fn classify_names_unminified_vendored_library() {
    let report = |reason: &str| json!({ "checks": [{ "check": "thinking_reproduces", "status": "fail", "reason": reason, "fix": "INTERNAL" }] });
    // A real reason: the source of three.js lowers the share to 11.8%.
    let real = "the agent's own writing accounts for 5464 of 46161 counted lines (11.8%: 5464 authored, 0 copied, 0 pasted, 1 read, 40696 absent; left out: 1086 kit starter lines and 1 kit starter file as handed out), under the 30% required; 40690 of 46155 counted lines of text files are unwritten (88.1%: 40690 absent, 0 read in files an import command brought in), over the 40% allowed (10 or more unwritten lines), most in game/vendor/three/three.core.js (30883 absent), game/vendor/three/three.module.js (9660 absent), game/fonts/LilitaOne-OFL.txt (74 absent) and game/fonts/BarlowCondensed-OFL.txt (73 absent)";
    let c = classify_checks(&report(real));
    assert!(!c.session_failed);
    assert_eq!(c.work.len(), 1);
    assert_eq!(c.work[0]["check"], "vendored_library_not_minified");
    let fix = c.work[0]["fix"].as_str().unwrap();
    assert!(
        fix.contains("game/vendor/three/three.core.js") && fix.contains("three.module.js") && fix.contains("40543"),
        "{fix}"
    );
    assert!(!fix.contains("LilitaOne") && !fix.contains("INTERNAL"), "{fix}");

    // Still too low without the lines of the library: both hints are given.
    let c = classify_checks(&report(&real.replace("accounts for 5464 of", "accounts for 546 of")));
    assert!(c.session_failed);
    assert_eq!(c.work.len(), 1);

    // Minified files, own code and unsafe paths are no libraries that should be minified.
    for path in ["game/vendor/three/three.core.min.js", "game/src/three.core.js", "game/vendor/../x.js"] {
        let c = classify_checks(&report(
            &real
                .replace("game/vendor/three/three.core.js", path)
                .replace("game/vendor/three/three.module.js", "game/a.js"),
        ));
        assert!(c.session_failed && c.work.is_empty(), "{path}");
    }
}

#[test]
fn classify_surfaces_missing_entrypoint_and_rejects_unsafe_path() {
    let missing = json!({
        "checks": [{
            "check": "thinking_reproduces",
            "status": "fail",
            "reason": "the agent's own writing accounts for 100 of 100 counted lines (100.0%); the snapshot has no entrypoint (main.ts or main.js)",
            "fix": "INTERNAL_MISSING"
        }]
    });
    let c = classify_checks(&missing);
    assert!(!c.session_failed);
    assert_eq!(c.work.len(), 1);
    assert_eq!(c.work[0]["check"], "entrypoint_missing");

    let unsafe_path = json!({
        "checks": [{
            "check": "thinking_reproduces",
            "status": "fail",
            "reason": "the entrypoint ../secret.txt is not counted (kit): bad",
            "fix": "INTERNAL_UNSAFE"
        }]
    });
    let c2 = classify_checks(&unsafe_path);
    assert!(c2.session_failed);
    assert!(c2.work.is_empty());
}

#[test]
fn secret_lines_cover_keypair_and_known_keys() {
    let lines = assemble_secret_lines(
        Some(r#"{"secret":"abcdefghijkl","pub":"short"}"#),
        &["sk-provider-secret-value".into(), "tiny".into(), "abcdefghijkl".into()],
    );
    assert!(lines.contains(&"abcdefghijkl".to_owned()));
    assert!(lines.contains(&"sk-provider-secret-value".to_owned()));
    assert!(lines.iter().any(|l| l.starts_with('{') && l.contains("secret")));
    assert!(!lines.iter().any(|l| l == "tiny" || l == "short"));
    assert_eq!(lines.iter().filter(|l| *l == "abcdefghijkl").count(), 1);
}

fn gitout(dir: &Path, args: &[&str]) -> String {
    let out = harness_process::command("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn commit_file(repo: &Path, name: &str, body: &str) {
    std::fs::write(repo.join(name), body).unwrap();
    sh(repo, &["add", "-A"]);
    sh(
        repo,
        &["-c", "user.name=agent", "-c", "user.email=a@a", "-c", "commit.gpgsign=false", "commit", "-q", "-m", name],
    );
}

#[test]
fn missing_beacon_root_is_built_on_delivery_branch_and_reused() {
    let fx = fixture(ok_report(), |_| {});
    commit_file(&fx.repo, "a.txt", "a\n");
    let head = gitout(&fx.repo, &["rev-parse", "HEAD"]);
    let branch = gitout(&fx.repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let v = call(&fx, "check");
    assert_eq!(v["ok"], true, "{v}");
    let d1 = v["commit"].as_str().unwrap().to_owned();
    assert_ne!(d1, head);
    // The current branch and HEAD stay; the commit to hand in is on makefun/delivery, and its root is the beacon.
    assert_eq!(gitout(&fx.repo, &["rev-parse", "HEAD"]), head);
    assert_eq!(gitout(&fx.repo, &["rev-parse", "--abbrev-ref", "HEAD"]), branch);
    assert_eq!(gitout(&fx.repo, &["rev-parse", "makefun/delivery"]), d1);
    assert!(beacon_root_of(&fx.repo, &d1).is_some());
    // Except freshness.json every byte is the same.
    let diff = gitout(&fx.repo, &["diff", "--name-status", &head, &d1]);
    assert_eq!(diff, "A\t.makefun/freshness.json");
    assert_eq!(gitout(&fx.repo, &["log", "-1", "--format=%an", &d1]), "agent");
    let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
    assert!(calls.contains(&format!("--commit {d1}")));
    assert!(std::fs::read_to_string(fx.cfg.log_dir.read_dir().unwrap().next().unwrap().unwrap().path())
        .unwrap()
        .contains("created"));
    let beacon1 = beacon_root_of(&fx.repo, &d1).unwrap();
    // A new commit: the same beacon, only the new commit is replayed.
    commit_file(&fx.repo, "b.txt", "b\n");
    let v = call(&fx, "check");
    let d2 = v["commit"].as_str().unwrap().to_owned();
    assert_eq!(beacon_root_of(&fx.repo, &d2).unwrap(), beacon1);
    assert_eq!(gitout(&fx.repo, &["rev-parse", &format!("{d2}~1")]), d1);
    assert_eq!(calls.matches("init ").count(), 1);
    let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
    assert_eq!(calls.lines().filter(|l| l.starts_with("init ")).count(), 1);
}

#[test]
fn head_with_beacon_root_is_delivered_as_is() {
    let fx = fixture(ok_report(), |_| {});
    // Replaces the plain root of the fixture by a beacon root.
    sh(&fx.repo, &["checkout", "-q", "--orphan", "bc"]);
    sh(&fx.repo, &["rm", "-rfq", "."]);
    std::fs::create_dir_all(fx.repo.join(".makefun")).unwrap();
    std::fs::write(fx.repo.join(".makefun/freshness.json"), "{}\n").unwrap();
    sh(&fx.repo, &["add", "-A"]);
    sh(
        &fx.repo,
        &["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "beacon"],
    );
    commit_file(&fx.repo, "a.txt", "a\n");
    let head = gitout(&fx.repo, &["rev-parse", "HEAD"]);
    let v = call(&fx, "check");
    assert_eq!(v["commit"], head);
    assert!(gitout(&fx.repo, &["branch", "--list", "makefun/delivery"]).is_empty());
}

/// By hand: MAKEFUN_REAL_REPO, MAKEFUN_REAL_KIT, MAKEFUN_REAL_SLUG and MAKEFUN_REAL_KEYPAIR name real copies; runs only the beacon builder.
#[test]
#[ignore]
fn real_beacon_build() {
    let e = |k: &str| std::env::var(k).unwrap();
    let repo = PathBuf::from(e("MAKEFUN_REAL_REPO"));
    let kit = PathBuf::from(e("MAKEFUN_REAL_KIT"));
    let cfg = DeliverConfig {
        sessions: None,
        keypair: PathBuf::from(e("MAKEFUN_REAL_KEYPAIR")),
        log_dir: std::env::temp_dir(),
        secrets: vec![],
        timeout: Duration::from_secs(120),
        node: "node".to_owned(),
    };
    let head = git(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
    let r = ensure_beacon_delivery(
        &repo,
        &head,
        &kit.join("cli/makefun.mjs"),
        &e("MAKEFUN_REAL_SLUG"),
        &cfg,
        Instant::now() + cfg.timeout,
        &|| false,
    );
    println!("RESULT {r:?}");
    assert!(r.is_ok());
}

#[test]
fn dirty_workspace_is_rejected_without_running_kit() {
    let fx = fixture(ok_report(), |_| {});
    std::fs::write(fx.repo.join("main.ts"), "changed\n").unwrap();
    let v = call(&fx, "check");
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().unwrap().contains("git commit"));
    assert!(!fx.kit.join("calls.log").exists());
}

#[test]
fn check_mode_hides_session_fix_and_keeps_work_fix_and_cleans_secret_file() {
    let fx = fixture(mixed_report(), |_| {});
    let v = call(&fx, "check");
    let text = v.to_string();
    assert_eq!(v["ok"], false);
    assert_eq!(v["failed_checks"].as_array().unwrap().len(), 1);
    assert!(text.contains("fourth screenshot"));
    assert_eq!(v["session_notice"], SESSION_MSG);
    assert!(!text.contains("SESSION-FIX-TEXT") && !text.contains("SECRET-TRANSCRIPT-TEXT"));
    assert!(!text.contains("thinking_policy") && !text.contains("transcripts_present"));
    // The file of secrets: complete, and removed after use.
    let seen = std::fs::read_to_string(fx.kit.join("seen-secrets.txt")).unwrap();
    assert!(seen.contains("sk-provider-secret-value") && seen.contains("[11,22,33,44,55,66,77,88,99]"));
    let secret_path = std::fs::read_to_string(fx.kit.join("seen-path.txt")).unwrap();
    assert!(!Path::new(secret_path.trim()).exists());
    // The whole output is in the log, with the secrets masked.
    let log = std::fs::read_to_string(v["log"].as_str().unwrap()).unwrap();
    assert!(log.contains("SESSION-FIX-TEXT") && log.contains("SECRET-TRANSCRIPT-TEXT"));
    // A check does not submit.
    let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
    assert!(calls.contains("bundle") && calls.contains("check") && !calls.contains("submit"));
}

#[test]
fn submit_runs_only_after_passing_check() {
    let fx = fixture(mixed_report(), |_| {});
    let v = call(&fx, "submit");
    assert_eq!(v["ok"], false);
    assert!(!std::fs::read_to_string(fx.kit.join("calls.log")).unwrap().contains("submit "));

    let fx = fixture(ok_report(), |_| {});
    let v = call(&fx, "submit");
    assert_eq!(v["ok"], true);
    assert_eq!(v["submission_id"], "sub-123");
    assert_eq!(v["commit"].as_str().unwrap().len(), 40);
    let calls = std::fs::read_to_string(fx.kit.join("calls.log")).unwrap();
    let submit = calls.lines().find(|l| l.starts_with("submit ")).unwrap();
    for part in ["--competition demo-comp", "--source", "--commit", "--bundle", "--keypair", "--kit", "--title T"] {
        assert!(submit.contains(part), "{part} missing in {submit}");
    }
    assert!(!submit.contains("--redact-secret"), "submit with --bundle must not pass redaction flags: {submit}");
}

#[test]
fn strict_competition_is_handed_to_a_human() {
    let fx = fixture(ok_report(), |kit| {
        std::fs::write(kit.join("competition.yaml"), "rules:\n  strict_transcripts: true\n").unwrap()
    });
    let v = call(&fx, "submit");
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"], STRICT_MSG);
    assert!(!fx.kit.join("calls.log").exists());
}

#[test]
fn timeout_kills_the_subprocess_and_fails() {
    let mut fx = fixture(ok_report(), |_| {});
    std::fs::write(fx.kit.join("fake.json"), json!({ "check": ok_report(), "hang": true }).to_string()).unwrap();
    fx.cfg.timeout = Duration::from_secs(1);
    let started = Instant::now();
    let v = call(&fx, "check");
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(v["ok"], false);
    assert!(v["error"].as_str().unwrap().contains("超时"));
}
/// By hand: classifies the output of check --json of the real kit; prints only id:status and the class.
#[test]
#[ignore]
fn real_report_classification() {
    let Ok(p) = std::env::var("MAKEFUN_REAL_REPORT") else { return };
    let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
    for c in v["checks"].as_array().unwrap() {
        println!("CHK {}:{}", c["check"].as_str().unwrap(), c["status"].as_str().unwrap());
    }
    let c = classify_checks(&v);
    println!(
        "CLS work={:?} session_failed={}",
        c.work.iter().map(|w| w["check"].as_str().unwrap().to_owned()).collect::<Vec<_>>(),
        c.session_failed
    );
}

/// By hand: MAKEFUN_REAL_REPO=<repo> cargo test real_kit_check -- --ignored --nocapture (only checks, never submits).
#[test]
#[ignore]
fn real_kit_check() {
    let Ok(repo) = std::env::var("MAKEFUN_REAL_REPO") else { return };
    let slug = std::env::var("MAKEFUN_REAL_SLUG").unwrap();
    // The test process has no build version: give it the commit that runs in production, or the kit refuses "unknown".
    if let Ok(commit) = std::env::var("MAKEFUN_REAL_COMMIT") {
        harness_server_core::error::set_backend_build_commit(Box::leak(commit.into_boxed_str()));
    }
    let mut cfg = DeliverConfig::production(Path::new(&repo), Vec::new());
    if let Ok(db) = std::env::var("MAKEFUN_REAL_DB") {
        // As a real Minar session: MAKEFUN_REAL_DB=<harness sqlite>, MAKEFUN_REAL_SESSION=<session id>.
        let conn = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        // The live server writes the same WAL database; wait instead of reading a busy error as None.
        conn.busy_timeout(Duration::from_secs(10)).unwrap();
        let sid = std::env::var("MAKEFUN_REAL_SESSION").unwrap();
        let dir = harness_providers::claude_bridge::resolve_claude_config_dir(None);
        let root = PathBuf::from(std::env::var("MAKEFUN_REAL_DATA").unwrap());
        let mut plan = plan_sessions(
            &conn,
            &root,
            &sid,
            dir.as_deref(),
            Some(Path::new(&std::env::var("MAKEFUN_REAL_PLAN_REPO").unwrap_or_else(|_| repo.clone()))),
        );
        for n in plan.family_notes.iter().chain(&plan.skipped) {
            println!("NOTE {n}");
        }
        plan.mcp_server = harness_providers::agy_bridge::default_mcp_server_script().map(|s| {
            let node_bin = harness_providers::claude_bridge::resolve_node_bin(None);
            let node = harness_process::path_for_node(&node_bin);
            format!("harness=stdio:{} {}", node.to_string_lossy(), harness_process::path_for_node(&s).to_string_lossy())
        });
        println!("MCP {:?}", plan.mcp_server);
        println!("PLAN jsonl={} atif={} skipped={} effort={:?}", 0, plan.atif.len(), plan.skipped.len(), plan.effort);
        if let Ok(dump) = std::env::var("MAKEFUN_REAL_DUMP") {
            for (name, doc) in &plan.atif {
                std::fs::write(Path::new(&dump).join(name), doc).unwrap();
            }
        }
        cfg.sessions = Some(plan);
    }
    let mut args = json!({ "competition": slug, "repo": repo, "mode": "check" });
    if let Ok(kit) = std::env::var("MAKEFUN_REAL_KIT") {
        args["kit"] = json!(kit);
    }
    let v = deliver(&args, &cfg, &|| false).unwrap();
    println!("RESULT {}", v);
    if let Some(log) = v["log"].as_str().and_then(|p| std::fs::read_to_string(p).ok()) {
        for l in log.lines().filter(|l| l.contains("the agent's own writing accounts for")) {
            println!("AUTHORED {}", l.trim());
        }
    }
}
