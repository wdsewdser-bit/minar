//! Which paths belong to the workspace, also through links and in the forms of Windows.

use std::fs;
use std::path::{Path, PathBuf};

use harness_tools::{resolve_workspace_path, GrepOptions, ReadOptions, ToolGateway, ToolsError, WriteOptions};
use harness_types::{HarnessFeatures, RejectionCode};

use super::support::TestFixture;

/// A link to a directory; a junction where Windows allows no symbolic link.
fn link_dir(link: &Path, target: &Path) -> Result<(), String> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link).map_err(|e| e.to_string());
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(target, link).or_else(|_| link_dir_as_junction(link, target))
}

/// Unlike a symbolic link, a junction needs no privilege, so it is the more frequent of the two.
fn link_dir_as_junction(link: &Path, target: &Path) -> Result<(), String> {
    #[cfg(unix)]
    return link_dir(link, target);
    #[cfg(windows)]
    {
        let output = harness_process::command("cmd")
            .args(["/C", "mklink", "/J", &link.to_string_lossy(), &target.to_string_lossy()])
            .output()
            .map_err(|e| e.to_string())?;
        output.status.success().then_some(()).ok_or_else(|| String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

#[test]
fn path_escape_and_workspace_locked_are_rejected() {
    let fx = TestFixture::new();
    fx.seed_file("src/lib.rs", b"pub fn ok() {}\n");

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());

    let esc = gw.read("../outside.txt", ReadOptions::default()).expect_err("path traversal must fail");
    assert!(matches!(esc, ToolsError::PathEscape { .. }));

    // Simulate another active write lease holding workspace lock -> WORKSPACE_LOCKED.
    let lock_handle = gw.write_lock();
    let _held = lock_handle.lock().expect("acquire external lock");
    let locked_err = gw
        .write("src/other.rs", "x", WriteOptions::default())
        .expect_err("concurrent write under active lease must fail");
    assert_eq!(locked_err.rejection_code(), Some(RejectionCode::WorkspaceLocked));
}

// PATH_ESCAPE message carries workspace root and a hint; variant unchanged.
#[test]
fn path_escape_message_has_workspace_root_and_hint() {
    let fx = TestFixture::new();
    let store = fx.open_store();
    let gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());
    for bad in ["../outside.txt", "/tmp/claude-0/x/scratchpad/a.txt"] {
        let err = gw.read(bad, ReadOptions::default()).expect_err("escape must fail");
        assert!(matches!(err, ToolsError::PathEscape { .. }), "{bad}");
        let msg = err.to_string();
        assert!(msg.contains("path escapes workspace root"), "{msg}");
        assert!(msg.contains("workspace root:"), "{msg}");
        assert!(msg.contains("./.tmp/"), "{msg}");
        assert!(msg.contains("h.bash"), "{msg}");
    }
}

#[test]
fn symlink_and_junction_are_skipped_by_grep_and_checked_against_workspace_root() {
    let fx = TestFixture::new();
    let outside_dir = fx._tmp.path().join("outside_secret");
    fs::create_dir_all(&outside_dir).expect("create outside dir");
    fs::write(outside_dir.join("secret.txt"), b"token = TOP_SECRET\n").expect("write secret");

    fx.seed_file("inside_target/real.rs", b"pub fn marker_inside() {}\n");

    let gone_dir = fx._tmp.path().join("outside_gone");
    fs::create_dir_all(&gone_dir).expect("create gone dir");

    let link_out = fx.workspace_root.join("link_out");
    let link_in = fx.workspace_root.join("link_in");
    let link_dangling = fx.workspace_root.join("link_dangling");

    link_dir_as_junction(&link_out, &outside_dir).expect("create outside junction");
    link_dir_as_junction(&link_in, &fx.workspace_root.join("inside_target")).expect("create inside junction");
    link_dir(&link_dangling, &gone_dir).expect("create dangling link/junction");
    fs::remove_dir(&gone_dir).expect("remove gone_dir to make link dangling");

    let gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    // 1. grep follows no link or junction to content outside, and walks no linked folder twice.
    let grep_res = gw.grep("TOP_SECRET|marker_inside", GrepOptions::default()).expect("grep with links");
    assert_eq!(grep_res.matches.len(), 1);
    assert_eq!(grep_res.matches[0].path, "inside_target/real.rs");

    // 2. A read through a link out of the workspace, or through a dangling one, is a PathEscape.
    let err_out = gw.read("link_out/secret.txt", ReadOptions::default()).expect_err("outside link read must escape");
    assert!(matches!(err_out, ToolsError::PathEscape { .. }));

    let err_dangling =
        gw.read("link_dangling/anything.txt", ReadOptions::default()).expect_err("dangling outside link must escape");
    assert!(matches!(err_dangling, ToolsError::PathEscape { .. }));

    // 3. A link inside the workspace is resolved to the real path for reads and writes.
    let read_in = gw.read("link_in/real.rs", ReadOptions::default()).expect("read through inside link succeeds");
    assert_eq!(read_in.path, "inside_target/real.rs");
}

#[test]
fn resolve_workspace_path_rejects_two_hop_dangling_symlink_escape_and_physical_dotdot() {
    let fx = TestFixture::new();
    let outside_dir = fx._tmp.path().join("outside_hop_root");
    let outside_sub = outside_dir.join("sub");
    fs::create_dir_all(&outside_sub).expect("create outside_hop_root/sub");

    // Two hops: workspace/hop1 -> outside_hop_root, workspace/hop2 -> hop1/sub. Then outside_hop_root/sub is deleted,
    // which leaves a dangling chain.
    let hop1 = fx.workspace_root.join("hop1");
    let hop2 = fx.workspace_root.join("hop2");
    if let Err(reason) = link_dir(&hop1, &outside_dir) {
        eprintln!("skip symlink test on host without link privilege (hop1): {reason}");
        return;
    }
    if let Err(reason) = link_dir(&hop2, &hop1.join("sub")) {
        eprintln!("skip symlink test on host without link privilege (hop2): {reason}");
        return;
    }

    // A .. after a link must not be resolved by text alone: workspace/hop1/../outside_secret.txt goes into outside_dir
    // first and from there to the parent.
    let err_dotdot = resolve_workspace_path(&fx.workspace_root, "hop1/../outside_secret.txt")
        .expect_err("physical '..' after symlink must not collapse lexically into workspace");
    assert!(matches!(err_dotdot, ToolsError::PathEscape { .. }));

    // Without outside_sub and outside_dir, hop2 -> hop1/sub is a dangling chain of two hops; then hop2/new_escape.txt
    // is asked for.
    fs::remove_dir(&outside_sub).expect("remove outside_sub");
    fs::remove_dir(&outside_dir).expect("remove outside_dir");

    let err_dangling = resolve_workspace_path(&fx.workspace_root, "hop2/new_escape.txt")
        .expect_err("two-hop dangling symlink escaping workspace must be rejected with PathEscape");
    assert!(matches!(err_dangling, ToolsError::PathEscape { .. }));
}

#[test]
fn round3_two_hop_dangling_symlink_gw_write_rejected() {
    let fx = TestFixture::new();
    let outside_dir = fx._tmp.path().join("outside_nonexistent_dir");
    let outside_sub = outside_dir.join("sub");
    fs::create_dir_all(&outside_sub).expect("create temp dirs to construct dangling chain");

    let escape_dir = fx.workspace_root.join("escape_dir");
    let chain = fx.workspace_root.join("chain");
    if let Err(reason) = link_dir(&escape_dir, &outside_dir) {
        eprintln!("skip round3_two_hop_dangling_symlink_gw_write_rejected (escape_dir): {reason}");
        return;
    }
    if let Err(reason) = link_dir(&chain, &escape_dir.join("sub")) {
        eprintln!("skip round3_two_hop_dangling_symlink_gw_write_rejected (chain): {reason}");
        return;
    }

    // Without the target folder this is a dangling chain of two hops: chain -> escape_dir/sub -> outside_nonexistent_dir/sub.
    fs::remove_dir(&outside_sub).expect("remove outside_sub");
    fs::remove_dir(&outside_dir).expect("remove outside_dir");

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let err = gw
        .write("chain/evil.txt", "pwned", WriteOptions::default())
        .expect_err("gw.write through two-hop dangling symlink must reject with PathEscape");
    assert!(matches!(err, ToolsError::PathEscape { .. }));
    assert!(
        !outside_dir.exists() && !outside_sub.exists(),
        "outside target directory must not be created through two-hop dangling symlink"
    );
}

#[test]
fn round3_relative_dotdot_after_symlink_not_collapsed_lexically() {
    let fx = TestFixture::new();
    let outside_dir = fx._tmp.path().join("outside_anchor_dir");
    fs::create_dir_all(&outside_dir).expect("create outside_anchor_dir");
    let hop1 = fx.workspace_root.join("hop1");
    if let Err(reason) = link_dir(&hop1, &outside_dir) {
        eprintln!("skip round3_relative_dotdot_after_symlink_not_collapsed_lexically: {reason}");
        return;
    }

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let err = gw
        .write("hop1/../outside_secret.txt", "escaped_via_dotdot", WriteOptions::default())
        .expect_err("hop1/../outside_secret.txt must expand hop1 before resolving '..'");
    assert!(matches!(err, ToolsError::PathEscape { .. }));
    assert!(
        !fx._tmp.path().join("outside_secret.txt").exists(),
        "physical '..' after symlink must not write outside workspace"
    );
}

#[test]
fn windows_verbatim_prefix_and_case_consistent_path_resolution() {
    let fx = TestFixture::new();
    fx.seed_file("src/SubDir/ModFile.rs", b"pub fn v() -> i32 { 7 }\n");

    #[cfg(windows)]
    let gw_root = {
        let canon = fs::canonicalize(&fx.workspace_root).expect("canon");
        let s = canon.to_string_lossy();
        if s.starts_with(r"\\?\") {
            canon
        } else {
            PathBuf::from(format!(r"\\?\{s}"))
        }
    };
    #[cfg(not(windows))]
    let gw_root = fx.workspace_root.clone();

    let gw = ToolGateway::new(&gw_root, fx.open_store(), HarnessFeatures::default());
    let read_res = gw
        .read("src/SubDir/ModFile.rs", ReadOptions::default())
        .expect("verbatim root prefix must not cause PathEscape");
    assert_eq!(read_res.path, "src/SubDir/ModFile.rs");
}
