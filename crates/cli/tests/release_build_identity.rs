#[test]
fn reports_the_compiled_server_commit_without_opening_a_profile() {
    let home = tempfile::tempdir().unwrap();
    let mut cli = harness_process::command(env!("CARGO_BIN_EXE_harness"));
    cli.current_dir(home.path())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("HARNESS_HOME", home.path())
        .arg("build-commit");
    let output = cli.output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        include_str!(concat!(env!("OUT_DIR"), "/build_commit.txt"))
    );
    assert_eq!(harness_server::backend_build_commit(), "unknown");
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}
