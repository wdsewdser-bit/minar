//! The mode of a file on Unix: changing a file and undoing the change leave it as it is.

use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use harness_tools::{compute_blake3, BatchOptions, WriteOptions};

use super::support::{forced, in_batch, one_hunk, TestFixture};

const SCRIPT: &str = "#!/bin/sh\nprintf 'before'\n";

/// A file of the workspace with this mode.
fn file_with(fixture: &TestFixture, path: &str, text: &str, mode: u32) -> PathBuf {
    fixture.seed_file(path, text.as_bytes());
    let file = fixture.workspace_root.join(path);
    fs::set_permissions(&file, Permissions::from_mode(mode)).unwrap();
    file
}

fn mode(file: &Path) -> u32 {
    fs::metadata(file).unwrap().permissions().mode() & 0o7777
}

#[test]
fn a_script_stays_executable_after_an_edit_and_after_its_undo() {
    let fixture = TestFixture::new();
    let file = file_with(&fixture, "script.sh", SCRIPT, 0o755);
    let mut gw = fixture.gateway();
    let rev = compute_blake3(SCRIPT.as_bytes()).1;
    let report =
        in_batch(&mut gw, BatchOptions::default(), |gw| gw.edit("script.sh", one_hunk(2, 2, "before", "after"), &rev))
            .unwrap();
    assert!(report.changes.len() == 1 && !report.changes[0].is_unchanged());
    assert_eq!(mode(&file), 0o755);
    assert_eq!(Command::new(&file).output().unwrap().stdout, b"after");

    assert!(gw.rollback_committed_batch(report.batch_id).unwrap().all_restored);
    assert_eq!((mode(&file), fixture.read_disk("script.sh")), (0o755, SCRIPT.as_bytes().to_vec()));
}

#[test]
fn a_private_file_stays_private_and_a_new_one_gets_the_usual_mode() {
    let fixture = TestFixture::new();
    let private = file_with(&fixture, "private.txt", "before", 0o600);
    fixture.seed_file("usual.txt", b"made without the tools");
    let mut gw = fixture.gateway();
    gw.write("private.txt", "after", forced()).unwrap();
    gw.write("new.txt", "new", WriteOptions::default()).unwrap();
    assert_eq!((mode(&private), fixture.read_disk("private.txt")), (0o600, b"after".to_vec()));
    let of = |path: &str| mode(&fixture.workspace_root.join(path));
    assert_eq!(of("new.txt"), of("usual.txt"));
}

#[test]
fn an_edit_that_changes_nothing_does_not_touch_the_file() {
    let fixture = TestFixture::new();
    let file = file_with(&fixture, "script.sh", SCRIPT, 0o755);
    let stamp = || {
        let meta = fs::metadata(&file).unwrap();
        (meta.ino(), meta.mode(), meta.modified().unwrap(), meta.ctime(), meta.ctime_nsec())
    };
    let before = stamp();
    let mut gw = fixture.gateway();
    let rev = compute_blake3(SCRIPT.as_bytes()).1;
    let report =
        in_batch(&mut gw, BatchOptions::default(), |gw| gw.edit("script.sh", one_hunk(2, 2, "before", "before"), &rev))
            .unwrap();
    assert!(report.changes.len() == 1 && report.changes[0].is_unchanged());
    assert_eq!(stamp(), before);
    assert!(gw.rollback_committed_batch(report.batch_id).unwrap().all_restored);
    assert_eq!(stamp(), before);
}
