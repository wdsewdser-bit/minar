//! 精确来源校验、哈希凭据和一次性配对 / Exact origins, hashed credentials and one-shot pairing.
use crate::{Error, Ingress, Result};
use axum::http::{HeaderMap, Uri};
use harness_store::{Store, StoreError};
use harness_types::DeviceScope;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

/// 只为网页导航协商 HTML，API 永远返回 JSON / HTML only for page navigation; APIs remain JSON.
pub fn rejection_response(method: &axum::http::Method, path: &str, headers: &HeaderMap, error: Error) -> axum::response::Response {
    use axum::response::IntoResponse;
    let navigation = method == axum::http::Method::GET
        && !matches!(path, "/rpc" | "/healthz") && !path.starts_with("/auth/")
        && headers.get("accept").and_then(|h| h.to_str().ok())
            .is_some_and(|s| s.split(',').any(|v| v.trim().split(';').next() == Some("text/html")));
    if navigation {
        return (axum::http::StatusCode::FORBIDDEN,
            [("cache-control", "no-store"), ("x-content-type-options", "nosniff"), ("content-security-policy", "default-src 'none'; frame-ancestors 'none'")],
            axum::response::Html(r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>Harness — Access denied</title><h1>访问被拒绝 / Access denied</h1><p>Host 或 Origin 不在允许列表中。请使用启动日志中的本机地址及正确端口。 / Host or Origin is not allowed. Use the local address and exact port shown in the server log.</p></html>"#)).into_response();
    }
    error.into_response()
}

pub const TOKEN_DOMAIN: &[u8] = b"harness.device-token.v1\0";
const PAIR_DOMAIN: &[u8] = b"harness.pair-code.v1\0";
/// auth.key 对应的根设备 id / Root device id bound to auth.key.
pub const LOCAL_ADMIN_ID: &str = "local-admin";
pub const COOKIE_NAME: &str = "harness_session_8787";
pub fn cookie_name(headers: &HeaderMap) -> Result<String> {
    let host = single(headers, "host")?.unwrap_or("127.0.0.1:8787");
    let authority: axum::http::uri::Authority = host.parse().map_err(|_| Error::forbidden())?;
    Ok(format!("harness_session_{}", authority.port_u16().unwrap_or(80)))
}
/// 浏览器凭据滑动保留 400 天 / Sliding browser credential lifetime: 400 days.
pub const COOKIE_MAX_AGE: i64 = 400 * 24 * 60 * 60;
pub const COOKIE_RENEW_MS: i64 = 24 * 60 * 60 * 1000;
pub const ALL_SCOPES: [DeviceScope; 5] = [
    DeviceScope::Read,
    DeviceScope::Send,
    DeviceScope::Approve,
    DeviceScope::Manage,
    DeviceScope::Exec,
];

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before epoch")
        .as_millis() as i64
}
pub fn random_secret() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|_| Error::internal())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
pub fn digest(domain: &[u8], secret: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(domain);
    h.update(secret.as_bytes());
    h.finalize().to_hex().to_string()
}
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}
pub fn constant_time_eq_opt(actual: Option<&str>, expected: &str) -> bool {
    actual.is_some_and(|s| constant_time_eq(s.as_bytes(), expected.as_bytes()))
}
fn valid_secret(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
/// 短配对码字母表：Crockford base32，去掉易混的 I/L/O/U，32 个符号 / Crockford base32 without the confusable I/L/O/U.
pub const PAIR_CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// 手输短码：8 位、40 bit 熵、一次性、短期 / Typed short code: 8 chars, 40 bits, one-shot, short-lived.
pub fn random_pair_code() -> Result<String> {
    let mut raw = [0u8; 8];
    getrandom::getrandom(&mut raw).map_err(|_| Error::internal())?;
    Ok(raw
        .iter()
        .map(|b| PAIR_CODE_ALPHABET[(b & 31) as usize] as char)
        .collect())
}
/// 规范化手输短码：忽略分隔符与大小写，O 视作 0、I/L 视作 1 / Normalize a typed short code, ignoring dashes and case; O reads as 0, I/L as 1.
pub fn canonical_pair_code(input: &str) -> Option<String> {
    let mut out = String::with_capacity(8);
    for ch in input.chars() {
        if ch == '-' || ch == ' ' {
            continue;
        }
        if !ch.is_ascii() {
            return None;
        }
        let up = match ch.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            up => up,
        };
        if !PAIR_CODE_ALPHABET.contains(&(up as u8)) {
            return None;
        }
        out.push(up);
    }
    if out.len() == 8 {
        Some(out)
    } else {
        None
    }
}
/// 展示形式 XXXX-XXXX / Display form XXXX-XXXX.
pub fn format_pair_code(code: &str) -> String {
    match canonical_pair_code(code) {
        Some(c) => format!("{}-{}", &c[..4], &c[4..]),
        None => code.to_owned(),
    }
}
/// 短码按规范化形式哈希，长短码共用 pair_code 表 / Short codes hash over their canonical form.
fn pair_hash(code: &str) -> String {
    canonical_pair_code(code).map_or_else(|| digest(PAIR_DOMAIN, code), |c| digest(PAIR_DOMAIN, &c))
}
/// 只认回环 Origin 的本机主密钥通道 / Master key channel is loopback-origin only.
pub fn is_loopback_origin(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    // 去掉端口，方括号形式保留 IPv6 / Strip the port, keeping bracketed IPv6 intact.
    let host = if let Some(tail) = rest.strip_prefix('[') {
        tail.split(']').next().map(|h| format!("[{h}]"))
    } else {
        Some(rest.split(':').next().unwrap_or(rest).to_owned())
    };
    host.as_deref()
        .is_some_and(|h| matches!(h, "127.0.0.1" | "localhost" | "[::1]"))
}

