use super::credentials::parse_imported_credentials;
use super::login_output::{extract_logged_in_email, extract_oauth_url, parse_plan_number_prompt};
use super::*;
use crate::temp_dir::TempDir;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("minar-agy-acc-test-{tag}-{}-{}", std::process::id(), random_hex(4)));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn seed_staging(root: &Path, email: &str, token: &str) -> PathBuf {
    let staging = root.join(format!("_staging-{}", random_hex(4)));
    let cli = staging.join("antigravity-cli");
    fs::create_dir_all(&cli).unwrap();
    fs::write(staging.join("antigravity-unified-session"), "").unwrap();
    fs::write(
        cli.join("antigravity-oauth-token-unified"),
        serde_json::to_string(&json!({
            "token": {
                "access_token": token,
                "refresh_token": format!("rt-{token}"),
                "token_type": "Bearer",
                "expiry": "2027-01-01T00:00:00Z"
            },
            "auth_method": "oauth-personal",
            "unified": true,
            "id_token_email": email
        }))
        .unwrap(),
    )
    .unwrap();
    staging
}

#[test]
fn an_instance_with_its_own_home_has_its_own_accounts() {
    let root = |vars: &[(&str, &str)]| {
        accounts_root_in(|name| vars.iter().find(|(key, _)| *key == name).map(|(_, value)| value.into()))
    };
    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    assert_eq!(root(&[("HARNESS_HOME", "own"), (home, "user")]), Path::new("own").join("agy-accounts"));
    assert_eq!(root(&[("AGY_GW_ACCOUNTS_ROOT", "set"), ("HARNESS_HOME", "own")]), Path::new("set"));
    assert_eq!(root(&[(home, "user")]), Path::new("user").join(".harness").join("agy-accounts"));
}

