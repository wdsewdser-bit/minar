//! Pairing, keys and the rights of devices.

use super::*;

#[test]
fn pairing_one_shot_and_exact_expiration_boundary() {
    let f = Fixture::new();
    let (code, expires) = f.code(vec![DeviceScope::Read], 1, 1000);
    assert_eq!(expires, 2000);
    let (grant, token) = f.server.auth.consume(&code, "reader", "native", PairSource::Lan, 1999).unwrap();
    assert_eq!(grant.scopes, vec![DeviceScope::Read]);
    assert!(grant.token.is_none());
    assert!(f.server.auth.by_token(&token, 1999).is_ok());
    assert_eq!(err_code(f.server.auth.consume(&code, "again", "native", PairSource::Lan, 1999)), -32001);
    let (code, _) = f.code(vec![DeviceScope::Read], 1, 1000);
    assert_eq!(err_code(f.server.auth.consume(&code, "expired", "native", PairSource::Lan, 2000)), -32001);
    assert_eq!(err_code(f.server.auth.consume(&code, "expired", "native", PairSource::Lan, 2001)), -32001);
}

#[test]
fn pairing_concurrent_consumers_only_one_commits() {
    let f = Fixture::new();
    let (code, _) = f.code(vec![DeviceScope::Send], 300, 1000);
    // As many as the limit of attempts per minute lets through: every one of them reaches the database.
    let racers = 12;
    let barrier = Arc::new(Barrier::new(racers + 1));
    let handles: Vec<_> = (0..racers)
        .map(|_| {
            let auth = f.server.auth.clone();
            let code = code.clone();
            let b = barrier.clone();
            std::thread::spawn(move || {
                b.wait();
                auth.consume(&code, "racer", "native", PairSource::Lan, 1001).map_err(|error| error.code)
            })
        })
        .collect();
    barrier.wait();
    let (paired, refused): (Vec<_>, Vec<_>) = handles.into_iter().map(|h| h.join().unwrap()).partition(Result::is_ok);
    assert_eq!((paired.len(), refused.len()), (1, racers - 1));
    let count: i64 =
        f.server.auth.store.read_with(|c| Ok(c.query_row("SELECT count(*) FROM device", [], |r| r.get(0))?)).unwrap();
    assert_eq!(count, 2);
}

#[test]
fn pairing_negative_inputs_scope_attenuation_and_revoked_creator() {
    let f = Fixture::new();
    for ttl in [0, -1, 301, i64::MAX] {
        assert_eq!(err_code(f.server.auth.create_pair(&f.admin, vec![DeviceScope::Read], ttl, 1000, None)), -32602);
    }
    assert!(f.server.auth.create_pair(&f.admin, vec![], 300, 1000, None).is_err());
    let (sender, _) = f.child(vec![DeviceScope::Send]);
    assert!(sender.require(DeviceScope::Exec).is_err());
    assert_eq!(err_code(f.server.auth.create_pair(&sender, vec![DeviceScope::Read], 300, 1000, None)), -32002);
    let (code, _) = f.code(vec![DeviceScope::Read], 300, 1000);
    for (label, kind) in [("", "native"), ("label", "evil")] {
        assert!(f.server.auth.consume(&code, label, kind, PairSource::Lan, 1000).is_err());
    }
    let (manager, _) = f.child(vec![DeviceScope::Manage, DeviceScope::Read]);
    assert!(f.server.auth.create_pair(&manager, vec![DeviceScope::Exec], 300, 1000, None).is_err());
    let (orphan, _) = f.server.auth.create_pair(&manager, vec![DeviceScope::Read], 300, 1000, None).unwrap();
    f.server.auth.revoke(&f.admin, &manager.id, 1001, None).unwrap();
    assert!(f.server.auth.consume(&orphan, "orphan", "native", PairSource::Lan, 1002).is_err());
    for source in [PairSource::Lan, PairSource::Loopback] {
        assert!(f.server.auth.consume(&f.token, "remote master", "web", source, 1000).is_err());
    }
    assert!(f.server.auth.consume(&f.token, "local master", "web", PairSource::LocalPage, 1000).is_ok());
}