/// 不信任转发头；远程入口必须显式登记 HTTPS Origin / Never trust forwarded headers; remote origins must use HTTPS.
#[derive(Clone)]
pub struct Allowlist {
    hosts: Vec<String>,
    origins: Vec<String>,
}
impl Allowlist {
    /// 默认回环别名，精确保留端口 / Default loopback aliases with exact ports.
    pub fn add_loopback(port: u16, hosts: &mut Vec<String>, origins: &mut Vec<String>) {
        for host in ["127.0.0.1", "localhost", "[::1]"] {
            hosts.push(format!("{host}:{port}"));
            origins.push(format!("http://{host}:{port}"));
        }
    }

    pub fn local_origin_allowed(&self, origin: &str, host: &str) -> bool {
        self.hosts.iter().filter_map(|h| h.parse::<axum::http::uri::Authority>().ok())
            .filter(|a| matches!(a.host(), "127.0.0.1" | "localhost" | "[::1]"))
            .filter_map(|a| a.port_u16()).next().is_some_and(|port| {
                let aliases = [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")];
                aliases.iter().any(|h| h == host) && aliases.iter().any(|h| origin == format!("http://{h}"))
            })
    }
    pub fn new(hosts: Vec<String>, origins: Vec<String>) -> Result<Self> {
        if hosts.is_empty()
            || hosts
                .iter()
                .any(|h| h.parse::<axum::http::uri::Authority>().is_err() || h.contains('@'))
        {
            return Err(Error::invalid());
        }
        for o in &origins {
            let u: Uri = o.parse().map_err(|_| Error::invalid())?;
            let scheme = u.scheme_str().ok_or_else(Error::invalid)?;
            let a = u.authority().ok_or_else(Error::invalid)?;
            let local = matches!(a.host(), "127.0.0.1" | "localhost" | "[::1]");
            // 明文 http 仅限回环与 RFC1918 局域网地址；公网仍强制 https / Cleartext http is loopback or RFC1918 LAN only.
            let lan = crate::lan::is_private_lan_host(a.host());
            if a.as_str().contains('@')
                || o != &format!("{scheme}://{a}")
                || (scheme != "https" && !(scheme == "http" && (local || lan)))
            {
                return Err(Error::invalid());
            }
        }
        Ok(Self { hosts, origins })
    }
    /// 只读会话 GET 的浏览器同源证明 / Browser same-origin evidence only for the read-only session GET.
    pub fn check_session_get(&self, h: &HeaderMap) -> Result<()> {
        if self.check(h)?.is_some() {
            return Ok(());
        }
        if let Some(site) = single(h, "sec-fetch-site")? {
            if site == "same-origin" {
                return Ok(());
            }
            return Err(Error::forbidden());
        }
        let raw = single(h, "referer")?.ok_or_else(Error::forbidden)?;
        let uri: Uri = raw.parse().map_err(|_| Error::forbidden())?;
        let scheme = uri.scheme_str().ok_or_else(Error::forbidden)?;
        let authority = uri.authority().ok_or_else(Error::forbidden)?;
        let origin = format!("{scheme}://{authority}");
        if self.origins.iter().any(|o| o == &origin) {
            Ok(())
        } else {
            Err(Error::forbidden())
        }
    }
    pub fn check(&self, h: &HeaderMap) -> Result<Option<String>> {
        let host = single(h, "host")?.ok_or_else(Error::forbidden)?;
        if !self.hosts.iter().any(|v| v == host) {
            return Err(Error::forbidden());
        }
        let origin = single(h, "origin")?;
        if let Some(o) = origin {
            if !self.origins.iter().any(|v| v == o) {
                return Err(Error::forbidden());
            }
        }
        Ok(origin.map(str::to_owned))
    }
}
pub fn single<'a>(h: &'a HeaderMap, key: &str) -> Result<Option<&'a str>> {
    let mut it = h.get_all(key).iter();
    let first = it
        .next()
        .map(|v| v.to_str().map_err(|_| Error::forbidden()))
        .transpose()?;
    if it.next().is_some() {
        return Err(Error::forbidden());
    }
    Ok(first)
}
pub fn browser_cookie_name(h: &HeaderMap) -> Result<String> {
    Ok(cookie_name(h)?.replacen("harness_session_", "harness_browser_", 1))
}
pub fn browser_cookie(h: &HeaderMap) -> Result<Option<String>> {
    named_cookie(h, &browser_cookie_name(h)?)
}
fn cookie(h: &HeaderMap) -> Result<Option<String>> {
    named_cookie(h, &cookie_name(h)?)
}
fn named_cookie(h: &HeaderMap, name: &str) -> Result<Option<String>> {
    let Some(raw) = single(h, "cookie")? else {
        return Ok(None);
    };
    let mut found = None;
    for piece in raw.split(';') {
        if let Some((k, v)) = piece.trim().split_once('=') {
            if k == name {
                if found.is_some() {
                    return Err(Error::unauthenticated());
                }
                found = Some(v.to_owned());
            }
        }
    }
    Ok(found)
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub label: String,
    pub scopes: Vec<DeviceScope>,
    pub auth_revision: u64,
    pub created_at_ms: i64,
    pub expires_at_ms: Option<i64>,
    pub revoked_at_ms: Option<i64>,
}
impl Device {
    pub fn require(&self, scope: DeviceScope) -> Result<()> {
        if self.scopes.contains(&scope) {
            Ok(())
        } else {
            Err(Error::forbidden())
        }
    }
}
#[derive(Serialize)]
pub struct PairGrant {
    pub device_id: String,
    pub scopes: Vec<DeviceScope>,
    pub expires_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}
