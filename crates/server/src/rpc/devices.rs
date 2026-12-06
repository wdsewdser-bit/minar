//! Device administration and idempotent device commands.

use harness_types::{DeviceScope::*, RpcMethod::*};

use super::registry::Route;
use crate::{
    auth::{self, Device},
    Error, Result, Server,
};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Mutex};

const DEVICE_PAIR_CREATE: super::registry::Handler = handler!(|server, device, method, params| {
    server
        .rpc
        .device_commands
        .mutation(server, device, method, params)
});

pub(super) const ROUTES: &[Route] = &[
    Route::core(DevicePairCreate, Manage, DEVICE_PAIR_CREATE),
    Route::core(
        DeviceList,
        Manage,
        handler!(|server, _, _, _| {
            let now = auth::now_ms();
            let items = server.auth.store.read_with(|c| {
                let mut q = c.prepare(
                    "SELECT id, label, scopes_json, created_at_ms, last_seen_at_ms, revoked_at_ms
                     FROM device
                     WHERE client_kind != 'internal' AND revoked_at_ms IS NULL
                       AND (expires_at_ms IS NULL OR expires_at_ms > ?1)
                     ORDER BY id",
                )?;
                let mut rows = q.query([now])?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    out.push(json!({
                        "id": r.get::<_, String>(0)?,
                        "label": r.get::<_, String>(1)?,
                        "scopes": serde_json::from_str::<Value>(&r.get::<_, String>(2)?)?,
                        "created_at_ms": r.get::<_, i64>(3)?,
                        "last_seen_ms": r.get::<_, Option<i64>>(4)?,
                        "revoked_at_ms": r.get::<_, Option<i64>>(5)?,
                    }));
                }
                Ok(out)
            })?;
            Ok(json!({"items":items}))
        }),
    ),
    Route::core(DeviceRevoke, Manage, DEVICE_PAIR_CREATE),
];

struct Cached {
    hash: String,
    result: Value,
    at: i64,
}
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), canonical(&map[k])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        _ => value.clone(),
    }
}

#[derive(Default)]
pub(super) struct CommandCache(Mutex<HashMap<(String, String), Cached>>);

impl CommandCache {
    fn mutation(
        &self,
        server: &Server,
        device: &Device,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        let command = params.get("command").ok_or_else(Error::invalid)?;
        let id = command
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .ok_or_else(Error::invalid)?;
        let at = command
            .get("created_at_ms")
            .and_then(Value::as_i64)
            .ok_or_else(Error::invalid)?;
        let now = auth::now_ms();
        if at > now + 60_000 || at < now - 24 * 3600 * 1000 {
            return Err(Error::rpc(-32010, "COMMAND_EXPIRED"));
        }
        let hash =
            blake3::hash(serde_json::to_string(&canonical(&json!([method, params])))?.as_bytes())
                .to_hex()
                .to_string();
        let key = (device.id.clone(), id.to_owned());
        let mut cache = self.0.lock().expect("RPC commands");
        if let Some(c) = cache.get(&key) {
            if c.hash != hash {
                return Err(Error::rpc(-32009, "COMMAND_CONFLICT"));
            }
            return Ok(c.result.clone());
        }
        let old=server.auth.store.read_with(|c| {
            let mut q=c.prepare("SELECT params_hash,accepted_result_json FROM command_dedupe WHERE device_id=?1 AND command_id=?2")?;let mut rows=q.query((&device.id,id))?;
            Ok(if let Some(r)=rows.next()? {Some((r.get::<_,String>(0)?,r.get::<_,String>(1)?))}else{None})
        })?;
        if let Some((old, result)) = old {
            if old != hash {
                return Err(Error::rpc(-32009, "COMMAND_CONFLICT"));
            }
            if method == "device.pair.create" {
                return Err(Error::rpc(-32010, "COMMAND_EXPIRED"));
            }
            return Ok(serde_json::from_str(&result)?);
        }
        let record = auth::RecordedCommand {
            device_id: device.id.clone(),
            id: id.to_owned(),
            method: method.to_owned(),
            hash: hash.clone(),
            at: now,
        };
        let result = match method {
            "device.pair.create" => {
                let scopes = serde_json::from_value(
                    params.get("scopes").cloned().ok_or_else(Error::invalid)?,
                )?;
                let ttl = params
                    .get("ttl_seconds")
                    .and_then(Value::as_i64)
                    .ok_or_else(Error::invalid)?;
                let (code, expires) = server.auth.create_pair_short_recorded(
                    device,
                    scopes,
                    ttl,
                    now,
                    Some(record),
                )?;
                // 手输短码 8 位 40 bit，一次性且短期；URL 片段不进请求行与日志 / 8-char one-shot code; the URL fragment never reaches the request line or logs.
                server.phone_pair_info(&code, expires)
            }
            "device.revoke" => {
                let id = params
                    .get("device_id")
                    .and_then(Value::as_str)
                    .ok_or_else(Error::invalid)?;
                server.auth.revoke_recorded(device, id, now, Some(record))?;
                json!({"revoked":true})
            }
            _ => return Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED")),
        };
        cache.retain(|_, c| now.saturating_sub(c.at) < 300_000);
        if cache.len() >= 4096 {
            if let Some(key) = cache.keys().next().cloned() {
                cache.remove(&key);
            }
        }
        cache.insert(
            key,
            Cached {
                hash,
                result: result.clone(),
                at: now,
            },
        );
        Ok(result)
    }
}
