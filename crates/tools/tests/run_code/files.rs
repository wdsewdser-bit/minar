//! The file tools as a script sees them.

use std::fs;
use std::sync::{Arc, Mutex};

use harness_tools::{BatchOptions, CancelToken, RunCodeConfig, RunCodeHost, RunCodeRunner, ToolsError};

use super::support::{new_gateway_harness, RecordingHost};

#[cfg(unix)]
fn write_executable_script(path: &std::path::Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn gateway_ipc_read_grep_glob_edit_write_and_boundaries() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    let outside_path = ws.parent().unwrap().join("outside.txt");
    fs::write(
        &outside_path,
        "FORBIDDEN
",
    )
    .unwrap();
    fs::write(
        ws.join("alpha.txt"),
        "line1
line2
line3
",
    )
    .unwrap();

    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    gw.begin_batch(BatchOptions::default()).unwrap();
    let out = runner
        .exec(
            "gw-1",
            r#"
                const r = await h.read("alpha.txt");
                const e = await h.edit("alpha.txt", [
                    { start: 2, end: 2, old_anchor: "line2", new_text: "line2-edited" }
                ], { expected_rev: r.rev_short });
                const w = await h.write("sub/beta.txt", "hello-beta\n");
                const g = await h.grep("line2-edited");
                const gl = await h.glob("**/*.txt");
                let escaped = null;
                try {
                    await h.read("../outside.txt");
                } catch (err) {
                    escaped = err.code;
                }
                let stale = null;
                try {
                    await h.edit("alpha.txt", [
                        { start: 1, end: 1, old_anchor: "line1", new_text: "x" }
                    ], { expected_rev: r.rev_short });
                } catch (err) {
                    stale = err.code;
                }
                return {
                    beforeContent: r.content,
                    afterRev: e.after_rev_short,
                    writtenPath: w.path,
                    grepTotal: g.returned_count,
                    globFiles: gl.files,
                    escaped,
                    stale,
                };
            "#,
            None,
            None,
            &mut gw,
        )
        .unwrap();
    let report = gw.commit_batch().unwrap();
    assert!(out.ok, "unexpected failure: {:?}", out.error);
    assert_eq!(out.value["grepTotal"], 1);
    assert_eq!(out.value["escaped"], "PATH_ESCAPE");
    assert_eq!(out.value["stale"], "STALE_REVISION");
    let glob_files = out.value["globFiles"].as_array().unwrap();
    assert!(glob_files.iter().any(|v| v == "alpha.txt"));
    assert!(glob_files.iter().any(|v| v == "sub/beta.txt"));
    assert_eq!(report.changes.len(), 2);
    assert_eq!(
        fs::read_to_string(ws.join("alpha.txt")).unwrap(),
        "line1
line2-edited
line3
"
    );
    assert_eq!(
        fs::read_to_string(ws.join("sub/beta.txt")).unwrap(),
        "hello-beta
"
    );
}

#[cfg(unix)]
#[test]
fn unix_run_code_edit_preserves_executable_mode() {
    use std::os::unix::fs::PermissionsExt;

    let (_dir, ws, mut gw) = new_gateway_harness();
    let path = ws.join("script.sh");
    write_executable_script(&path, "#!/bin/sh\nprintf 'before'\n");

    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    gw.begin_batch(BatchOptions::default()).unwrap();
    let out = runner
        .exec(
            "unix-mode-edit",
            r#"
                const script = await h.read("script.sh");
                return await h.edit("script.sh", [
                    { start: 2, end: 2, old_anchor: "before", new_text: "after" }
                ], { expected_rev: script.rev_short });
            "#,
            None,
            None,
            &mut gw,
        )
        .unwrap();
    assert!(out.ok, "{:?}", out.error);
    let report = gw.commit_batch().unwrap();
    assert_eq!(report.changes.len(), 1);
    assert!(!report.changes[0].is_unchanged());
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o755);
    let output = std::process::Command::new(&path).output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"after");

    assert!(gw.rollback_committed_batch(report.batch_id).unwrap().all_restored);
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o755);
    assert_eq!(fs::read_to_string(&path).unwrap(), "#!/bin/sh\nprintf 'before'\n");
}