pub struct RecordedCommand {
    pub device_id: String,
    pub id: String,
    pub method: String,
    pub hash: String,
    pub at: i64,
}

// 审计事件与设备变更同事务提交 / Audit events commit atomically with device changes.
macro_rules! device_event {
    ($tx:expr,$event:expr,$id:expr,$action:expr,$scopes:expr,$at:expr) => {{
        $tx.execute("UPDATE stream SET last_seq=last_seq+1 WHERE id='global'",[])?;
        $tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json) SELECT ?1,'global',last_seq,'device.changed',1,?2,?3 FROM stream WHERE id='global'",($event,$at,serde_json::json!({"device_id":$id,"action":$action,"scopes":$scopes}).to_string()))?;
        $tx.last_insert_rowid()
    }};
}
macro_rules! record_command {
    ($tx:expr,$command:expr,$result:expr,$gseq:expr) => {
        if let Some(c)=$command {$tx.execute("INSERT INTO command_dedupe(device_id,command_id,method,params_hash,accepted_result_json,accepted_gseq,created_at_ms) VALUES (?1,?2,?3,?4,?5,?6,?7)",(c.device_id,c.id,c.method,c.hash,$result,$gseq,c.at))?;}
    };
}
/// 根设备不可被普通撤销；轮换 auth.key 属于手工运维 / The root device cannot be revoked; rotating auth.key is manual.
fn reject_root_revoke(id: &str) -> Result<()> {
    if id == LOCAL_ADMIN_ID {
        Err(Error::protected())
    } else {
        Ok(())
    }
}

// Bound short-code checks without keeping credentials or an unbounded client
// map in memory. Separate local and remote budgets; normal device traffic,
// explicit admin login and existing device-token lifetimes are not affected.
#[derive(Default)]
struct PairAttempts(std::collections::VecDeque<i64>);
impl PairAttempts {
    fn admit(&mut self, at: i64) -> bool {
        while self.0.front().is_some_and(|t| at.saturating_sub(*t) >= 60_000) {
            self.0.pop_front();
        }
        if self.0.len() >= 12 { return false; }
        self.0.push_back(at);
        true
    }
}

#[derive(Clone)]
pub struct Auth {
    pub store: Store,
    connections: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    local_login: Arc<Mutex<Option<(String, i64)>>>,
    pair_attempts: Arc<Mutex<[PairAttempts; 2]>>,
}
impl Auth {
    /// A paired device can request a label and scopes but cannot mint the
    /// domain-separated ID tied to a loopback local-browser cookie.
    pub fn matches_local_browser(headers: &HeaderMap, device: &Device) -> Result<bool> {
        Ok(browser_cookie(headers)?.filter(|cookie| valid_secret(cookie))
            .is_some_and(|cookie| device.id == digest(b"harness.local-browser.v1\0", &cookie)))
    }