#[test]
fn only_domain_separated_hashes_are_stored() {
    let f = Fixture::new();
    let (code, _) = f.code(vec![DeviceScope::Read], 300, 1000);
    let (grant, token) = f.server.auth.consume(&code, "reader", "native", PairSource::Lan, 1000).unwrap();
    let hashes: Vec<String> = f
        .server
        .auth
        .store
        .read_with(|c| {
            let mut q = c.prepare("SELECT token_hash FROM device ORDER BY id")?;
            let rows = q.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap();
    assert!(hashes.contains(&auth::digest(TOKEN_DOMAIN, &token)));
    assert!(hashes.contains(&auth::digest(TOKEN_DOMAIN, &f.token)));
    assert!(!hashes.contains(&blake3::hash(token.as_bytes()).to_hex().to_string()));
    let serialized = serde_json::to_string(&grant).unwrap();
    assert!(!serialized.contains(&token));
    assert!(hashes.iter().all(|h| h != &token && h != &f.token && h.len() == 64));
    f.server.auth.store.flush().unwrap();
    let bare_code = code.replace('-', "");
    for file in ["database.sqlite", "database.sqlite-wal"] {
        let path = f.server.auth.store.root_dir().join(file);
        if let Ok(bytes) = std::fs::read(path) {
            for secret in [&token, &f.token, &code, &bare_code] {
                assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
            }
        }
    }
}

#[test]
fn revocation_expiry_and_authorization_revision_boundaries() {
    let f = Fixture::new();
    let (child, token) = f.child(vec![DeviceScope::Read]);
    let mut watcher = f.server.auth.watch(&child);
    assert!(!*watcher.borrow());
    let id = child.id.clone();
    f.server
        .auth
        .store
        .write_with(move |tx, _| {
            tx.execute("UPDATE device SET expires_at_ms=2000 WHERE id=?1", [id])?;
            Ok(())
        })
        .unwrap();
    assert!(f.server.auth.by_token(&token, 1999).is_ok());
    assert_eq!(err_code(f.server.auth.by_token(&token, 2000)), -32001);
    f.server.auth.revoke(&f.admin, &child.id, 1500, None).unwrap();
    assert!(*watcher.borrow_and_update());
    assert!(f.server.auth.by_token(&token, 1500).is_err());
    assert!(f.server.auth.current(&child, 1500).is_err());
    assert!(f.server.auth.revoke(&child, &f.admin.id, 1500, None).is_err());
    assert_eq!(err_code(f.server.auth.revoke(&f.admin, "missing", 1500, None)), -32004);
}

#[test]
fn auth_key_is_random_stable_strict_and_test_local() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("only-test");
    let key = auth::load_or_create_key(&p).unwrap();
    assert_eq!(key.len(), 64);
    assert_eq!(key, auth::load_or_create_key(&p).unwrap());
    assert_ne!(key, auth::random_secret().unwrap());
    assert_eq!(std::fs::read_to_string(p.join("auth.key")).unwrap(), key);
    let other = dir.path().join("invalid");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("auth.key"), "invalid").unwrap();
    assert!(auth::load_or_create_key(&other).is_err());
    assert_eq!(std::fs::read_to_string(other.join("auth.key")).unwrap(), "invalid");
}

#[cfg(windows)]
#[test]
fn windows_key_acl_has_one_protected_read_only_grant() {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT},
            GetAce, GetSecurityDescriptorControl, ACCESS_ALLOWED_ACE, DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED,
        },
        Storage::FileSystem::{DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE},
    };
    let dir = tempfile::tempdir().unwrap();
    auth::load_or_create_key(&dir.path().join("auth")).unwrap();
    let wide: Vec<u16> = dir.path().join("auth/auth.key").as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let mut sd = ptr::null_mut();
        let mut acl = ptr::null_mut();
        assert_eq!(
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut acl,
                ptr::null_mut(),
                &mut sd
            ),
            0
        );
        let mut control = 0;
        let mut revision = 0;
        assert_ne!(GetSecurityDescriptorControl(sd, &mut control, &mut revision), 0);
        assert_ne!(control & SE_DACL_PROTECTED, 0);
        assert_eq!((*acl).AceCount, 1);
        let mut ace = ptr::null_mut();
        assert_ne!(GetAce(acl, 0, &mut ace), 0);
        let mask = (*(ace.cast::<ACCESS_ALLOWED_ACE>())).Mask;
        assert_eq!(mask & FILE_GENERIC_READ, FILE_GENERIC_READ);
        assert_eq!(mask & (FILE_GENERIC_WRITE & !FILE_GENERIC_READ), 0);
        assert_eq!(mask & DELETE, 0);
        LocalFree(sd);
    }
}

