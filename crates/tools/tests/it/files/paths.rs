//! Which paths belong to the workspace, also through links and in the forms of Windows.

use std::fs;
use std::path::Path;

use harness_tools::{GrepOptions, ReadOptions, ToolsError, WriteOptions};
use harness_types::RejectionCode;

use super::support::{forced, TestFixture};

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
fn a_write_while_somebody_else_holds_the_write_lock_is_refused() {
    let fx = TestFixture::new();
    let mut gw = fx.gateway();
    let lock = gw.write_lock();
    let _held = lock.lock().unwrap();
    let error = gw.write("src/other.rs", "x", WriteOptions::default()).unwrap_err();
    assert_eq!(error.rejection_code(), Some(RejectionCode::WorkspaceLocked));
}

#[test]
fn a_relative_path_is_followed_step_by_step_and_never_out_of_the_workspace() {
    let fx = TestFixture::new();
    fx.seed_file("src/a.txt", b"a\n");
    let circle = fx.workspace_root.join("circle");
    link_dir_as_junction(&circle, &circle).unwrap();
    let gw = fx.gateway();
    let read = |path: &str| gw.read(path, ReadOptions::default());
    for path in ["./src/a.txt", "src//a.txt", "src/nested/../a.txt", "src/gone/../a.txt", "target/../src/a.txt"] {
        assert_eq!(read(path).expect(path).path, "src/a.txt", "{path}");
    }
    assert!(matches!(read("src/../gone.txt"), Err(ToolsError::NotFound { path }) if path == "gone.txt"));
    for path in ["..", "src/../../workspace/src/a.txt", "gone/../../a.txt", "circle/a.txt"] {
        let error = read(path).unwrap_err();
        assert!(matches!(error, ToolsError::PathEscape { .. }), "{path}: {error:?}");
    }
    for path in ["", "src/a.txt\0"] {
        let error = read(path).unwrap_err().to_string();
        assert!(error.contains("path must be non-empty and free of NUL bytes"), "{path:?}: {error}");
    }
}

#[test]
fn a_path_outside_the_workspace_is_refused_with_the_root_and_a_hint() {
    let fx = TestFixture::new();
    let gw = fx.gateway();
    fx.seed_file("a.txt", b"text");
    // Whether a share leads into the workspace is not even asked: that is a login at a server that only the path names.
    // A path by its device is refused by the same rule, and needs no server to show it.
    let device = format!(r"\\.\{}\a.txt", fx.workspace_root.display());
    let by_device = cfg!(windows).then_some(device.as_str());
    for bad in ["../outside.txt", "/tmp/claude-0/x/scratchpad/a.txt"].into_iter().chain(by_device) {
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

    let gw = fx.gateway();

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

/// `/tmp` of macOS is a link to `/private/tmp`, and a session has the real name of its workspace.
#[test]
fn an_absolute_path_may_name_the_workspace_through_a_link() {
    let fx = TestFixture::new();
    fx.seed_file("src/a.txt", b"a\n");
    fs::write(fx._tmp.path().join("outside.txt"), "outside").unwrap();
    let links = tempfile::tempdir().unwrap();
    let alias = links.path().join("alias");
    link_dir_as_junction(&alias, fx._tmp.path()).unwrap();
    let workspace = alias.join("workspace");
    let named = |path: &str| workspace.join(path).to_str().unwrap().to_owned();
    // The target of this link has the other name as well.
    link_dir(&fx.workspace_root.join("link"), &workspace.join("src")).unwrap();

    let mut gw = fx.gateway();
    for path in [named("src/a.txt"), named("src/gone/../a.txt"), "link/a.txt".into(), named("link/a.txt")] {
        assert_eq!(gw.read(&path, ReadOptions::default()).expect(&path).path, "src/a.txt");
    }
    let written = gw.write(&named("new/folder/b.txt"), "b", WriteOptions::default()).unwrap();
    assert_eq!((written.path.as_str(), fx.read_disk("new/folder/b.txt")), ("new/folder/b.txt", b"b".to_vec()));

    for outside in [alias.join("outside.txt"), alias.join("gone/new.txt"), workspace.join("../outside.txt")] {
        let refused = gw.write(outside.to_str().unwrap(), "x", forced()).unwrap_err();
        assert!(matches!(refused, ToolsError::PathEscape { .. }), "{outside:?}: {refused:?}");
    }
    assert_eq!(fs::read_to_string(fx._tmp.path().join("outside.txt")).unwrap(), "outside");
}

#[test]
fn a_write_through_a_chain_of_links_to_a_folder_that_is_gone_is_refused() {
    let fx = TestFixture::new();
    let outside = fx._tmp.path().join("outside");
    fs::create_dir_all(outside.join("sub")).unwrap();
    let first = fx.workspace_root.join("first");
    link_dir(&first, &outside).unwrap();
    link_dir(&fx.workspace_root.join("second"), &first.join("sub")).unwrap();
    fs::remove_dir_all(&outside).unwrap();

    let error = fx.gateway().write("second/new.txt", "x", WriteOptions::default()).unwrap_err();
    assert!(matches!(error, ToolsError::PathEscape { .. }), "{error:?}");
    assert!(!outside.exists(), "the folder was created through the links");
}

/// `link/../x` is beside the folder that the link points to, not beside the link.
#[test]
fn two_dots_after_a_link_start_from_where_the_link_points() {
    let fx = TestFixture::new();
    let outside = fx._tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    link_dir(&fx.workspace_root.join("link"), &outside).unwrap();

    let error = fx.gateway().write("link/../secret.txt", "x", WriteOptions::default()).unwrap_err();
    assert!(matches!(error, ToolsError::PathEscape { .. }), "{error:?}");
    assert!(!fx._tmp.path().join("secret.txt").exists());
}

#[cfg(windows)]
#[test]
fn a_root_in_the_verbatim_form_of_windows_still_gives_relative_paths() {
    let fx = TestFixture::new();
    fx.seed_file("src/SubDir/ModFile.rs", b"pub fn v() -> i32 { 7 }\n");
    let root = fs::canonicalize(&fx.workspace_root).unwrap();
    assert!(root.to_string_lossy().starts_with(r"\\?\"));

    let gw = harness_tools::ToolGateway::new(&root, fx.open_store(), Default::default());
    let read = gw.read("src/SubDir/ModFile.rs", ReadOptions::default()).unwrap();
    assert_eq!(read.path, "src/SubDir/ModFile.rs");
}