    pub fn new(store: Store) -> Self {
        Self {
            store,
            connections: Arc::default(),
            local_login: Arc::default(),
            pair_attempts: Arc::default(),
        }
    }
    /// 根身份只用于服务端生成配对码 / Root identity only for server-generated pairing grants.
    pub fn local_admin(&self) -> Result<Device> {
        let (id, label, scopes, auth_revision, created_at_ms, expires_at_ms, revoked_at_ms) =
            self.store.read_with(|c| Ok(c.query_row(
                "SELECT id,label,scopes_json,auth_revision,created_at_ms,expires_at_ms,revoked_at_ms FROM device WHERE id='local-admin'",
                [], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )?))?;
        Ok(Device {
            id, label, scopes: serde_json::from_str(&scopes)?, auth_revision,
            created_at_ms, expires_at_ms, revoked_at_ms,
        })
    }
    /// 只在内存保存域分离哈希；重新签发会替换旧链接 / Memory-only domain-separated hash; reissue replaces the old link.
    pub fn issue_local_login(&self, at: i64) -> Result<String> {
        let token = random_secret()?;
        let expires = at.checked_add(60_000).ok_or_else(Error::invalid)?;
        *self.local_login.lock().map_err(|_| Error::internal())? = Some((digest(b"harness.local-login.v1\0", &token), expires));
        Ok(token)
    }
    /// 入口由监听器决定，拒绝远程请求时不消费令牌 / Listener decides ingress; remote rejection does not burn the token.
    pub fn consume_local_login(&self, token: &str, loopback: bool, browser: Option<&str>, at: i64) -> Result<(PairGrant, String, String)> {
        if !loopback || !valid_secret(token) { return Err(Error::unauthenticated()); }
        {
            let mut pending = self.local_login.lock().map_err(|_| Error::internal())?;
            let valid = pending.as_ref().is_some_and(|(hash, expires)| {
                at < *expires
                    && constant_time_eq(
                        hash.as_bytes(),
                        digest(b"harness.local-login.v1\0", token).as_bytes(),
                    )
            });
            if !valid { return Err(Error::unauthenticated()); }
            *pending = None;
        }
        self.login_local_browser(browser, at)
    }
    /// 标识不是登录凭据：调用方仍须验证真实回环入口 / The identifier is not a credential; callers must enforce loopback ingress.
    pub fn login_local_browser(&self, browser: Option<&str>, at: i64) -> Result<(PairGrant, String, String)> {
        let actor = self.local_admin()?;
        actor.require(DeviceScope::Manage)?;
        self.current(&actor, at)?;
        if ALL_SCOPES.iter().any(|scope| !actor.scopes.contains(scope)) { return Err(Error::forbidden()); }
        let browser = match browser.filter(|b| valid_secret(b)) {
            Some(b) => b.to_owned(),
            None => random_secret()?,
        };
        let replacement = random_secret()?;
        let token = random_secret()?;
        let token_hash = digest(TOKEN_DOMAIN, &token);
        let event_id = random_secret()?;
        let (id, browser, reused) = self.store.write_with(move |tx, _| {
            let valid: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM device WHERE id=?1 AND auth_revision=?2 AND revoked_at_ms IS NULL AND (expires_at_ms IS NULL OR expires_at_ms>?3))", (&actor.id, actor.auth_revision, at), |r| r.get(0))?;
            if !valid { return Err(StoreError::InvalidArgument("administrator authorization changed".into())); }
            let id = digest(b"harness.local-browser.v1\0", &browser);
            // 撤销/过期只允许新建身份，绝不清除原记录的撤销标记 / Never resurrect a revoked or expired identity.
            let reusable: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM device WHERE id=?1 AND revoked_at_ms IS NULL AND (expires_at_ms IS NULL OR expires_at_ms>?2))", (&id, at), |r| r.get(0))?;
            let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM device WHERE id=?1)", [&id], |r| r.get(0))?;
            let (id, browser) = if exists && !reusable {
                (digest(b"harness.local-browser.v1\0", &replacement), replacement)
            } else { (id, browser) };
            let scopes = serde_json::to_string(&ALL_SCOPES)?;
            if reusable {
                tx.execute("UPDATE device SET token_hash=?2,auth_revision=auth_revision+1,last_seen_at_ms=?3 WHERE id=?1", (&id, token_hash, at))?;
            } else {
                tx.execute("INSERT INTO device(id,label,client_kind,token_hash,scopes_json,created_at_ms,last_seen_at_ms) VALUES (?1,'Local browser','web',?2,?3,?4,?4)", (&id, token_hash, scopes, at))?;
            }
            device_event!(tx, event_id, &id, if reusable { "reauthenticated" } else { "paired" }, ALL_SCOPES, at);
            Ok((id, browser, reusable))
        })?;
        // 旧令牌和已连接会话一并失效 / Invalidate the old token and connected sessions together.
        if reused {
            if let Some(sender) = self.connections.lock().expect("connection registry").remove(&id) {
                sender.send_replace(true);
            }
        }
        Ok((PairGrant { device_id: id, scopes: ALL_SCOPES.to_vec(), expires_at_ms: None, token: None }, token, browser))
    }
    /// A daemon has one active local CLI identity. The caller must enforce loopback ingress.
    /// As with browser login, rotate credentials, invalidate old connections, and never resurrect revocations.
    pub fn login_local_cli(&self, at: i64) -> Result<(PairGrant, String)> {
        let actor = self.local_admin()?;
        actor.require(DeviceScope::Manage)?;
        self.current(&actor, at)?;
        if ALL_SCOPES.iter().any(|scope| !actor.scopes.contains(scope)) { return Err(Error::forbidden()); }
        let replacement = format!("cli_{}", random_secret()?);
        let token = random_secret()?;
        let hash = digest(TOKEN_DOMAIN, &token);
        let event_id = random_secret()?;
        let (id, reused) = self.store.write_with(move |tx, _| {
            let valid: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM device WHERE id=?1 AND auth_revision=?2 AND revoked_at_ms IS NULL AND (expires_at_ms IS NULL OR expires_at_ms>?3))", (&actor.id, actor.auth_revision, at), |r| r.get(0))?;
            if !valid { return Err(StoreError::InvalidArgument("administrator authorization changed".into())); }
            let mut q = tx.prepare("SELECT d.id FROM meta m JOIN device d ON d.id=json_extract(m.value_json,'$') WHERE m.key='local_cli_device' AND d.client_kind='native' AND d.revoked_at_ms IS NULL AND (d.expires_at_ms IS NULL OR d.expires_at_ms>?1)")?;
            let mut rows = q.query([at])?;
            let existing = if let Some(row) = rows.next()? { Some(row.get::<_, String>(0)?) } else { None };
            drop(rows); drop(q);
            let reused = existing.is_some();
            let id = existing.unwrap_or(replacement);
            if reused {
                tx.execute("UPDATE device SET token_hash=?2,auth_revision=auth_revision+1,last_seen_at_ms=?3 WHERE id=?1", (&id, &hash, at))?;
            } else {
                tx.execute("INSERT INTO device(id,label,client_kind,token_hash,scopes_json,created_at_ms,last_seen_at_ms) VALUES (?1,'CLI','native',?2,?3,?4,?4)", (&id, &hash, serde_json::to_string(&ALL_SCOPES)?, at))?;
                tx.execute("INSERT INTO meta(key,value_json) VALUES ('local_cli_device',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json", [serde_json::to_string(&id)?])?;
            }
            device_event!(tx, event_id, &id, if reused { "reauthenticated" } else { "paired" }, ALL_SCOPES, at);
            Ok((id, reused))
        })?;
        if reused {
            if let Some(sender) = self.connections.lock().expect("connection registry").remove(&id) { sender.send_replace(true); }
        }
        Ok((PairGrant { device_id: id, scopes: ALL_SCOPES.to_vec(), expires_at_ms: None, token: None }, token))
    }
    /// 每设备每天至多续期一次，持久化节流跨重启生效 / Persisted per-device daily throttle survives restarts.
    pub fn renew_cookie(
        &self,
        headers: &HeaderMap,
        ingress: Ingress,
        at: i64,
    ) -> Result<Option<String>> {
        let token = cookie(headers)?.ok_or_else(Error::unauthenticated)?;
        let device = self.cookie_session(headers, ingress, at)?;
        // Fast read-only pre-check: avoid taking the SQLite write lock on every
        // /auth/session and /rpc upgrade when the renewal window has not elapsed.
        let device_id = device.id.clone();
        let needs_renew = self.store.read_with(move |c| {
            let mut q = c.prepare(
                "SELECT last_seen_at_ms FROM device WHERE id=?1 AND revoked_at_ms IS NULL AND (expires_at_ms IS NULL OR expires_at_ms>?2)",
            )?;
            let mut rows = q.query((&device_id, at))?;
            Ok(match rows.next()? {
                Some(r) => r.get::<_, Option<i64>>(0)?.is_none_or(|ts| ts <= at - COOKIE_RENEW_MS),
                None => false,
            })
        })?;
        if !needs_renew {
            return Ok(None);
        }
        let changed = self.store.write_with(move |tx, _| Ok(tx.execute(
            "UPDATE device SET last_seen_at_ms=?2 WHERE id=?1 AND revoked_at_ms IS NULL AND (expires_at_ms IS NULL OR expires_at_ms>?2) AND (last_seen_at_ms IS NULL OR last_seen_at_ms<=?3)",
            (&device.id, at, at - COOKIE_RENEW_MS),
        )?))?;
        Ok((changed > 0).then_some(token))
    }
    pub fn bootstrap(&self, secret: &str, at: i64) -> Result<()> {
        if !valid_secret(secret) {
            return Err(Error::invalid());
        }
        let hash = digest(TOKEN_DOMAIN, secret);
        self.store.write_with(move |tx,_| {
            tx.execute("INSERT OR IGNORE INTO device(id,label,client_kind,token_hash,scopes_json,created_at_ms) VALUES ('local-admin','Local administrator','native',?1,?2,?3)", (&hash,serde_json::to_string(&ALL_SCOPES)?,at))?;
            let ok: bool = tx.query_row("SELECT token_hash=?1 FROM device WHERE id='local-admin'",[&hash],|r| r.get(0))?;
            if !ok { return Err(StoreError::InvalidArgument("administrator key mismatch".into())); } Ok(())
        })?;
        Ok(())
    }
    pub fn authenticate(
        &self,
        headers: &HeaderMap,
        origin: Option<&str>,
        ingress: Ingress,
        at: i64,
    ) -> Result<Device> {
        if single(headers, "origin")? != origin {
            return Err(Error::forbidden());
        }
        let token = if origin.is_some() {
            // 浏览器只认 Cookie，Bearer 不能覆盖它 / Browser credentials are cookie-only, never Bearer.
            if single(headers, "authorization")?.is_some() {
                return Err(Error::forbidden());
            }
            cookie(headers)?.ok_or_else(Error::unauthenticated)?
        } else {
            let raw = single(headers, "authorization")?.ok_or_else(Error::unauthenticated)?;
            raw.strip_prefix("Bearer ")
                .ok_or_else(Error::unauthenticated)?
                .to_owned()
        };
        self.by_token_for_ingress(&token, ingress, at)
    }
    /// 仅给经过同源检查的只读 GET 使用，不给无 Origin 的 RPC 使用 / Only for same-origin-validated read-only GET, never Origin-less RPC.
    pub fn cookie_session(
        &self,
        headers: &HeaderMap,
        ingress: Ingress,
        at: i64,
    ) -> Result<Device> {
        if single(headers, "authorization")?.is_some() {
            return Err(Error::forbidden());
        }
        let token = cookie(headers)?.ok_or_else(Error::unauthenticated)?;
        self.by_token_for_ingress(&token, ingress, at)
    }
    fn by_token_for_ingress(&self, token: &str, ingress: Ingress, at: i64) -> Result<Device> {
        let device = self.by_token(token, at)?;
        if ingress.lan && device.id == LOCAL_ADMIN_ID {
            return Err(Error::unauthenticated());
        }
        Ok(device)
    }
    /// Raw token lookup; request handlers must use ingress-aware authentication.
    pub fn by_token(&self, token: &str, at: i64) -> Result<Device> {
        if !valid_secret(token) {
            return Err(Error::unauthenticated());
        }
        let hash = digest(TOKEN_DOMAIN, token);
        let device = self.store.read_with(|c| {
            let mut q = c.prepare("SELECT id,label,scopes_json,auth_revision,created_at_ms,expires_at_ms,revoked_at_ms FROM device WHERE token_hash=?1")?;
            let mut rows = q.query([hash])?;
            if let Some(r) = rows.next()? { Ok(Some(Device { id:r.get(0)?,label:r.get(1)?,scopes:serde_json::from_str(&r.get::<_,String>(2)?)?,auth_revision:r.get(3)?,created_at_ms:r.get(4)?,expires_at_ms:r.get(5)?,revoked_at_ms:r.get(6)? })) } else { Ok(None) }
        })?.ok_or_else(Error::unauthenticated)?;
        if device.revoked_at_ms.is_some() || device.expires_at_ms.is_some_and(|e| at >= e) {
            return Err(Error::unauthenticated());
        }
        Ok(device)
    }
    pub fn current(&self, device: &Device, at: i64) -> Result<()> {
        let valid: bool = self.store.read_with(|c| Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM device WHERE id=?1 AND auth_revision=?2 AND revoked_at_ms IS NULL AND (expires_at_ms IS NULL OR expires_at_ms>?3))",(&device.id,device.auth_revision,at),|r|r.get(0))?))?;
        if valid {
            Ok(())
        } else {
            Err(Error::unauthenticated())
        }
    }
    /// 活跃吊销监听数，用于诊断及不读取客户端的关闭回归 / Active revocation listeners for diagnostics and no-read client shutdown regression.
    pub fn connection_count(&self, device: &Device) -> usize {
        self.connections
            .lock()
            .expect("connection registry")
            .get(&device.id)
            .map_or(0, watch::Sender::receiver_count)
    }
    pub fn watch(&self, device: &Device) -> watch::Receiver<bool> {
        let mut guard = self.connections.lock().expect("connection registry");
        guard.retain(|_, tx| tx.receiver_count() > 0);
        guard
            .entry(device.id.clone())
            .or_insert_with(|| watch::channel(false).0)
            .subscribe()
    }
    pub fn prune_disconnected(&self, device_id: &str) {
        let mut guard = self.connections.lock().expect("connection registry");
        if guard.get(device_id).is_some_and(|tx| tx.receiver_count() == 0) {
            guard.remove(device_id);
        }
    }
    pub fn revoke(&self, actor: &Device, id: &str, at: i64) -> Result<()> {
        self.revoke_recorded(actor, id, at, None)
    }
    pub fn revoke_recorded(
        &self,
        actor: &Device,
        id: &str,
        at: i64,
        command: Option<RecordedCommand>,
    ) -> Result<()> {
        actor.require(DeviceScope::Manage)?;
        self.current(actor, at)?;
        reject_root_revoke(id)?;
        self.revoke_inner(id, at, Some(actor.clone()), command)
    }
    pub fn revoke_session(&self, id: &str, at: i64) -> Result<()> {
        reject_root_revoke(id)?;
        self.revoke_inner(id, at, None, None)
    }
    fn revoke_inner(
        &self,
        id: &str,
        at: i64,
        actor: Option<Device>,
        command: Option<RecordedCommand>,
    ) -> Result<()> {
        let id_owned = id.to_owned();
        let event_id = random_secret()?;
        let status=self.store.write_with(move |tx,_| {
            if let Some(a)=actor {
                let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM device WHERE id=?1 AND auth_revision=?2 AND revoked_at_ms IS NULL AND (expires_at_ms IS NULL OR expires_at_ms>?3))",(&a.id,a.auth_revision,at),|r|r.get(0))?;
                if !valid {return Ok(-1);}
            }
            let exists:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM device WHERE id=?1)",[&id_owned],|r|r.get(0))?;
            if !exists {return Ok(0);}
            let changed=tx.execute("UPDATE device SET revoked_at_ms=?2,auth_revision=auth_revision+1 WHERE id=?1 AND revoked_at_ms IS NULL",(&id_owned,at))?;
            let gseq=if changed>0 {device_event!(tx,event_id,&id_owned,"revoked",serde_json::Value::Null,at)}else{tx.query_row("SELECT COALESCE(MAX(gseq),0) FROM event",[],|r|r.get::<_,i64>(0))?};
            record_command!(tx,command,"{\"revoked\":true}",gseq);Ok(1)
        })?;
        if status < 0 {
            return Err(Error::unauthenticated());
        }
        if status == 0 {
            return Err(Error::not_found());
        }
        if let Some(sender) = self
            .connections
            .lock()
            .expect("connection registry")
            .remove(id)
        {
            sender.send_replace(true);
        }
        Ok(())
    }
    pub fn create_pair(
        &self,
        actor: &Device,
        scopes: Vec<DeviceScope>,
        ttl: i64,
        at: i64,
    ) -> Result<(String, i64)> {
        self.create_pair_recorded(actor, scopes, ttl, at, None)
    }
    /// 手输短码配对（手机输入或扫码）/ Short typed code pairing for phones.
    pub fn create_pair_short(
        &self,
        actor: &Device,
        scopes: Vec<DeviceScope>,
        ttl: i64,
        at: i64,
    ) -> Result<(String, i64)> {
        let code = format_pair_code(&random_pair_code()?);
        self.create_pair_code_recorded(actor, scopes, ttl, at, code, None)
    }
    pub fn create_pair_recorded(
        &self,
        actor: &Device,
        scopes: Vec<DeviceScope>,
        ttl: i64,
        at: i64,
        command: Option<RecordedCommand>,
    ) -> Result<(String, i64)> {
        let code = random_secret()?;
        self.create_pair_code_recorded(actor, scopes, ttl, at, code, command)
    }
    pub fn create_pair_short_recorded(
        &self,
        actor: &Device,
        scopes: Vec<DeviceScope>,
        ttl: i64,
        at: i64,
        command: Option<RecordedCommand>,
    ) -> Result<(String, i64)> {
        let code = format_pair_code(&random_pair_code()?);
        self.create_pair_code_recorded(actor, scopes, ttl, at, code, command)
    }
    fn create_pair_code_recorded(
        &self,
        actor: &Device,
        scopes: Vec<DeviceScope>,
        ttl: i64,
        at: i64,
        code: String,
        command: Option<RecordedCommand>,
    ) -> Result<(String, i64)> {
        actor.require(DeviceScope::Manage)?;
        self.current(actor, at)?;
        if scopes.is_empty()
            || scopes.iter().any(|s| !actor.scopes.contains(s))
            || !(1..=300).contains(&ttl)
        {
            return Err(Error::invalid());
        }
        let hash = pair_hash(&code);
        let actor = actor.clone();
        let expires = at.checked_add(ttl * 1000).ok_or_else(Error::invalid)?;
        let created=self.store.write_with(move |tx,_| {
            let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM device WHERE id=?1 AND auth_revision=?2 AND revoked_at_ms IS NULL AND (expires_at_ms IS NULL OR expires_at_ms>?3))",(&actor.id,actor.auth_revision,at),|r|r.get(0))?;
            if !valid {return Ok(false);}
            // Purge in small batches on infrequent pairing, not on every RPC.
            // Active devices keep their idempotency receipts indefinitely.
            tx.execute("DELETE FROM pair_code WHERE rowid IN (
                SELECT rowid FROM pair_code WHERE expires_at_ms<=?1 OR consumed_at_ms IS NOT NULL LIMIT 128)", [at])?;
            tx.execute("DELETE FROM command_dedupe WHERE rowid IN (
                SELECT c.rowid FROM device d CROSS JOIN command_dedupe c
                WHERE d.revoked_at_ms IS NOT NULL AND d.revoked_at_ms<?1 AND c.device_id=d.id LIMIT 128)",
                [at.saturating_sub(30 * 86_400_000)])?;
            tx.execute("INSERT INTO pair_code(code_hash,created_by_device_id,scopes_json,expires_at_ms) VALUES (?1,?2,?3,?4)",(hash,actor.id,serde_json::to_string(&scopes)?,expires))?;
            let gseq:i64=tx.query_row("SELECT COALESCE(MAX(gseq),0) FROM event",[],|r|r.get(0))?;
            record_command!(tx,command,"{\"secret_result_expired\":true}",gseq);Ok(true)
        })?;
        if !created {
            return Err(Error::unauthenticated());
        }
        Ok((code, expires))
    }
    /// `loopback` 必须来自真实回环链路，不能只看可伪造的 Origin 头 / `loopback` must come from the real ingress, never a client header.
    pub fn consume(
        &self,
        secret: &str,
        label: &str,
        kind: &str,
        loopback: bool,
        at: i64,
    ) -> Result<(PairGrant, String)> {
        self.consume_at_ingress(secret, label, kind, loopback, loopback, at)
    }
    /// `loopback_ingress` 只按真实入口选择短码限流预算 / `loopback_ingress` picks the short-code budget from the real ingress only.
    pub fn consume_at_ingress(
        &self,
        secret: &str,
        label: &str,
        kind: &str,
        loopback: bool,
        loopback_ingress: bool,
        at: i64,
    ) -> Result<(PairGrant, String)> {
        let short = canonical_pair_code(secret).is_some();
        if !(short || valid_secret(secret))
            || label.trim().is_empty()
            || label.len() > 256
            || !matches!(kind, "web" | "native")
        {
            return Err(Error::invalid());
        }
        if short && !self.pair_attempts.lock().map_err(|_| Error::internal())?[usize::from(loopback_ingress)].admit(at) {
            return Err(Error::rpc(-32001, "PAIR_CODE_RATE_LIMITED"));
        }
        if !loopback && !short && self.by_token(secret, at).is_ok_and(|d| d.id == LOCAL_ADMIN_ID) {
            return Err(Error::rpc(-32001, "MASTER_KEY_LOOPBACK_ONLY"));
        }
        let code_hash = pair_hash(secret);
        let master_hash = digest(TOKEN_DOMAIN, secret);
        let token = random_secret()?;
        let token_hash = digest(TOKEN_DOMAIN, &token);
        let id = random_secret()?;
        let label = label.to_owned();
        let kind = kind.to_owned();
        let id2 = id.clone();
        let event_id = random_secret()?;
        let scopes=self.store.write_with(move |tx,_| {
            let mut q=tx.prepare("SELECT p.scopes_json,d.scopes_json FROM pair_code p JOIN device d ON d.id=p.created_by_device_id WHERE p.code_hash=?1 AND p.consumed_at_ms IS NULL AND p.expires_at_ms>?2 AND d.revoked_at_ms IS NULL AND (d.expires_at_ms IS NULL OR d.expires_at_ms>?2)")?;
            let mut rows=q.query((&code_hash,at))?;
            let scopes=if let Some(r)=rows.next()? {
                let granted:String=r.get(0)?;let creator:Vec<DeviceScope>=serde_json::from_str(&r.get::<_,String>(1)?)?;let wanted:Vec<DeviceScope>=serde_json::from_str(&granted)?;
                if wanted.iter().any(|s|!creator.contains(s)) {return Ok(None);}Some(granted)
            } else {None};drop(rows);drop(q);
            let is_pair=scopes.is_some();
            let scopes=match scopes {Some(s)=>s,None=> {
                let valid: bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM device WHERE id='local-admin' AND token_hash=?1 AND revoked_at_ms IS NULL)",[master_hash],|r|r.get(0))?;
                // 主密钥只在真实回环链路上生效；局域网请求即使伪造回环 Origin 也拿不到管理员 / Master key only on a real loopback ingress.
                if short || !loopback || !valid {return Ok(None);} serde_json::to_string(&ALL_SCOPES)?
            }};
            tx.execute("INSERT INTO device(id,label,client_kind,token_hash,scopes_json,created_at_ms,last_seen_at_ms) VALUES (?1,?2,?3,?4,?5,?6,?6)",(&id2,label,kind,token_hash,&scopes,at))?;
            if is_pair {tx.execute("UPDATE pair_code SET consumed_at_ms=?2,consumed_by_device_id=?3 WHERE code_hash=?1",(code_hash,at,&id2))?;}
            let scopes:Vec<DeviceScope>=serde_json::from_str(&scopes)?;
            device_event!(tx,event_id,&id2,"paired",&scopes,at);
            Ok(Some(scopes))
        })?.ok_or_else(Error::unauthenticated)?;
        Ok((
            PairGrant {
                device_id: id,
                scopes,
                expires_at_ms: None,
                token: None,
            },
            token,
        ))
    }
    pub fn csrf(&self, device: &Device) -> String {
        // 种子由已持久化的主密钥派生（不另存第二份秘密），热切到新进程后旧页面的令牌仍然有效。
        // 未调用 init_csrf_seed（如测试）时退回进程内随机种子。
        // Seed derived from the persisted master key (no second stored secret) so tokens survive a hot switch;
        // falls back to a per-process random seed when init_csrf_seed was not called (tests).
        let seed = CSRF_SEED.get_or_init(|| random_secret().expect("OS entropy unavailable"));
        csrf_token(seed, device)
    }
}