#[test]
fn empty_session_returns_none_for_legacy_passthrough() {
    let root = temp_root("empty");
    let session = AgyAccountSession::with_root(root.clone(), None);
    assert!(session.select_account_at(1_000).unwrap().is_none());
    let st = session.status_at(1_000);
    assert_eq!(st["logged_in"], false);
    assert_eq!(st["auto_rotate"], true);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn three_account_rotation_cooldown_backoff_and_switch() {
    let root = temp_root("rotate3");
    let session = AgyAccountSession::with_root(root.clone(), None);
    for (em, tok) in [("a@team.com", "tok-a"), ("b@team.com", "tok-b"), ("c@team.com", "tok-c")] {
        let stg = seed_staging(&root, em, tok);
        session.commit_staging_dir(None, &stg, Some(em.into()), 10_000).unwrap();
    }
    // Switch explicitly to A first
    let key_a = account_key_for_email("a@team.com");
    let key_b = account_key_for_email("b@team.com");
    let key_c = account_key_for_email("c@team.com");
    session.switch_account(&key_a).unwrap();

    let sel1 = session.select_account_at(20_000).unwrap().unwrap();
    assert_eq!(sel1.key, key_a);

    // Rate limit A with explicit reset -> rotates to B
    let out1 = session.handle_rate_limit_at(&key_a, Some(120_000), "HTTP 429", 20_000);
    match out1 {
        AgyRotateOutcome::Rotated(next) => assert_eq!(next.key, key_b),
        _ => panic!("expected rotation to B"),
    }

    // Rate limit B with unknown reset -> estimated 5m backoff, rotates to C
    let out2 = session.handle_rate_limit_at(&key_b, None, "HTTP 429", 20_000);
    match out2 {
        AgyRotateOutcome::Rotated(next) => assert_eq!(next.key, key_c),
        _ => panic!("expected rotation to C"),
    }

    // Auth failure on C -> all unavailable, earliest recovery is A at 120_000
    let out3 = session.handle_auth_failure_at(&key_c, "401 UNAUTHENTICATED", 20_000);
    match out3 {
        AgyRotateOutcome::NoAlternate(ProviderError::RateLimited { retry_after_ms, .. }) => {
            assert_eq!(retry_after_ms, Some(100_000));
        }
        other => panic!("expected RateLimited with A recovery, got {other:?}"),
    }

    // After A's cooldown expires at 125_000, select_account picks A again
    let sel_recovered = session.select_account_at(125_000).unwrap().unwrap();
    assert_eq!(sel_recovered.key, key_a);

    // Re-login C deduplicates by email and clears needs_login
    let stg_c2 = seed_staging(&root, "C@team.com", "tok-c-fresh");
    session.commit_staging_dir(None, &stg_c2, Some("C@team.com".into()), 130_000).unwrap();
    let st = session.status_at(130_000);
    assert_eq!(st["accounts"].as_array().unwrap().len(), 3);
    let c_entry = st["accounts"].as_array().unwrap().iter().find(|v| v["key"] == key_c).unwrap();
    assert_eq!(c_entry["needs_login"], false);
    assert_eq!(c_entry["active"], true);

    // Reloading from disk preserves all 3 accounts
    let reloaded = AgyAccountSession::with_root(root.clone(), None);
    assert_eq!(reloaded.status_at(130_000)["accounts"].as_array().unwrap().len(), 3);

    // Deleting C removes its slot directory and moves active to another account
    let c_slot = c_entry["slot"].as_str().unwrap().to_owned();
    assert!(root.join(&c_slot).is_dir());
    reloaded.delete_account(&key_c).unwrap();
    assert!(!root.join(&c_slot).exists());
    assert_eq!(reloaded.status_at(130_000)["accounts"].as_array().unwrap().len(), 2);

    let _ = fs::remove_dir_all(&root);
}

/// Two logged-in accounts with A active: (root, session, key of A, key of B).
fn two_accounts(tag: &str) -> (PathBuf, AgyAccountSession, String, String) {
    let root = temp_root(tag);
    let session = AgyAccountSession::with_root(root.clone(), None);
    for (em, tok) in [("a@team.com", "tok-a"), ("b@team.com", "tok-b")] {
        let stg = seed_staging(&root, em, tok);
        session.commit_staging_dir(None, &stg, Some(em.into()), 10_000).unwrap();
    }
    let key_a = account_key_for_email("a@team.com");
    session.switch_account(&key_a).unwrap();
    (root, session, key_a, account_key_for_email("b@team.com"))
}

fn account(status: &Value, key: &str) -> Value {
    let accounts = status["accounts"].as_array().unwrap();
    accounts.iter().find(|a| a["key"] == key).unwrap().clone()
}

#[test]
fn the_current_account_is_the_one_the_next_request_uses() {
    let (root, session, key_a, key_b) = two_accounts("current");
    let current = || session.current_account().unwrap().unwrap();
    let limit = |key: &str| {
        session.handle_rate_limit(key, Some(now_ms() + 3_600_000), "HTTP 429");
    };
    assert_eq!(current().key, key_a);
    assert!(session.account_dir(&current().slot).is_dir());
    assert!(session.can_rotate_to_another_account());

    // Without rotation nobody takes over from A.
    session.set_auto_rotate(false).unwrap();
    limit(&key_a);
    assert_eq!(current().key, key_a);
    assert!(!session.can_rotate_to_another_account());

    // With it B is next. Asking does not switch, the next request does.
    session.set_auto_rotate(true).unwrap();
    assert_eq!(current().key, key_b);
    assert!(!session.can_rotate_to_another_account());
    assert_eq!(session.status()["active"], key_a);
    assert_eq!(session.select_account().unwrap(), Some(current()));

    // Nobody left: the quota of the active account is the one that explains the failure.
    limit(&key_b);
    assert_eq!(current().key, key_b);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn an_unusable_index_is_an_error_and_is_never_replaced_by_an_empty_one() {
    let (root, _, key_a, _) = two_accounts("unusable");
    let index = root.join("index.json");
    let intact = fs::read(&index).unwrap();
    let assert_refused = |session: &AgyAccountSession| {
        // Ok(None) would send the request to the default login of the machine.
        assert!(session.select_account_at(20_000).is_err());
        assert!(session.current_account().is_err());
        let status = session.status_at(20_000);
        let state = status["login_state"].as_str().unwrap();
        assert!(state.starts_with("failed:"), "{state}");
        assert!(session.set_auto_rotate(false).is_err());
        session.record_success_at(&key_a, 20_000);
        session.handle_rate_limit_at(&key_a, None, "HTTP 429", 20_000);
    };

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let locked = AgyAccountSession::with_root(root.clone(), None);
        let mut exclusive = fs::OpenOptions::new();
        let held = exclusive.read(true).share_mode(0).open(&index).unwrap();
        assert_refused(&locked);
        drop(held);
        assert_eq!(fs::read(&index).unwrap(), intact);
        // Readable again: the same session continues with every account.
        assert_eq!(locked.select_account_at(20_000).unwrap().unwrap().key, key_a);
        assert_eq!(locked.status_at(20_000)["accounts"].as_array().unwrap().len(), 2);
    }

    let damaged = &intact[..intact.len() / 2];
    fs::write(&index, damaged).unwrap();
    let session = AgyAccountSession::with_root(root.clone(), None);
    assert_refused(&session);
    assert_eq!(fs::read(&index).unwrap(), damaged);

    // A new login is the way out. It starts a new list next to the damaged one.
    let stg = seed_staging(&root, "c@team.com", "tok-c");
    session.commit_staging_dir(None, &stg, Some("c@team.com".into()), 30_000).unwrap();
    assert_eq!(session.status_at(30_000)["accounts"].as_array().unwrap().len(), 1);
    let kept = fs::read_dir(&root)
        .unwrap()
        .flatten()
        .find(|f| f.file_name().to_string_lossy().starts_with("index.json.damaged-"))
        .expect("the damaged index is kept");
    assert_eq!(fs::read(kept.path()).unwrap(), damaged);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn concurrent_rate_limits_of_one_account_count_as_one_round() {
    let (root, session, key_a, _) = two_accounts("concurrent");
    let until = |now| account(&session.status_at(now), &key_a)["cooldown_until"].clone();
    // Three requests were already running when the account hit its limit.
    for now in [20_000, 20_100, 21_000] {
        session.handle_rate_limit_at(&key_a, None, "HTTP 429", now);
    }
    assert_eq!(until(21_000), 20_000 + 300_000);
    // Limited again after the cooldown: that is the second round.
    session.handle_rate_limit_at(&key_a, None, "HTTP 429", 400_000);
    assert_eq!(until(400_000), 400_000 + 600_000);
    // A reset time from the upstream wins, and a late reply without one does not shorten it.
    session.handle_rate_limit_at(&key_a, Some(9_000_000), "HTTP 429", 400_500);
    session.handle_rate_limit_at(&key_a, None, "HTTP 429", 401_000);
    assert_eq!(until(401_000), 9_000_000);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_login_that_cannot_be_stored_leaves_the_old_one_usable() {
    let (root, session, _, key_b) = two_accounts("failed-copy");
    let cli_dir = |status: &Value| root.join(account(status, &key_b)["slot"].as_str().unwrap()).join("antigravity-cli");
    let slot = cli_dir(&session.status());
    let old = fs::read(slot.join("antigravity-oauth-token-unified")).unwrap();
    // The second file cannot be copied: a folder is in its way.
    let staging = seed_staging(&root, "b@team.com", "tok-new");
    fs::write(staging.join("antigravity-cli/state"), "new").unwrap();
    for name in ["antigravity-oauth-token-unified.new", "state.new"] {
        let blocked = slot.join(name);
        fs::create_dir_all(&blocked).unwrap();
        assert!(session.commit_staging_dir(None, &staging, Some("b@team.com".into()), 20_000).is_err());
        assert_eq!(fs::read(slot.join("antigravity-oauth-token-unified")).unwrap(), old, "{name}");
        fs::remove_dir(&blocked).unwrap();
    }
    let left: Vec<_> = fs::read_dir(&slot).unwrap().flatten().map(|file| file.file_name()).collect();
    assert_eq!(left, ["antigravity-oauth-token-unified"]);

    // The next try works, and the token of the old kind of login goes.
    fs::write(slot.join("antigravity-oauth-token"), "old").unwrap();
    session.commit_staging_dir(None, &staging, Some("b@team.com".into()), 30_000).unwrap();
    assert!(fs::read_to_string(slot.join("antigravity-oauth-token-unified")).unwrap().contains("tok-new"));
    assert!(slot.join("state").is_file() && !slot.join("antigravity-oauth-token").exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn requests_that_end_together_leave_the_newest_state_on_disk() {
    let (root, session, key_a, key_b) = two_accounts("save-order");
    for round in 0..50 {
        std::thread::scope(|scope| {
            for key in [&key_a, &key_b] {
                let session = &session;
                scope.spawn(move || {
                    session.handle_rate_limit_at(key, Some(1_000_000 + round), "HTTP 429", 20_000);
                });
            }
        });
        let saved: Value = serde_json::from_slice(&fs::read(root.join("index.json")).unwrap()).unwrap();
        assert_eq!(saved, json!(session.state.lock().unwrap().index), "round {round}");
    }
    let _ = fs::remove_dir_all(&root);
}

/// What the provider hands over after an upstream rejection with this status and reason.
fn rejection(status: u16, google_status: &str, reason: &str) -> String {
    let body = json!({"error": {"code": status, "status": google_status, "message": "no access",
            "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": reason}]}});
    let failure = crate::stream::HttpStatusFailure { status, retry_after_ms: None, body: body.to_string() };
    match crate::gemini_native::classify_gemini_http_failure(failure).0 {
        ProviderError::AuthRequired { message } => message,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_forbidden_account_comes_back_and_a_manual_switch_is_immediate() {
    let (root, session, key_a, key_b) = two_accounts("forbidden");
    let forbidden = rejection(403, "PERMISSION_DENIED", "MODEL_NOT_ALLOWED");
    match session.handle_auth_failure_at(&key_a, &forbidden, 20_000) {
        AgyRotateOutcome::Rotated(next) => assert_eq!(next.key, key_b),
        other => panic!("{other:?}"),
    }
    let a = account(&session.status_at(20_000), &key_a);
    assert_eq!((&a["needs_login"], &a["cooldown_until"]), (&json!(false), &json!(320_000)));

    // Nobody can take over from B, so it stays usable for requests it does have access to.
    match session.handle_auth_failure_at(&key_b, &forbidden, 20_000) {
        AgyRotateOutcome::NoAlternate(ProviderError::AuthRequired { message }) => {
            assert_eq!(message, forbidden)
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(session.select_account_at(20_000).unwrap().unwrap().key, key_b);

    // Once its cooldown is over, A is used again without anyone touching it.
    match session.handle_auth_failure_at(&key_b, &forbidden, 330_000) {
        AgyRotateOutcome::Rotated(next) => assert_eq!(next.key, key_a),
        other => panic!("{other:?}"),
    }

    // A dead login or a blocked account waits for the user, who can also just switch back to it.
    for dead in [
        rejection(401, "UNAUTHENTICATED", "ACCESS_TOKEN_EXPIRED"),
        rejection(403, "PERMISSION_DENIED", "ACCOUNT_STATE_INVALID"),
    ] {
        session.switch_account(&key_a).unwrap();
        session.handle_auth_failure_at(&key_a, &dead, 340_000);
        let a = account(&session.status_at(9_000_000), &key_a);
        assert_eq!(a["needs_login"], true, "{dead}");
        session.switch_account(&key_a).unwrap();
        assert_eq!(session.select_account_at(340_000).unwrap().unwrap().key, key_a);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn accounts_an_earlier_version_locked_out_after_a_forbidden_reply_are_usable_again() {
    let (root, _, key_a, key_b) = two_accounts("lockout");
    let index = root.join("index.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    for (account, status, name) in [(0, 403, "PERMISSION_DENIED"), (1, 401, "UNAUTHENTICATED")] {
        saved["accounts"][account]["needs_login"] = json!(true);
        saved["accounts"][account]["last_error"] = json!(rejection(status, name, "X"));
    }
    fs::write(&index, saved.to_string()).unwrap();
    let status = AgyAccountSession::with_root(root.clone(), None).status_at(20_000);
    assert_eq!(account(&status, &key_a)["needs_login"], false);
    assert_eq!(account(&status, &key_b)["needs_login"], true);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn parses_oauth_url_and_logged_in_email() {
    assert_eq!(
        extract_oauth_url(
            "Opening browser for Google sign-in: https://accounts.google.com/o/oauth2/auth?client_id=123&state=abc"
        ),
        Some("https://accounts.google.com/o/oauth2/auth?client_id=123&state=abc".into())
    );
    assert_eq!(
        extract_oauth_url("  https://accounts.google.com/o/oauth2/auth?a=1  "),
        Some("https://accounts.google.com/o/oauth2/auth?a=1".into())
    );
    assert_eq!(extract_logged_in_email("Logged in as alice@example.com."), Some("alice@example.com".into()));
    assert_eq!(extract_logged_in_email("OAuth: authenticated successfully as bob@team.io"), Some("bob@team.io".into()));
    assert_eq!(extract_logged_in_email("Select a plan for team@example.com:"), Some("team@example.com".into()));
    assert_eq!(extract_logged_in_email("Signed in (carol@example.com)."), Some("carol@example.com".into()));
    assert_eq!(parse_plan_number_prompt("Enter plan number (1-1, or q to cancel): "), Some(1));
    assert_eq!(parse_plan_number_prompt("Enter plan number (1-3, or q to cancel):"), Some(3));
    assert_eq!(parse_plan_number_prompt("Enter plan number (1-"), None);
}

/// Stands in for the AGY command line. `script` runs in Node, with the folder from `--gemini_dir` in `dir`.
fn fake_agy(root: &Path, script: &str) -> PathBuf {
    let js = root.join("fake-agy.cjs");
    let intro = "const fs = require('fs'), path = require('path');
const dir = process.argv.find((arg) => arg.startsWith('--gemini_dir=')).slice('--gemini_dir='.length);
";
    fs::write(&js, format!("{intro}{script}")).unwrap();
    #[cfg(windows)]
    let program = {
        let program = root.join("fake-agy.cmd");
        fs::write(&program, format!("@node \"{}\" %*\r\n", js.display())).unwrap();
        program
    };
    // Written by another process: a program that this one has just had open for writing can be busy when it starts.
    #[cfg(unix)]
    let program = {
        let program = root.join("fake-agy");
        let write = r##"printf '#!/bin/sh\nexec node "%s" "$@"\n' "$0" > "$1" && chmod +x "$1""##;
        let written = std::process::Command::new("sh").args(["-c", write]).args([&js, &program]).status().unwrap();
        assert!(written.success());
        program
    };
    program
}

async fn wait_for_login(session: &AgyAccountSession, wanted: impl Fn(&str) -> bool) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let status = session.status();
        if wanted(status["login_state"].as_str().unwrap()) {
            return status;
        }
        assert!(std::time::Instant::now() < deadline, "{status}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Asks for a plan, stores a login once `plan` was picked and exits.
fn login_with_plans(email: &str, plans: &[&str], plan: &str) -> String {
    let list: String = plans.iter().zip(1..).map(|(name, number)| format!("  {number}. {name}\n")).collect();
    let intro = format!(
        "Opening browser for Google sign-in: https://accounts.google.com/o/oauth2/v2/auth?test=1\n\
             Select a plan for {email}:\n{list}Enter plan number (1-{}, or q to cancel): ",
        plans.len()
    );
    format!(
        "const [intro, email, plan] = {};
process.stdout.write(intro);
let typed = '';
process.stdin.setEncoding('utf8').on('data', (text) => {{
  typed += text;
  if (!typed.includes('\\n')) return;
  if (typed.trim() !== plan) process.exit(2);
  fs.mkdirSync(path.join(dir, 'antigravity-cli'), {{ recursive: true }});
  fs.writeFileSync(path.join(dir, 'antigravity-unified-session'), '');
  fs.writeFileSync(path.join(dir, 'antigravity-cli', 'antigravity-oauth-token'), JSON.stringify({{
    token: {{ access_token: 'access', refresh_token: 'refresh' }},
    id_token_email: email,
  }}));
  process.stdout.write('Signed in (' + email + ').\\n');
  process.exit(0);
}});",
        json!([intro, email, plan])
    )
}

fn assert_only_account(status: &Value, email: &str) {
    assert_eq!(status["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(status["accounts"][0]["email"], email);
}

#[tokio::test]
async fn a_browser_login_takes_the_only_plan_by_itself() {
    let root = TempDir::new();
    let agy = fake_agy(&root, &login_with_plans("team1@example.com", &["Antigravity Team"], "1"));
    let session = Arc::new(AgyAccountSession::with_root(root.to_path_buf(), Some(agy)));
    let begun = session.browser_begin().await.unwrap();
    assert_eq!(begun["method"], "browser");
    let status = wait_for_login(&session, |state| state == "complete").await;
    assert_only_account(&status, "team1@example.com");
}

#[tokio::test]
async fn a_browser_login_asks_which_of_several_plans_to_use() {
    let root = TempDir::new();
    let agy = fake_agy(&root, &login_with_plans("multi@example.com", &["Personal", "Team Pro"], "2"));
    let session = Arc::new(AgyAccountSession::with_root(root.to_path_buf(), Some(agy)));
    session.browser_begin().await.unwrap();
    let status = wait_for_login(&session, |state| state == "pending_plan").await;
    assert_eq!(status["plan_max"], 2);
    assert_eq!(status["plan_options"].as_array().unwrap().len(), 2);

    session.submit_code("2").await.unwrap();
    let status = wait_for_login(&session, |state| state == "complete").await;
    assert_only_account(&status, "multi@example.com");
}

#[tokio::test]
async fn a_failed_login_shows_the_last_line_of_its_errors() {
    let root = TempDir::new();
    let agy = fake_agy(
        &root,
        "for (let i = 0; i < 200; i++) console.log('line ' + i + ' of a long log on the other output');
const reason = Buffer.from('Error: 登录已过期\\n');
// The first part ends inside a character.
process.stderr.write(reason.subarray(0, 8));
setTimeout(() => { process.stderr.write(reason.subarray(8)); process.exitCode = 1; }, 200);",
    );
    let session = Arc::new(AgyAccountSession::with_root(root.to_path_buf(), Some(agy)));
    let _ = session.manual_begin().await;
    let status = wait_for_login(&session, |state| state.starts_with("failed:")).await;
    assert_eq!(status["login_state"], "failed: agy login 失败: Error: 登录已过期");
    let left: Vec<_> = fs::read_dir(&*root).unwrap().flatten().filter(|entry| entry.path().is_dir()).collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_login_that_another_one_replaces_is_stopped() {
    let root = TempDir::new();
    let session = AgyAccountSession::with_root(root.to_path_buf(), None);
    let begin = |id: u64| {
        let staging_dir = root.join(format!("_staging-{id}"));
        fs::create_dir_all(&staging_dir).unwrap();
        let cancel = CancellationToken::new();
        let login = PendingLogin {
            id,
            kind: LoginKind::Browser,
            staging_dir: staging_dir.clone(),
            authorization_url: None,
            plan_options: Vec::new(),
            plan_max: None,
            cancel: cancel.clone(),
            answers: mpsc::channel(1).0,
        };
        session.set_pending("pending_browser", Some(login));
        (cancel, staging_dir)
    };
    let (first, first_dir) = begin(1);
    let (second, second_dir) = begin(2);
    assert!(first.is_cancelled() && !first_dir.exists());
    assert!(!second.is_cancelled() && second_dir.exists());
    assert_eq!(session.status()["login_state"], "pending_browser");

    assert_eq!(session.cancel_login()["login_state"], "idle");
    assert!(second.is_cancelled() && !second_dir.exists());
}

#[tokio::test]
async fn a_status_check_without_an_answer_is_stopped() {
    let root = TempDir::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // Holds a connection as long as it runs.
    let hangs = format!("require('net').connect({port}, '127.0.0.1'); setTimeout(() => process.exit(), 120000);");
    let session = AgyAccountSession::with_root(root.to_path_buf(), Some(fake_agy(&root, &hangs)));
    let mut connection = None;
    let until_it_runs = async { connection = Some(listener.accept().await.unwrap().0) };
    assert!(session.login_status(&root, until_it_runs).await.is_err());
    let mut connection = connection.unwrap();
    let end = tokio::time::timeout(Duration::from_secs(50), async { connection.read(&mut [0; 1]).await }).await;
    assert!(matches!(end, Ok(Ok(0) | Err(_))), "still running: {end:?}");
}

#[test]
fn parses_cpa_and_stored_token_import_formats() {
    let cpa = r#"{
            "access_token": "ya29.abc",
            "refresh_token": "1//0refresh",
            "email": "cpa@example.com",
            "expired": "2026-12-20T12:00:00Z",
            "type": "antigravity"
        }"#;
    let parsed = parse_imported_credentials(cpa).unwrap();
    assert_eq!(parsed.access_token, "ya29.abc");
    assert_eq!(parsed.refresh_token, "1//0refresh");
    assert_eq!(parsed.token_type, "Bearer");
    assert_eq!(parsed.expiry, "2026-12-20T12:00:00Z");
    assert_eq!(parsed.auth_method, "consumer");
    assert!(!parsed.unified);
    assert_eq!(parsed.email.as_deref(), Some("cpa@example.com"));

    let stored = r#"{
            "token": {
                "access_token": "ya29.u",
                "token_type": "Bearer",
                "refresh_token": "1//0u",
                "expiry": "2026-12-20T20:00:00+08:00"
            },
            "auth_method": "consumer",
            "unified": true,
            "id_token_email": "uni@example.com"
        }"#;
    let parsed_u = parse_imported_credentials(stored).unwrap();
    assert!(parsed_u.unified);
    assert_eq!(parsed_u.email.as_deref(), Some("uni@example.com"));

    assert!(matches!(parse_imported_credentials("{}"), Err(AgyAccountError::InvalidArgument(_))));
    assert!(matches!(parse_imported_credentials("not-json"), Err(AgyAccountError::InvalidArgument(_))));
}

#[tokio::test]
async fn import_credentials_validates_with_agy_and_deduplicates_by_email() {
    let root = TempDir::new();
    let agy = fake_agy(
        &root,
        "const token = path.join(dir, 'antigravity-cli', 'antigravity-oauth-token');
const data = fs.existsSync(token) ? JSON.parse(fs.readFileSync(token, 'utf8')) : {};
if (!data.token || data.token.refresh_token === 'bad-token') {
  process.stderr.write('Error: not signed in (saved credentials are expired or revoked)\\n');
  process.exit(1);
}
process.stdout.write('Signed in as ' + data.id_token_email + ' (Google OAuth).\\n');",
    );
    let session = Arc::new(AgyAccountSession::with_root(root.to_path_buf(), Some(agy)));

    // Invalid token is rejected and leaves no accounts behind.
    let bad = r#"{"access_token":"ya29.x","refresh_token":"bad-token","email":"bad@example.com","expired":"2026-12-20T12:00:00Z"}"#;
    assert!(matches!(session.import_credentials(bad).await, Err(AgyAccountError::LoginFailed(_))));
    assert_eq!(session.status()["accounts"].as_array().unwrap().len(), 0);

    // Valid CPA export succeeds and creates an isolated slot.
    let good1 = r#"{"access_token":"ya29.v1","refresh_token":"1//0good1","email":"team@example.com","expired":"2026-12-20T12:00:00Z","type":"antigravity"}"#;
    let st1 = session.import_credentials(good1).await.unwrap();
    assert_eq!(st1["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(st1["accounts"][0]["email"], "team@example.com");
    let slot1 = st1["accounts"][0]["slot"].as_str().unwrap().to_owned();
    assert!(root.join(&slot1).join("antigravity-cli").join("antigravity-oauth-token").is_file());

    // Re-importing the same email updates credentials in place without creating a duplicate slot.
    let good2 = r#"{"access_token":"ya29.v2","refresh_token":"1//0good2","email":"TEAM@example.com","expired":"2026-12-20T13:00:00Z","type":"antigravity"}"#;
    let st2 = session.import_credentials(good2).await.unwrap();
    assert_eq!(st2["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(st2["accounts"][0]["slot"], slot1);
    let raw_tok =
        fs::read_to_string(root.join(&slot1).join("antigravity-cli").join("antigravity-oauth-token")).unwrap();
    assert!(raw_tok.contains("1//0good2"));

    #[cfg(unix)]
    for path in ["index.json", &slot1, &format!("{slot1}/antigravity-cli/antigravity-oauth-token")] {
        use std::os::unix::fs::PermissionsExt;
        let rights = fs::metadata(root.join(path)).unwrap().permissions().mode();
        assert_eq!(rights & 0o077, 0, "{path} is open to others: {rights:o}");
    }
}
