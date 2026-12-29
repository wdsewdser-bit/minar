//! `harness session`: create, change and show a session.

use super::{options::Options, rpc::Rpc, Error, Result};
use serde_json::{json, Value};

fn parse_feature_value(raw: &str) -> Value {
    match raw {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "null" => Value::Null,
        _ => raw.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::String(raw.to_owned())),
    }
}
fn parse_features_map(features: &[String], features_json: Option<&str>) -> Result<Option<Value>> {
    if features.is_empty() && features_json.is_none() {
        return Ok(None);
    }
    let mut map = match features_json {
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(obj)) => obj,
            _ => return Err(Error::usage("--features-json expects a JSON object")),
        },
        None => serde_json::Map::new(),
    };
    for item in features {
        for pair in item.split(',') {
            let pair = pair.trim();
            if pair.is_empty() {
                continue;
            }
            let (k, v) =
                pair.split_once('=').ok_or_else(|| Error::usage("Invalid --features entry; expected key=value"))?;
            let key = k.trim();
            if key.is_empty() {
                return Err(Error::usage("Invalid --features key"));
            }
            map.insert(key.to_owned(), parse_feature_value(v.trim()));
        }
    }
    Ok(Some(Value::Object(map)))
}
/// Build a manual `auto_tier_selection` patch without silently downgrading tier/effort to `low`.
fn build_no_auto_tier_selection(tier: Option<&str>, effort: Option<&str>, current: Option<&Value>) -> Value {
    let summary = current.map(|c| &c["summary"]);
    let resolved_tier = tier
        .filter(|s| !s.is_empty())
        .or_else(|| summary.and_then(|s| s["baseline_tier"].as_str()).filter(|s| !s.is_empty()))
        .or_else(|| summary.and_then(|s| s["auto_tier_selection"]["baseline_tier"].as_str()).filter(|s| !s.is_empty()))
        .or_else(|| current.and_then(|c| c["auto_tier_selection"]["baseline_tier"].as_str()).filter(|s| !s.is_empty()))
        .unwrap_or("med");
    let resolved_effort = effort
        .filter(|s| !s.is_empty())
        .or_else(|| summary.and_then(|s| s["thinking"].as_str()).filter(|s| !s.is_empty()))
        .or_else(|| {
            summary.and_then(|s| s["auto_tier_selection"]["baseline_effort"].as_str()).filter(|s| !s.is_empty())
        })
        .or_else(|| {
            current.and_then(|c| c["auto_tier_selection"]["baseline_effort"].as_str()).filter(|s| !s.is_empty())
        })
        .unwrap_or("medium");
    json!({
        "tier_auto": false,
        "effort_auto": false,
        "baseline_tier": resolved_tier,
        "baseline_effort": resolved_effort,
    })
}