static CSRF_SEED: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// 启动时（冷启动和热切都要）用主密钥初始化 CSRF 种子；只生效一次。
/// Initialise the CSRF seed from the master key at startup (cold and hot); first call wins.
pub fn init_csrf_seed(master_key: &str) {
    let _ = CSRF_SEED.set(csrf_seed_from_key(master_key));
}

fn csrf_seed_from_key(master_key: &str) -> String {
    digest(b"harness.csrf-seed.v1\0", master_key)
}

fn csrf_token(seed: &str, device: &Device) -> String {
    digest(b"harness.csrf.v1\0", &format!("{seed}:{}:{}", device.id, device.auth_revision))
}

#[cfg(test)]
mod csrf_seed_tests {
    use super::*;
    #[test]
    fn csrf_seed_is_stable_across_processes_for_the_same_key() {
        let key = "k".repeat(64);
        assert_eq!(csrf_seed_from_key(&key), csrf_seed_from_key(&key));
        assert_ne!(csrf_seed_from_key(&key), csrf_seed_from_key(&"j".repeat(64)));
        assert_ne!(csrf_seed_from_key(&key), digest(TOKEN_DOMAIN, &key), "seed must not equal the stored token hash");
    }
}

/// 仅在调用者指定的目录操作，测试不访问真实家目录 / Only touch the supplied directory, never the real home in tests.
pub fn load_or_create_key(directory: &Path) -> Result<String> {
    use std::{fs, io::Write};
    fs::create_dir_all(directory).map_err(|_| Error::internal())?;
    secure_path(directory, true)?;
    let path = directory.join("auth.key");
    if path.exists() {
        secure_path(&path, false)?;
        let key = fs::read_to_string(&path).map_err(|_| Error::internal())?;
        if !valid_secret(&key) {
            return Err(Error::invalid());
        }
        return Ok(key);
    }
    let key = random_secret()?;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path).map_err(|_| Error::internal())?;
    file.write_all(key.as_bytes())
        .map_err(|_| Error::internal())?;
    file.sync_all().map_err(|_| Error::internal())?;
    drop(file);
    secure_path(&path, false)?;
    Ok(key)
}
#[cfg(unix)]
fn secure_path(path: &Path, directory: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(if directory { 0o700 } else { 0o400 }),
    )
    .map_err(|_| Error::internal())
}
#[cfg(windows)]
fn secure_path(path: &Path, directory: bool) -> Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, LocalFree},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            },
            GetTokenInformation, SetFileSecurityW, TokenUser, DACL_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };
    // 所有权限定的受保护 DACL，移除继承 / Protected owner-only DACL, no inherited grants.
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(Error::internal());
        }
        let mut needed = 0;
        GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
        let mut data = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            data.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return Err(Error::internal());
        }
        let user = &*(data.as_ptr().cast::<TOKEN_USER>());
        let mut sid = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid) == 0 {
            return Err(Error::internal());
        }
        let mut len = 0;
        while *sid.add(len) != 0 {
            len += 1;
        }
        let sid_text = String::from_utf16_lossy(std::slice::from_raw_parts(sid, len));
        LocalFree(sid.cast());
        let rights = if directory { "OICI;FA" } else { ";FR" };
        let sddl: Vec<u16> = format!("D:P(A;{rights};;;{sid_text})")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut sd = ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut sd,
            ptr::null_mut(),
        ) == 0
        {
            return Err(Error::internal());
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = SetFileSecurityW(
            wide.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            sd,
        );
        LocalFree(sd);
        if ok == 0 {
            return Err(Error::internal());
        }
        Ok(())
    }
}

#[test]
fn pairing_window_is_bounded_and_reopens_without_timers() {
    let mut attempts = PairAttempts::default();
    for now in 0..12 { assert!(attempts.admit(now)); }
    assert!(!attempts.admit(59_999));
    assert!(attempts.admit(60_000));
    assert!(!attempts.admit(60_000));
    assert!(attempts.admit(60_001));
    assert_eq!(attempts.0.len(), 12);
}

#[test]
fn typed_pair_codes_map_confusable_letters_to_digits() {
    assert_eq!(canonical_pair_code("IOAO-BLCO").as_deref(), Some("10A0B1C0"));
    assert_eq!(canonical_pair_code("ioao blco").as_deref(), Some("10A0B1C0"));
    assert_eq!(canonical_pair_code("UUUU-UUUU"), None);
}