#[cfg(unix)]
#[test]
fn unix_run_code_write_keeps_private_mode_and_new_file_defaults() {
    use std::os::unix::fs::PermissionsExt;

    let (_dir, ws, mut gw) = new_gateway_harness();
    let path = ws.join("private.txt");
    fs::write(&path, "before").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let default = ws.join("default.txt");
    fs::write(&default, "control").unwrap();

    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    gw.begin_batch(BatchOptions::default()).unwrap();
    let out = runner
        .exec(
            "unix-mode-write",
            r#"
                const file = await h.read("private.txt");
                await h.write("private.txt", "after", { expected_rev: file.rev_short });
                await h.write("new.txt", "new");
            "#,
            None,
            None,
            &mut gw,
        )
        .unwrap();
    assert!(out.ok, "{:?}", out.error);
    assert_eq!(gw.commit_batch().unwrap().changes.len(), 2);
    assert_eq!(fs::read_to_string(&path).unwrap(), "after");
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o600);
    assert_eq!(fs::metadata(ws.join("new.txt")).unwrap().permissions(), fs::metadata(default).unwrap().permissions());
}

#[cfg(unix)]
#[test]
fn unix_run_code_unchanged_edit_does_not_replace_or_chmod_the_file() {
    use std::os::unix::fs::MetadataExt;

    let (_dir, ws, mut gw) = new_gateway_harness();
    let path = ws.join("script.sh");
    write_executable_script(&path, "#!/bin/sh\nprintf 'same'\n");
    let stamp = |path: &std::path::Path| {
        let meta = fs::metadata(path).unwrap();
        (meta.ino(), meta.mode(), meta.modified().unwrap(), meta.ctime(), meta.ctime_nsec())
    };
    let before = stamp(&path);

    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    gw.begin_batch(BatchOptions::default()).unwrap();
    let out = runner
        .exec(
            "unix-mode-noop",
            r#"
                const script = await h.read("script.sh");
                return await h.edit("script.sh", [
                    { start: 2, end: 2, old_anchor: "same", new_text: "same" }
                ], { expected_rev: script.rev_short });
            "#,
            None,
            None,
            &mut gw,
        )
        .unwrap();
    assert!(out.ok, "{:?}", out.error);
    let report = gw.commit_batch().unwrap();
    assert_eq!(report.changes.len(), 1);
    assert!(report.changes[0].is_unchanged());
    assert_eq!(stamp(&path), before);

    assert!(gw.rollback_committed_batch(report.batch_id).unwrap().all_restored);
    assert_eq!(stamp(&path), before);
}

#[test]
fn permission_denied_from_gateway_propagates_to_js_and_blocks_write() {
    let (_dir, ws, mut gw) = new_gateway_harness();
    fs::write(
        ws.join("keep.txt"),
        "ORIGINAL
",
    )
    .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut host = RecordingHost { inner: &mut gw, calls: Arc::clone(&calls), deny_mutations: true };
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());

    let out = runner
        .exec(
            "perm-1",
            r#"
                const r = await h.read("keep.txt");
                await h.write("blocked.txt", "forbidden", { force: true });
                return r.content;
            "#,
            None,
            None,
            &mut host,
        )
        .unwrap();
    assert!(!out.ok);
    let err = out.error.unwrap();
    assert_eq!(err.code, "PERMISSION_DENIED");
    assert!(err.message.contains("PERMISSION_DENIED"));
    assert!(!ws.join("blocked.txt").exists());
}