pub(super) async fn execute_session(options: Options, rpc: &mut Rpc) -> Result<i32> {
    let sub = options.prompt.as_deref().unwrap_or("");
    let features_val = parse_features_map(&options.features, options.features_json.as_deref())?;
    match sub {
        "create" => {
            let cwd = options.cwd.unwrap_or(std::env::current_dir()?);
            let cwd = std::fs::canonicalize(cwd)?;
            let mut params = json!({
                "workspace_path": cwd,
                "title": options.title.unwrap_or_else(|| "CLI".into()),
            });
            if let Some(fv) = features_val {
                params["features_override"] = fv;
            }
            if let Some(t) = &options.tier {
                params["baseline_tier"] = json!(t);
            }
            if let Some(p) = &options.policy {
                params["policy_id"] = json!(p);
            }
            let created = rpc.mutate("session.create", params).await?;
            let sid = created["session_id"]
                .as_str()
                .ok_or_else(|| Error::client("session.create returned no session_id"))?
                .to_owned();
            if options.effort.is_some() || options.no_auto_tier {
                let mut patch = serde_json::Map::new();
                if let Some(t) = &options.tier {
                    patch.insert("baseline_tier".into(), json!(t));
                }
                if let Some(e) = &options.effort {
                    patch.insert("thinking".into(), json!(e));
                }
                let mut expected_seq = created["seq"].as_str().unwrap_or("1").to_owned();
                if options.no_auto_tier {
                    // When --tier or --effort is omitted, fetch the session's actual server-assigned
                    // baseline tier and thinking effort instead of silently downgrading to `low`.
                    let current = if options.tier.is_none() || options.effort.is_none() {
                        let fetched = rpc.call("session.get", json!({"session_id": sid})).await?;
                        if let Some(rev) = fetched["view_revision"].as_str() {
                            expected_seq = rev.to_owned();
                        }
                        Some(fetched)
                    } else {
                        None
                    };
                    patch.insert(
                        "auto_tier_selection".into(),
                        build_no_auto_tier_selection(
                            options.tier.as_deref(),
                            options.effort.as_deref(),
                            current.as_ref(),
                        ),
                    );
                }
                rpc.mutate(
                    "session.update",
                    json!({
                        "session_id": sid,
                        "expected_seq": expected_seq,
                        "patch": Value::Object(patch),
                    }),
                )
                .await?;
            }
            if options.json {
                println!("{}", serde_json::to_string_pretty(&created).map_err(|e| Error::client(e.to_string()))?);
            } else {
                println!("{sid}");
            }
            Ok(0)
        }
        "set" => {
            let sid = options
                .session
                .or(options.target_id)
                .ok_or_else(|| Error::usage("session set requires a session ID"))?;
            let current = rpc.call("session.get", json!({"session_id": sid})).await?;
            let expected_seq = current["view_revision"]
                .as_str()
                .ok_or_else(|| Error::client("session.get returned no view_revision"))?
                .to_owned();
            let mut patch = serde_json::Map::new();
            if let Some(t) = &options.title {
                patch.insert("title".into(), json!(t));
            }
            if let Some(t) = &options.tier {
                patch.insert("baseline_tier".into(), json!(t));
            }
            if let Some(e) = &options.effort {
                patch.insert("thinking".into(), json!(e));
            }
            if let Some(p) = &options.policy {
                patch.insert("policy_id".into(), json!(p));
            }
            if let Some(fv) = features_val {
                patch.insert("features_patch".into(), fv);
            }
            if options.no_auto_tier {
                patch.insert(
                    "auto_tier_selection".into(),
                    build_no_auto_tier_selection(options.tier.as_deref(), options.effort.as_deref(), Some(&current)),
                );
            }
            if patch.is_empty() {
                return Err(Error::usage("session set requires at least one option to update"));
            }
            let updated = rpc
                .mutate(
                    "session.update",
                    json!({
                        "session_id": sid,
                        "expected_seq": expected_seq,
                        "patch": Value::Object(patch),
                    }),
                )
                .await?;
            if options.json {
                println!("{}", serde_json::to_string_pretty(&updated).map_err(|e| Error::client(e.to_string()))?);
            } else {
                println!("Updated {sid}");
            }
            Ok(0)
        }
        "get" => {
            let sid = options
                .session
                .or(options.target_id)
                .ok_or_else(|| Error::usage("session get requires a session ID"))?;
            let result = rpc.call("session.get", json!({"session_id": sid})).await?;
            println!("{}", serde_json::to_string_pretty(&result).map_err(|e| Error::client(e.to_string()))?);
            Ok(0)
        }
        _ => Err(Error::usage("Use harness session create, set ID or get ID")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::options::parse_arguments;

    #[test]
    fn session_subcommand_arguments() {
        let create = parse_arguments(
            "session",
            &[
                "create",
                "--cwd",
                ".",
                "--title",
                "smoke",
                "--features",
                "tool_surface_mode=compact_2,enable_prefetch=false",
                "--features",
                "targeted_verify=true",
                "--tier",
                "low",
                "--effort",
                "low",
                "--policy",
                "auto_approve",
                "--no-auto-tier",
                "--json",
            ],
        )
        .unwrap();
        assert_eq!(create.prompt.as_deref(), Some("create"));
        assert_eq!(create.tier.as_deref(), Some("low"));
        assert_eq!(create.effort.as_deref(), Some("low"));
        assert_eq!(create.policy.as_deref(), Some("auto_approve"));
        assert!(create.no_auto_tier);
        assert!(create.json);
        let parsed = parse_features_map(&create.features, None).unwrap().unwrap();
        assert_eq!(parsed["tool_surface_mode"], json!("compact_2"));
        assert_eq!(parsed["enable_prefetch"], json!(false));
        assert_eq!(parsed["targeted_verify"], json!(true));

        let set = parse_arguments("session", &["set", "ses_123", "--tier", "low", "--no-auto-tier"]).unwrap();
        assert_eq!(set.prompt.as_deref(), Some("set"));
        assert_eq!(set.target_id.as_deref(), Some("ses_123"));
        assert!(set.no_auto_tier);

        let get = parse_arguments("session", &["get", "--session", "ses_123", "--json"]).unwrap();
        assert_eq!(get.prompt.as_deref(), Some("get"));
        assert_eq!(get.session.as_deref(), Some("ses_123"));

        for args in [
            vec!["create", "--session", "ses_123"],
            vec!["set"],
            vec!["get", "ses_123", "--tier", "low"],
            vec!["set", "ses_123", "--cwd", "."],
        ] {
            assert!(parse_arguments("session", &args).is_err());
        }
    }

    #[test]
    fn no_auto_tier_preserves_server_default_and_never_downgrades_to_low() {
        let from_server = build_no_auto_tier_selection(
            None,
            None,
            Some(&json!({
                "summary": {
                    "baseline_tier": "high",
                    "thinking": "xhigh"
                }
            })),
        );
        assert_eq!(
            from_server,
            json!({
                "tier_auto": false,
                "effort_auto": false,
                "baseline_tier": "high",
                "baseline_effort": "xhigh",
            })
        );

        let fallback = build_no_auto_tier_selection(None, None, None);
        assert_eq!(fallback["baseline_tier"], "med");
        assert_eq!(fallback["baseline_effort"], "medium");
        assert_ne!(fallback["baseline_tier"], "low");

        let explicit = build_no_auto_tier_selection(
            Some("high"),
            None,
            Some(&json!({"summary": {"baseline_tier": "med", "thinking": "high"}})),
        );
        assert_eq!(explicit["baseline_tier"], "high");
        assert_eq!(explicit["baseline_effort"], "high");
    }

    #[tokio::test]
    async fn session_create_no_auto_tier_preserves_server_assigned_tier_and_effort() {
        use futures_util::{SinkExt, StreamExt};
        use std::sync::{Arc, Mutex};
        use tokio_tungstenite::tungstenite::{
            handshake::server::{Request, Response},
            Message,
        };

        let updates: Arc<Mutex<Vec<Value>>> = Arc::default();
        let updates_srv = updates.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_hdr_async(stream, |_req: &Request, mut resp: Response| {
                resp.headers_mut().insert("Sec-WebSocket-Protocol", "harness.rpc.v1".parse().unwrap());
                Ok(resp)
            })
            .await
            .unwrap();
            let (mut sink, mut rx) = ws.split();
            while let Some(Ok(Message::Text(raw))) = rx.next().await {
                let req: Value = serde_json::from_str(&raw).unwrap();
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                let reply = match method {
                    "initialize" => json!({"jsonrpc":"2.0","id":id,"result":{"protocol_version":1,"log_epoch":"ep1"}}),
                    "session.create" => json!({"jsonrpc":"2.0","id":id,"result":{"session_id":"ses_new","seq":"1"}}),
                    "session.get" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "view_revision": "1",
                            "summary": {
                                "session_id": "ses_new",
                                "baseline_tier": "high",
                                "thinking": "high"
                            }
                        }
                    }),
                    "session.update" => {
                        updates_srv.lock().unwrap().push(req["params"].clone());
                        json!({"jsonrpc":"2.0","id":id,"result":{"seq":"2"}})
                    }
                    _ => json!({"jsonrpc":"2.0","id":id,"result":{}}),
                };
                sink.send(Message::Text(reply.to_string().into())).await.unwrap();
            }
        });

        let mut rpc = Rpc::connect(&format!("http://{addr}"), "tok").await.unwrap();
        let opts = parse_arguments("session", &["create", "--no-auto-tier"]).unwrap();
        let code = execute_session(opts, &mut rpc).await.unwrap();
        assert_eq!(code, 0);

        let recorded = updates.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        let patch = &recorded[0]["patch"];
        assert!(
            patch.get("baseline_tier").is_none(),
            "must not overwrite baseline_tier when --tier was omitted: {patch}"
        );
        assert_eq!(
            patch["auto_tier_selection"],
            json!({
                "tier_auto": false,
                "effort_auto": false,
                "baseline_tier": "high",
                "baseline_effort": "high"
            })
        );
        drop(rpc);
        server.abort();
    }
}
