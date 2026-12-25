//! The command serve of the real program, and what the server gives a browser without a login.

use harness_cli::config::AppConfig;

use crate::support::{free_port, http_raw, local, Program, TestServer};

#[test]
fn the_server_listens_on_this_computer_and_keeps_its_files_where_it_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let server = Program::serve(dir.path(), free_port(), |_| ());
    let health = http_raw(local(server.port), "GET", "/healthz", None, None);
    assert!(health.starts_with("HTTP/1.1 200") && health.contains("\"protocol_major\":1"), "{health}");
    assert!(dir.path().join("auth/auth.key").is_file());
    assert!(dir.path().join("data/database.sqlite").is_file());
}

#[test]
fn a_saved_address_that_is_not_there_does_not_stop_the_server() {
    let dir = tempfile::tempdir().unwrap();
    // Not 10.255.255.254: WSL gives that one to its loopback device.
    let address = "10.254.253.252";
    AppConfig::save_lan(&dir.path().join("auth/config.json"), &[address.parse().unwrap()]).unwrap();
    let mut server = Program::serve(dir.path(), free_port(), |_| ());
    let log = server.says("LAN pending");
    assert!(log.contains(address), "{log}");
    // --no-open: no browser, and nothing in the log that signs in whoever reads it.
    assert!(!log.contains("browser") && !log.contains("#local="), "{log}");
}

#[test]
fn a_wrong_command_line_creates_no_files() {
    let dir = tempfile::tempdir().unwrap();
    let auth = dir.path().join("not-created");
    let run = |args: &[&str]| {
        let mut command = harness_process::command(env!("CARGO_BIN_EXE_harness"));
        command.args(args).arg("--auth-dir").arg(&auth).output().unwrap().status
    };
    assert!(!run(&["unknown"]).success());
    assert!(!run(&["serve", "--port", "0"]).success());
    assert!(!auth.exists());
}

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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_and_its_files_are_served_and_without_them_a_note() {
    let get = |server: &TestServer, path: &str| {
        let reply = server.http_raw("GET", path, None, None);
        assert!(reply.starts_with("HTTP/1.1 200"), "{path}: {reply}");
        reply
    };
    let server = TestServer::start(None).await;
    get(&server, "/healthz");
    assert!(get(&server, "/").contains("Harness RPC v1"));

    let page = tempfile::tempdir().unwrap();
    std::fs::create_dir(page.path().join("assets")).unwrap();
    std::fs::write(page.path().join("index.html"), "<html><body>Custom Web UI</body></html>").unwrap();
    std::fs::write(page.path().join("assets/app.js"), "console.log('ok');").unwrap();
    let server = TestServer::start(Some(page.path().to_owned())).await;
    assert!(get(&server, "/").contains("Custom Web UI"));
    assert!(get(&server, "/assets/app.js").contains("console.log('ok')"));
}