#[test]
fn read_many_returns_canonical_reads_in_order_and_never_writes() {
    let (_dir, root, mut gateway) = new_gateway_harness();
    let a = "a\r\n中文\r\nend";
    let b = "pub fn answer() {}\n";
    fs::write(root.join("a"), a).unwrap();
    fs::write(root.join("b.rs"), b).unwrap();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    gateway.begin_batch(BatchOptions::default()).unwrap();
    let ordinary = runner.exec("serial", r#"
        const rows = await Promise.all([h.read('b.rs',{outline_only:true}), h.read('a',{start:2,end:2}), h.read('b.rs')]);
        return {rows,raw:rows[1].content};
    "#, None, None, &mut gateway).unwrap();
    let many = runner
        .exec(
            "many",
            r#"
        const rows = await h.read_many([{path:'b.rs',outline_only:true}, {path:'a',start:2,end:2}, 'b.rs']);
        return {rows,raw:rows[1].content};
    "#,
            None,
            None,
            &mut gateway,
        )
        .unwrap();
    assert!(ordinary.ok && many.ok, "{ordinary:?} {many:?}");
    assert_eq!(many.value, ordinary.value);
    assert_eq!(many.value["raw"], "中文\r\n");
    assert_eq!(many.value["rows"][1]["numbered_content"], "2: 中文");
    assert!(many.value["rows"][1].get("content").is_none());

    let bad = runner
        .exec(
            "bad",
            r#"
        await h.read_many(['a',{path:'b.rs',content:'not a write'}]);
        await h.write('never-created','not reached');
    "#,
            None,
            None,
            &mut gateway,
        )
        .unwrap();
    assert!(!bad.ok);
    assert_eq!(bad.error.unwrap().code, "INVALID_ARGUMENT");
    assert!(!root.join("never-created").exists());

    let cancelled = CancelToken::new();
    cancelled.cancel();
    let err = RunCodeHost::call_tool(
        &mut gateway,
        "h.read_many",
        serde_json::json!({"reads":[{"path":"a"},{"path":"b.rs"}]}),
        Some(cancelled),
    )
    .unwrap_err();
    assert!(matches!(err, ToolsError::Cancelled(_)));
    assert_eq!(fs::read_to_string(root.join("a")).unwrap(), a);
    assert_eq!(fs::read_to_string(root.join("b.rs")).unwrap(), b);
    assert!(gateway.commit_batch().unwrap().changes.is_empty());
}

#[test]
#[ignore = "offline warm-runner comparison; not a latency gate"]
fn read_many_compare_native_file_elapsed() {
    let (_dir, root, mut gateway) = new_gateway_harness();
    let mut runner = RunCodeRunner::new(RunCodeConfig::default());
    let files = (0..6).map(|i| format!("source-{i}.txt")).collect::<Vec<_>>();
    for name in &files {
        fs::write(root.join(name), format!("{name}\n{}", format!("{}\n", "x".repeat(100)).repeat(5000))).unwrap();
    }
    let prefix = format!("const files = {}; ", serde_json::to_string(&files).unwrap());
    let scripts = [
        "const rows = await Promise.all(files.map(p=>h.read(p,{start:1,end:3})));",
        "const rows = await h.read_many(files.map(path=>({path,start:1,end:3})));",
    ]
    .map(|script| format!("{prefix}{script} return rows.map(r=>[r.blake3,r.content]);"));
    let mut samples = [Vec::new(), Vec::new()];
    let mut expected = None;
    for round in 0..12 {
        for index in [round % 2, 1 - round % 2] {
            let start = std::time::Instant::now();
            let r =
                runner.exec(&format!("compare-{round}-{index}"), &scripts[index], None, None, &mut gateway).unwrap();
            let micros = start.elapsed().as_micros();
            assert!(r.ok, "{r:?}");
            assert_eq!(expected.get_or_insert_with(|| r.value.clone()), &r.value);
            if round != 0 {
                samples[index].push(micros);
            }
        }
    }
    for v in &mut samples {
        v.sort_unstable();
    }
    eprintln!(
        "warm file fixture median: Promise.all={} us read_many={} us; n={} each",
        samples[0][5],
        samples[1][5],
        samples[0].len()
    );
}