#[test]
fn pairing_scope_reduction_and_revision_invalidate_old_grants() {
    let f = Fixture::new();
    let (manager, token) = f.child(vec![DeviceScope::Manage, DeviceScope::Read, DeviceScope::Exec]);
    let (code, _) = f.server.auth.create_pair(&manager, vec![DeviceScope::Exec], 300, 1000, None).unwrap();
    let id = manager.id.clone();
    f.server
        .auth
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE device SET scopes_json='[\"manage\",\"read\"]',auth_revision=auth_revision+1 WHERE id=?1",
                [id],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(f.server.auth.current(&manager, 1000).is_err());
    let refreshed = f.server.auth.by_token(&token, 1000).unwrap();
    assert!(!refreshed.scopes.contains(&DeviceScope::Exec));
    assert!(f.server.auth.consume(&code, "no longer granted", "native", PairSource::Lan, 1001).is_err());
    assert!(f.server.auth.create_pair(&f.admin, vec![DeviceScope::Read], 1, i64::MAX, None).is_err());
}

#[tokio::test]
async fn device_mutation_and_dedupe_rollback_atomically_on_storage_failure() {
    let f = Fixture::new();
    let (child, token) = f.child(vec![DeviceScope::Read]);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    f.server.auth.store.write_with(|tx,_|{tx.execute_batch("CREATE TEMP TRIGGER deny_command BEFORE INSERT ON command_dedupe BEGIN SELECT RAISE(ABORT,'injected failure'); END;")?;Ok(())}).unwrap();
    let pair =
        json!({"command":{"id":"atomic-pair","created_at_ms":auth::now_ms()},"scopes":["read"],"ttl_seconds":300});
    assert_eq!(call(&mut ws, "pair", "device.pair.create", pair.clone()).await["error"]["code"], -32603);
    let count: i64 = f
        .server
        .auth
        .store
        .read_with(
            |c| Ok(c.query_row("SELECT count(*) FROM pair_code WHERE consumed_at_ms IS NULL", [], |r| r.get(0))?),
        )
        .unwrap();
    assert_eq!(count, 0);
    let revoke = json!({"command":{"id":"atomic-revoke","created_at_ms":auth::now_ms()},"device_id":child.id});
    assert_eq!(call(&mut ws, "revoke", "device.revoke", revoke.clone()).await["error"]["code"], -32603);
    assert!(f.server.auth.by_token(&token, auth::now_ms()).is_ok());
    f.server
        .auth
        .store
        .write_with(|tx, _| {
            tx.execute_batch("DROP TRIGGER deny_command;")?;
            Ok(())
        })
        .unwrap();
    let accepted = call(&mut ws, "pair-retry", "device.pair.create", pair).await;
    let code = accepted["result"]["code"].as_str().unwrap();
    f.server.auth.store.flush().unwrap();
    for name in ["database.sqlite", "database.sqlite-wal"] {
        if let Ok(bytes) = std::fs::read(f.server.auth.store.root_dir().join(name)) {
            assert!(!bytes.windows(code.len()).any(|w| w == code.as_bytes()));
        }
    }
    assert_eq!(call(&mut ws, "revoke-retry", "device.revoke", revoke.clone()).await["result"], json!({"revoked":true}));
    let revision: i64 = f
        .server
        .auth
        .store
        .read_with(|c| Ok(c.query_row("SELECT auth_revision FROM device WHERE id=?1", [&child.id], |r| r.get(0))?))
        .unwrap();
    assert_eq!(call(&mut ws, "revoke-repeat", "device.revoke", revoke).await["result"], json!({"revoked":true}));
    assert_eq!(
        f.server
            .auth
            .store
            .read_with(|c| Ok(
                c.query_row("SELECT auth_revision FROM device WHERE id=?1", [&child.id], |r| r.get::<_, i64>(0))?
            ))
            .unwrap(),
        revision
    );
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[test]
fn root_administrator_device_cannot_be_revoked() {
    let f = Fixture::new();
    let err = f.server.auth.revoke(&f.admin, auth::LOCAL_ADMIN_ID, 1000, None).unwrap_err();
    assert_eq!(err.code, -32014);
    assert_eq!(err.message, "LOCAL_ADMIN_PROTECTED");
    // 根密钥仍然有效 / The root key still works.
    assert!(f.server.auth.by_token(&f.token, 1000).is_ok());
    // 普通设备照常可撤销 / Ordinary devices are still revocable.
    let (child, child_token) = f.child(vec![DeviceScope::Read]);
    f.server.auth.revoke(&f.admin, &child.id, 1000, None).unwrap();
    assert!(f.server.auth.by_token(&child_token, 1000).is_err());
}

#[tokio::test]
async fn websocket_device_mutations_dedupe_conflict_and_restart_tombstone() {
    let f = Fixture::new();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let params = json!({"command":{"id":"same","created_at_ms":auth::now_ms()},"scopes":["read"],"ttl_seconds":300});
    let first = call(&mut ws, "p1", "device.pair.create", params.clone()).await;
    assert!(first["result"]["code"].is_string());
    assert_eq!(call(&mut ws, "p2", "device.pair.create", params.clone()).await["result"], first["result"]);
    let mut conflict = params.clone();
    conflict["scopes"] = json!(["send"]);
    assert_eq!(call(&mut ws, "p3", "device.pair.create", conflict).await["error"]["code"], -32009);
    let expired = json!({"command":{"id":"old","created_at_ms":0},"scopes":["read"],"ttl_seconds":300});
    assert_eq!(call(&mut ws, "old", "device.pair.create", expired).await["error"]["code"], -32010);
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
    let mut restarted = f.server.clone();
    restarted.rpc = Arc::new(harness_server::rpc::RpcService::new());
    let ff = Fixture {
        server: restarted,
        token: f.token.clone(),
        admin: f.admin.clone(),
        _dir: tempfile::tempdir().unwrap(),
    };
    let running = Running::start(&ff).await;
    let mut ws = running.connect(Some(&ff.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    assert_eq!(call(&mut ws, "restart", "device.pair.create", params).await["error"]["code"], -32010);
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[tokio::test]
async fn websocket_revoke_of_root_administrator_is_refused_with_error_code() {
    let f = Fixture::new();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let res = call(
        &mut ws,
        "revoke-root",
        "device.revoke",
        json!({
            "device_id": auth::LOCAL_ADMIN_ID,
            "command": {"id":"cmd-root","created_at_ms": auth::now_ms()}
        }),
    )
    .await;
    assert_eq!(res["error"]["code"], json!(-32014), "{res}");
    assert_eq!(res["error"]["data"]["code_name"], json!("LOCAL_ADMIN_PROTECTED"));
    // 普通设备仍然可以撤销 / Ordinary devices remain revocable.
    let (child, _) = f.child(vec![DeviceScope::Read]);
    let ok = call(
        &mut ws,
        "revoke-child",
        "device.revoke",
        json!({
            "device_id": child.id,
            "command": {"id":"cmd-child","created_at_ms": auth::now_ms()}
        }),
    )
    .await;
    assert_eq!(ok["result"]["revoked"], json!(true), "{ok}");
    let _ = ws.close(None).await;
    drop(ws);
    running.stop().await;
}

#[tokio::test]
async fn device_list_only_returns_active_user_devices() {
    let f = Fixture::new();
    f.server
        .auth
        .store
        .write_with(|tx, _| {
            tx.execute_batch(
                "INSERT INTO device
            (id, label, client_kind, token_hash, scopes_json, created_at_ms, expires_at_ms, revoked_at_ms)
            VALUES ('internal-test', 'internal test', 'internal', 'internal-test', '[]', 1, NULL, NULL),
                   ('expired', 'Phone', 'native', 'expired', '[]', 1, 2, NULL),
                   ('revoked', 'Browser', 'web', 'revoked', '[]', 1, NULL, 2),
                   ('user-tools', 'harness-tools', 'native', 'user-tools', '[]', 1, NULL, NULL)",
            )?;
            Ok(())
        })
        .unwrap();
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let reply = call(&mut ws, "list", "device.list", json!({})).await;
    let ids: Vec<_> =
        reply["result"]["items"].as_array().unwrap().iter().map(|item| item["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["local-admin", "user-tools"]);
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}
