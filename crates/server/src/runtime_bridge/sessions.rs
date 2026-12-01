//! Session directory, lifecycle RPCs, and durable session titles.

use super::*;

impl RuntimeService {
    /// 一次性回填 0920590 之前的旧会话标题：那时标题只由前端从 input.enqueued 推导，
    /// 服务端仍存占位标题（“会话 N / Session N”）而首条用户消息已在库里。
    /// 用 0920590 的同一规则补写标题并发一条 session.changed；用户在 meta 中记一次完成标记，
    /// 因此重启幂等。用户改过标题（非默认格式）的会话不动。
    /// One-off backfill for sessions created before 0920590: their server title is still the
    /// placeholder while the first user message already exists. Derive the same canonical title,
    /// emit one session.changed, and record completion in meta so restarts are idempotent.
    pub(super) fn backfill_legacy_session_titles(&self) -> Result<()> {
        // v2：首版按 message.source_event_id 取 payload.text，真实数据里那是 message.finalized（正文在 blob），
        // 一个都没匹配上；换新键让已跑过首版的库重跑。
        // v2: the first version read payload.text of message.source_event_id, which in real data is
        // message.finalized with the body in a blob, so nothing matched; a new key reruns it.
        const META_KEY: &str = "session_title_backfill_v2";
        let done: bool = self.store.read_with(|c| {
            Ok(c.query_row(
                "SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
                [META_KEY],
                |r| r.get(0),
            )?)
        })?;
        if done {
            return Ok(());
        }
        self.store.write_with(|tx, root| {
            let sessions: Vec<(String, String)> = {
                let mut q = tx.prepare(
                    "SELECT id, title FROM session WHERE state <> 'deleted' ORDER BY id",
                )?;
                let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            };
            for (sid, prev_title) in sessions {
                if !is_placeholder_session_title(&prev_title) {
                    continue;
                }
                // 首条用户输入：input.enqueued 的正文在 content_ref 指向的 text/plain blob 里。
                // First user input: the input.enqueued body lives in the text/plain blob at content_ref.
                let first_message: Option<(String, i64)> = {
                    let mut q = tx.prepare(
                        "SELECT payload_json, at_ms FROM event
                         WHERE stream_id = ?1 AND type = 'input.enqueued'
                         ORDER BY seq ASC LIMIT 1",
                    )?;
                    let mut rows = q.query([&sid])?;
                    match rows.next()? {
                        Some(row) => Some((row.get(0)?, row.get(1)?)),
                        None => None,
                    }
                };
                let Some((payload, at_ms)) = first_message else {
                    continue;
                };
                let payload = serde_json::from_str::<Value>(&payload).unwrap_or(Value::Null);
                let text = match payload.get("text").and_then(Value::as_str) {
                    Some(text) => Some(text.to_owned()),
                    None => match payload["content_ref"]["blake3"].as_str() {
                        Some(hash) => harness_store::blobs::get_blob_with_conn(tx, root, hash)
                            .ok()
                            .flatten()
                            .map(|bytes| crate::attachments::decode_text(&bytes)),
                        None => None,
                    },
                };
                let Some(title) = text.as_deref().and_then(derive_session_title) else {
                    continue;
                };
                if title == prev_title {
                    continue;
                }
                let last_seq: i64 =
                    tx.query_row("SELECT last_seq FROM stream WHERE id=?1", [&sid], |r| {
                        r.get(0)
                    })?;
                let seq = last_seq + 1;
                tx.execute("UPDATE stream SET last_seq=?1 WHERE id=?2", (seq, &sid))?;
                tx.execute("UPDATE session SET title=?1 WHERE id=?2", (&title, &sid))?;
                let evt_id = format!("evt_backfill_{sid}");
                let evt_payload = serde_json::to_string(&json!({
                    "session_id": sid,
                    "patch": { "title": title },
                    "revision_reason": "legacy_title_backfill",
                }))?;
                tx.execute(
                    "INSERT INTO event (
                        event_id, stream_id, seq, type, event_version, at_ms, payload_json
                     ) VALUES (?1, ?2, ?3, 'session.changed', 1, ?4, ?5)",
                    (&evt_id, &sid, seq, at_ms, &evt_payload),
                )?;
            }
            tx.execute(
                "INSERT INTO meta(key,value_json) VALUES (?1,'1')
                 ON CONFLICT(key) DO UPDATE SET value_json='1'",
                [META_KEY],
            )?;
            Ok(())
        })?;
        Ok(())
    }

    pub fn session_create(&self, device: &Device, mut params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, "session.create", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }

        let explicit_ws_path = params
            .get("workspace_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let (requested_ws_id, workspace_root) = if let Some(ref wp) = explicit_ws_path {
            let root = Self::validate_explicit_workspace_dir(wp)?;
            (Self::display_workspace_path(&root), root)
        } else {
            let ws_id = params
                .get("workspace_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(Error::invalid)?
                .to_owned();
            let root = self.resolve_workspace_path(&ws_id)?;
            (ws_id, root)
        };
        let ws_display = Self::display_workspace_path(&workspace_root);
        let ws_key = workspace_root.to_string_lossy().to_lowercase();
        let ws_key_q = ws_key.clone();
        let req_id_q = requested_ws_id.clone();
        let existing_ws_id: Option<String> = self.store.read_with(move |c| {
            let mut q =
                c.prepare("SELECT id FROM workspace WHERE path_key = ?1 OR id = ?2 LIMIT 1")?;
            let mut rows = q.query((&ws_key_q, &req_id_q))?;
            Ok(if let Some(r) = rows.next()? {
                Some(r.get(0)?)
            } else {
                None
            })
        })?;
        let workspace_id = existing_ws_id.unwrap_or(requested_ws_id);

        let title = params
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("New Session")
            .to_owned();
        let inherited_selection = params
            .get("auto_tier_selection")
            .cloned()
            .map(serde_json::from_value::<harness_types::auto_tier::AutoSelection>)
            .transpose()?
            .or_else(|| {
                if params["inherit_auto_selection"].as_bool() == Some(true)
                    || ["baseline_tier", "thinking", "explicit_model"]
                        .iter()
                        .all(|k| params.get(*k).is_none())
                {
                    auto_selection::last(&self.store)
                } else {
                    None
                }
            });
        if let Some(s) = &inherited_selection {
            params["baseline_tier"] = json!(s.baseline_tier);
            params["thinking"] = json!(s.baseline_effort);
        }
        let baseline_tier_str = params
            .get("baseline_tier")
            .and_then(Value::as_str)
            .unwrap_or("med")
            .to_owned();
        let baseline_tier = parse_tier(&baseline_tier_str)?;
        let policy_id = params
            .get("policy_id")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_owned();

        let mut features = self.load_features("machine", "default")?;
        // The machine kill switch is evaluated live, not copied into a new session opt-out.
        features.enable_turn_quota = true;
        if let Some(ov) = params.get("features_override").filter(|v| !v.is_null()) {
            let patch: HarnessFeaturesPatch = serde_json::from_value(ov.clone())?;
            features.apply_patch(&patch);
        }

        let session_id = format!("ses_{}", auth::random_secret()?);
        let event_id = format!("evt_{}", auth::random_secret()?);
        let operation_id = format!("op_{}", auth::random_secret()?);
        let now = auth::now_ms();

        let router_config =
            self.load_tier_config(&session_id, baseline_tier, Some(&workspace_id))?;
        let mut router = TierRouter::new(router_config).map_err(|_| Error::invalid())?;
        let selector = parse_session_selector(&params, baseline_tier)?;
        router
            .update_baseline(selector.clone())
            .map_err(|_| Error::invalid())?;
        let settings_str = serde_json::to_string(&selector)?;
        let resolved = router.baseline().clone();
        let selection = inherited_selection.unwrap_or_else(|| {
            harness_types::auto_tier::AutoSelection::manual(baseline_tier, resolved.thinking)
        });
        let selection_json = serde_json::to_string(&selection)?;
        let features_json = serde_json::to_value(&features)?;

        // 原子写入 workspace + stream + session + session.created + command_dedupe
        // Atomically commit workspace + stream + session + session.created + command_dedupe.
        let features_str = serde_json::to_string(&features_json)?;
        let policy_str = serde_json::to_string(&json!({"policy_id": policy_id}))?;
        let created_payload = serde_json::to_string(&json!({
            "session_id": session_id,
            "workspace_id": workspace_id,
            "workspace_path": ws_display,
            "title": title,
            "baseline_tier": baseline_tier_str,
            "active_tier": baseline_tier_str,
            "backend": resolved.provider_id.as_str(),
            "model": resolved.model_id,
            "explicit_model": selector.explicit_model,
            "thinking": thinking_to_str(resolved.thinking),
            "features": features_json,
            "auto_tier_selection":selection,
            "policy_id": policy_id,
        }))?;
        let acceptance = json!({
            "session_id": session_id,
            "workspace_id": workspace_id,
            "workspace_path": ws_display,
            "seq": "1",
            "operation_id": operation_id,
        });
        let acceptance_str = serde_json::to_string(&acceptance)?;
        let cmd_clone = cmd.clone();
        let ws_id = workspace_id.clone();
        let sid = session_id.clone();

        let out = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, _| {
                    if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                        return Ok(prev);
                    }
                    tx.execute(
                        "INSERT OR IGNORE INTO workspace (id, path_display, path_key, created_at_ms)
                         VALUES (?1, ?2, ?3, ?4)",
                        (&ws_id, &ws_display, &ws_key, now),
                    )?;
                    tx.execute(
                        "INSERT INTO stream (id, kind, last_seq) VALUES (?1, 'session', 1)",
                        [&sid],
                    )?;
                    tx.execute(
                        "INSERT INTO session (
                            id, workspace_id, title, baseline_tier, active_tier,
                            backend_id, model_id, features_json, policy_json, settings_json, current_thinking,
                            state, created_at_ms, updated_at_ms
                         ) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?10, ?11, 'idle', ?9, ?9)",
                        (
                            &sid,
                            &ws_id,
                            &title,
                            baseline_tier_str,
                            resolved.provider_id.as_str(),
                            &resolved.model_id,
                            &features_str,
                            &policy_str,
                            now,
                            &settings_str,
                            thinking_to_str(resolved.thinking),
                        ),
                    )?;
                    tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",(format!("auto_selection:{sid}"),&selection_json))?;
                    tx.execute("INSERT INTO meta(key,value_json) VALUES ('auto_selection:last',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",[&selection_json])?;
                    tx.execute(
                        "INSERT INTO event (
                            event_id, stream_id, seq, type, event_version, at_ms, payload_json
                         ) VALUES (?1, ?2, 1, 'session.created', 1, ?3, ?4)",
                        (&event_id, &sid, now, &created_payload),
                    )?;
                    let gseq = tx.last_insert_rowid() as u64;
                    insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
                    Ok(acceptance)
                })
                .map_err(Error::from)
        })?;

        if let Some(sid_str) = out.get("session_id").and_then(Value::as_str) {
            let _ = self.ensure_session(sid_str)?;
        }
        Ok(out)
    }

    pub fn session_list(&self, params: Value) -> Result<Value> {
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .min(500);
        let workspace_id = params
            .get("workspace_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let archived = params.get("archived").and_then(Value::as_bool);

        let default_ws_display =
            Self::display_workspace_path(&self.workspaces_base_dir.join("default"));
        let after = params
            .get("after_gseq")
            .map(|v| {
                let n = crate::replay::decimal(v.as_str().ok_or_else(Error::invalid)?)?;
                i64::try_from(n).map_err(|_| Error::invalid())
            })
            .transpose()?;
        let (items, workspaces, directory_gseq) = self.store.read_with(move |c| {
            // Capture the cut first. Concurrent commits can be listed early, but
            // must never be skipped by the next incremental directory request.
            let directory_gseq: i64 = c.query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                [], |r| r.get(0),
            )?;
            let mut q = c.prepare(
                "SELECT s.id, s.workspace_id, w.path_display, s.title, s.baseline_tier, s.active_tier, s.backend_id, s.model_id, s.state,
                        s.created_at_ms, s.updated_at_ms, st.last_seq,
                        COALESCE((SELECT e.at_ms FROM event e WHERE e.stream_id = s.id ORDER BY e.gseq DESC LIMIT 1), s.updated_at_ms) AS last_active_at_ms,
                        COALESCE((SELECT e.gseq FROM event e WHERE e.stream_id = s.id ORDER BY e.gseq DESC LIMIT 1), 0) AS last_event_gseq,
                        (SELECT id FROM run WHERE session_id=s.id AND state IN ('starting','running','gated','stopping')) AS active_run_id
                 FROM session s
                 JOIN stream st ON st.id = s.id
                 LEFT JOIN workspace w ON w.id = s.workspace_id
                 WHERE s.state <> 'deleted' AND s.parent_session_id IS NULL
                   AND (?1 IS NULL OR s.workspace_id = ?1)
                   AND (?2 IS NULL OR (?2 = 1 AND s.state = 'archived') OR (?2 = 0 AND s.state <> 'archived'))
                   AND (?4 IS NULL OR last_event_gseq > ?4)
                 ORDER BY CASE WHEN ?4 IS NOT NULL THEN last_event_gseq END ASC,
                           last_active_at_ms DESC, last_event_gseq DESC, s.id DESC
                 LIMIT ?3",
            )?;
            let arch_flag: Option<i64> = archived.map(|b| if b { 1 } else { 0 });
            let mut rows = q.query((workspace_id, arch_flag, limit as i64, after))?;
            let mut out = Vec::new();
            let mut through = after.unwrap_or(0);
            while let Some(r) = rows.next()? {
                let ws_id: String = r.get(1)?;
                let ws_path_raw: Option<String> = r.get(2)?;
                let ws_path = ws_path_raw
                    .map(|p| Self::display_workspace_path(Path::new(&p)))
                    .unwrap_or_else(|| ws_id.clone());
                let state: String = r.get(8)?;
                let seq: i64 = r.get(11)?;
                let last_active_at_ms: i64 = r.get(12)?;
                let last_event_gseq: i64 = r.get(13)?;
                through = last_event_gseq;
                out.push(json!({
                    "session_id": r.get::<_, String>(0)?,
                    "workspace_id": ws_id,
                    "workspace_path": ws_path,
                    "title": r.get::<_, String>(3)?,
                    "baseline_tier": r.get::<_, String>(4)?,
                    "active_tier": r.get::<_, String>(5)?,
                    "backend": r.get::<_, String>(6)?,
                    "model": r.get::<_, String>(7)?,
                    "archived": state == "archived",
                    "state": state,
                    "seq": seq.to_string(),
                    "created_at_ms": r.get::<_, i64>(9)?,
                    "updated_at_ms": r.get::<_, i64>(10)?,
                    "last_active_at_ms": last_active_at_ms,
                    "last_event_gseq": last_event_gseq.to_string(),
                    "active_run_id": r.get::<_, Option<String>>(14)?,
                }));
            }

            // 最近使用的目录：从所有未删除会话（含已归档）的 workspace 去重，
            // 按最近活跃时间倒序；default 即使没有会话也保留。
            // Recent directories: dedupe workspaces of all non-deleted sessions (archived included),
            // newest activity first; default is retained even with no sessions.
            let mut wq = c.prepare(
                "SELECT w.id, w.path_display, w.created_at_ms,
                        COALESCE(MAX(COALESCE(
                            (SELECT MAX(COALESCE(e.part_max_at_ms,e.at_ms)) FROM event e WHERE e.stream_id = s.id),
                            s.updated_at_ms
                        )), 0) AS last_active_at_ms,
                        COUNT(s.id) AS session_count
                 FROM workspace w
                 LEFT JOIN session s ON s.workspace_id = w.id AND s.state <> 'deleted'
                 GROUP BY w.id, w.path_display, w.created_at_ms
                 HAVING COUNT(s.id) > 0 OR w.id = 'default'
                 ORDER BY last_active_at_ms DESC,
                          CASE WHEN w.id = 'default' THEN 0 ELSE 1 END,
                          w.path_display ASC,
                          w.id ASC",
            )?;
            let mut wrows = wq.query([])?;
            let mut ws_list = Vec::new();
            let mut has_default = false;
            while let Some(r) = wrows.next()? {
                let id: String = r.get(0)?;
                let path_raw: String = r.get(1)?;
                if id == "default" {
                    has_default = true;
                }
                let display = Self::display_workspace_path(Path::new(&path_raw));
                ws_list.push(json!({
                    "workspace_id": id,
                    "path_display": display,
                    "created_at_ms": r.get::<_, i64>(2)?,
                    "last_active_at_ms": r.get::<_, i64>(3)?,
                    "session_count": r.get::<_, i64>(4)?,
                    "exists": Path::new(&path_raw).is_dir(),
                }));
            }
            if !has_default {
                ws_list.insert(
                    0,
                    json!({
                        "workspace_id": "default",
                        "path_display": default_ws_display,
                        "created_at_ms": 0,
                        "last_active_at_ms": 0,
                        "session_count": 0,
                        "exists": Path::new(&default_ws_display).is_dir(),
                    }),
                );
            }

            // A limited delta must not acknowledge changes that did not fit.
            let directory_gseq = if after.is_some() && out.len() == limit as usize {
                directory_gseq.min(through)
            } else {
                directory_gseq
            };
            Ok((out, ws_list, directory_gseq))
        })?;
        let mut items = items;
        for item in &mut items {
            if let Some(id) = item["backend"].as_str().map(str::to_owned) {
                item["selection_status"] = json!(self.registry.selection_status(&id));
            }
        }
        Ok(json!({ "items": items, "workspaces": workspaces, "directory_gseq": directory_gseq.to_string() }))
    }

    pub fn session_get(&self, params: Value) -> Result<Value> {
        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?
            .to_owned();
        let include = params
            .get("include")
            .and_then(Value::as_str)
            .unwrap_or("summary");
        if include != "summary" && include != "timeline" && include != "tower" {
            return Err(Error::rpc(-32007, "CAPABILITY_UNSUPPORTED"));
        }
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .min(500);

        let sid_q = session_id.clone();
        let mut resp: Value = self
            .store
            .read_with(move |c| {
                let mut q = c.prepare(
                    "SELECT s.id, s.workspace_id, s.title, s.baseline_tier, s.active_tier, s.backend_id, s.model_id,
                            s.current_thinking, s.features_json, s.state, s.created_at_ms, s.updated_at_ms, st.last_seq, json_extract(s.policy_json,'$.policy_id'),
                            COALESCE((SELECT e.at_ms FROM event e WHERE e.stream_id = s.id ORDER BY e.gseq DESC LIMIT 1), s.updated_at_ms) AS last_active_at_ms
                     FROM session s JOIN stream st ON st.id = s.id
                     WHERE s.id = ?1 AND s.state <> 'deleted'",
                )?;
                let mut r = q.query([&sid_q])?;
                Ok(if let Some(row) = r.next()? {
                    let features: Value = serde_json::from_str(&row.get::<_, String>(8)?)?;
                    let state: String = row.get(9)?;
                    let last_seq: i64 = row.get(12)?;
                    Some(json!({
                        "summary": {
                            "session_id": row.get::<_, String>(0)?,
                            "workspace_id": row.get::<_, String>(1)?,
                            "title": row.get::<_, String>(2)?,
                            "baseline_tier": row.get::<_, String>(3)?,
                            "active_tier": row.get::<_, String>(4)?,
                            "backend": row.get::<_, String>(5)?,
                            "model": row.get::<_, String>(6)?,
                            "policy_id": row.get::<_,Option<String>>(13)?.unwrap_or_else(||"default".into()),
                            "thinking": row.get::<_, String>(7)?,
                            "features": features,
                            "archived": state == "archived",
                            "state": state,
                            "created_at_ms": row.get::<_, i64>(10)?,
                            "updated_at_ms": row.get::<_, i64>(11)?,
                            "last_active_at_ms": row.get::<_, i64>(14)?,
                        },
                        "view_revision": last_seq.to_string(),
                    }))
                } else {
                    None
                })
            })?
            .ok_or_else(Error::not_found)?;

        // 用同一个 seq 切点投影摘要和记忆塔 / Project summary and tower at the same sequence cut.
        let cut = resp["view_revision"]
            .as_str()
            .ok_or_else(Error::internal)
            .and_then(decimal)?;
        let context = harness_runtime::reconstruct_session_context_up_to(
            &self.store,
            &SessionId::new(&session_id),
            Some(cut),
            None,
        )
        .map_err(runtime_rpc_error)?;
        let backend = resp["summary"]["backend"].as_str().unwrap_or("");
        let model = resp["summary"]["model"].as_str().unwrap_or("");
        let has_request = context.completed_turns > 0
            || context
                .window_messages
                .iter()
                .any(|m| m.role == harness_types::Role::Assistant);
        let (backend_id, model_id) = (backend.to_owned(), model.to_owned());
        resp["context_usage"] = if let Some(usage) = context.last_canonical_input_usage {
            self.registry.context_usage_value(
                backend,
                model,
                usage.total_input_tokens,
                "reported_canonical",
            )
        } else if has_request {
            let estimated: u64 = context
                .window_messages
                .iter()
                .map(|m| harness_context::estimate_tokens(&message_text(m)))
                .sum();
            self.registry.context_usage_value(
                backend,
                model,
                estimated,
                "local_estimated",
            )
        } else {
            self.registry.empty_context_usage_value(backend, model)
        };
        resp["context_usage"]["observed_at_ms"] = resp["summary"]["last_active_at_ms"].clone();
        // 运行中或被中断的回合尚无最终读数，沿用本窗口最后一次实测 /
        // Running and interrupted turns have no final reading; keep this window's last reported one.
        if resp["summary"]["state"] == "running" || last_run_unsettled(&self.store, &session_id) {
            if let Some(value) = last_reported_usage(&self.store, &session_id, backend_id.as_str(), model_id.as_str()) {
                resp["context_usage"] = value;
            }
        }
        resp["active_checkpoint_id"] = json!(context.active_checkpoint_id);
        if include == "tower" {
            let features = self.load_features("session", &session_id)?;
            let mut engine = harness_runtime::TowerEngine::from_snapshot(
                ContextAssemblyConfig::default(),
                context.tower_state.clone(),
            );
            let rendered = engine.rebuild_sealed_layer3(&features, &context.window_messages);
            resp["tower_summary"] = json!(context.tower_state);
            resp["tower_summary"]["projection"] = json!(rendered);
            resp["tower_summary"]["budget"] = json!(engine.tower_budget());
            resp["checkpoints"] = json!(context.checkpoints);
        }
        if include == "timeline" {
            resp["messages"] = json!(context.window_messages.iter().rev().take(limit as usize).collect::<Vec<_>>().into_iter().rev().map(|m| json!({
                "message_id": m.id, "role": m.role, "seq": m.seq.to_string(), "text": message_text(m), "complete": m.complete,
                "actual_model":m.native_items.iter().rev().find(|i|i.kind=="actual_model").and_then(|i|i.payload["model"].as_str()),
                "selected_model":match &m.source {Provenance::Model{model_id,..}=>Some(model_id.as_str()),_=>None},
                "backend":m.native_items.iter().find(|i|i.kind=="token_usage").map(|i|i.backend.as_str()),
                "raw_thinking_tokens":m.native_items.iter().rev().find(|i|i.kind=="token_usage").and_then(|i|i.payload["reasoning_tokens"].as_u64()),
                "reasoning":m.blocks.iter().filter_map(|b|if let Block::Reasoning{text,..}=b {Some(text.as_str())}else{None}).collect::<Vec<_>>().join("\n")
            })).collect::<Vec<_>>());
        }

        if let Some(id) = resp["summary"]["backend"].as_str().map(str::to_owned) {
            resp["summary"]["selection_status"] = json!(self.registry.selection_status(&id));
        }
        if let Some(messages) = resp["messages"].as_array_mut() {
            for message in messages {
                crate::message_projection::project_message(&self.store, &session_id, message)?;
            }
        }
        resp["auto_tier_selection"] = json!(auto_selection::load(&self.store, &session_id));
        resp["summary"]["auto_tier_selection"] = resp["auto_tier_selection"].clone();
        Ok(resp)
    }

    pub async fn session_archive(&self, device: &Device, params: Value) -> Result<Value> {
        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?;
        let expected_seq = params
            .get("expected_seq")
            .and_then(Value::as_str)
            .ok_or_else(Error::invalid)?;
        let archived = params
            .get("archived")
            .and_then(Value::as_bool)
            .ok_or_else(Error::invalid)?;
        let command = params.get("command").cloned().ok_or_else(Error::invalid)?;
        self.session_update(
            device,
            json!({
                "command": command,
                "session_id": session_id,
                "expected_seq": expected_seq,
                "patch": { "archived": archived }
            }),
        )
        .await
    }

    pub async fn session_delete(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let _update_guard = self.update_gate.lock().await;
        let cmd = parse_idempotent_command(device, "session.delete", &params)?;
        if let Some(replayed) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(replayed);
        }

        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "global")
            .ok_or_else(Error::invalid)?
            .to_owned();
        let expected_seq = params
            .get("expected_seq")
            .map(|v| v.as_str().ok_or_else(Error::invalid).and_then(decimal))
            .transpose()?;

        if self
            .pending_submissions
            .lock()
            .expect("pending")
            .get(&session_id)
            .copied()
            .unwrap_or(0)
            > 0
        {
            return Err(Error::rpc(-32006, "SESSION_BUSY"));
        }

        self.reject_while_rewinding(&session_id)?;
        let live_handle = {
            let map = self.sessions.lock().expect("sessions");
            map.get(&session_id).map(|st| st.handle.clone())
        };
        if let Some(handle) = &live_handle {
            let snap = handle.snapshot().await.map_err(runtime_rpc_error)?;
            if snap.state != harness_runtime::SessionActorState::Idle || snap.pending_turns > 0 {
                return Err(Error::rpc(-32006, "SESSION_BUSY"));
            }
        }

        let sid = session_id.clone();
        let cmd_clone = cmd.clone();
        let now = auth::now_ms();
        let evt_id = format!("evt_{}", auth::random_secret()?);

        if let Some(expected) = expected_seq {
            let actual = self.store.read_with(|c| Ok(c.query_row("SELECT last_seq FROM stream WHERE id=?1",[&session_id],|r| r.get::<_,u64>(0))?))?;
            if expected != actual { return Err(Error::rpc(-32005,"REVISION_CONFLICT")); }
        }
        let expected_seq = if self.registry.agy_mcp().cancel_background(&session_id, None).await && expected_seq.is_some() {
            Some(self.store.read_with(|c| Ok(c.query_row("SELECT last_seq FROM stream WHERE id=?1",[&session_id],|r| r.get(0))?))?)
        } else { expected_seq };
        let (out, blob_files, deleted_children) = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, root_dir| {
                    if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                        return Ok((prev, Vec::new(), Vec::new()));
                    }
                    let del = harness_store::delete_session_in_tx(
                        tx,
                        root_dir,
                        &sid,
                        expected_seq,
                    )?;
                    tx.execute(
                        "UPDATE stream SET last_seq = last_seq + 1 WHERE id = 'global'",
                        [],
                    )?;
                    let g_seq: i64 = tx.query_row(
                        "SELECT last_seq FROM stream WHERE id = 'global'",
                        [],
                        |r| r.get(0),
                    )?;
                    let payload = json!({ "session_id": sid }).to_string();
                    tx.execute(
                        "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                         VALUES (?1,'global',?2,'session.deleted',1,?3,?4)",
                        (&evt_id, g_seq, now, &payload),
                    )?;
                    let gseq = tx.last_insert_rowid() as u64;
                    let acceptance = json!({
                        "session_id": sid,
                        "deleted": true,
                        "seq": del.prior_seq.to_string(),
                        "deleted_blobs": del.deleted_blobs,
                    });
                    let acceptance_str = serde_json::to_string(&acceptance)?;
                    insert_dedupe_in_tx!(tx, &cmd_clone, gseq, &acceptance_str)?;
                    Ok((acceptance, del.blob_files_to_delete, del.deleted_children))
                })
                .map_err(Error::from)
        })?;

        // 事务已提交：清理内存中的 Actor、MCP、Bridge 会话、活块以及无引用的外部 blob 文件。
        let removed_state = {
            let mut map = self.sessions.lock().expect("sessions");
            map.remove(&session_id)
        };
        if let Some(st) = removed_state {
            st._job_notifications.shutdown().await;
            let _ = st.handle.shutdown().await;
        }
        self.registry.agy_mcp().unregister_session(&session_id);
        if let Some(agy) = self.registry.agy_bridge() {
            agy.close_session(&session_id);
        }
        if let Some(claude) = self.registry.claude_bridge() {
            claude.close_session(&session_id);
        }
        self.dispatcher.remove_session_live(&session_id);
        self.registry.clear_child_cache(&session_id);
        for child in deleted_children {
            let state = self.sessions.lock().expect("sessions").remove(&child);
            if let Some(st) = state {
                st._job_notifications.shutdown().await;
                let _ = st.handle.shutdown().await;
            }
            self.registry.clear_child_cache(&child);
            self.registry.agy_mcp().unregister_session(&child);
            self.dispatcher.remove_session_live(&child);
        }
        harness_store::remove_blob_files(&blob_files);

        Ok(out)
    }
}

pub(super) fn is_api_child(store: &Store, sid: &str) -> Result<bool> {
    Ok(store.read_with(|c| Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND parent_session_id IS NOT NULL)",
        [sid], |row| row.get(0),
    )?))?)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn insert_api_child_session(
    dispatcher: &Dispatcher, parent: &str, sid: &str, provider: &str, model: &str,
    tier: Tier, thinking: ThinkingLevel, features: &HarnessFeatures, child: subagent::api::ChildSettings,
) -> Result<()> {
    let settings = json!({ "tier": tier, "thinking": thinking, "explicit_model": format!("{provider}/{model}"), "api_child": child }).to_string();
    let features = serde_json::to_string(features)?;
    let (parent, sid, provider, model) = (parent.to_owned(), sid.to_owned(), provider.to_owned(), model.to_owned());
    let created = json!({ "session_id": sid, "parent_session_id": parent, "title": "子代理",
        "baseline_tier": tier, "active_tier": tier, "backend": provider, "model": model, "thinking": thinking }).to_string();
    let now = auth::now_ms();
    let event = format!("evt_{}", auth::random_secret()?);
    dispatcher.commit(move |store| store.write_with(move |tx, _| {
        tx.execute("INSERT INTO stream (id,kind,last_seq) VALUES (?1,'session',1)", [&sid])?;
        let inserted = tx.execute("INSERT INTO session (id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,
                features_json,policy_json,settings_json,current_thinking, state,created_at_ms,updated_at_ms,parent_session_id)
            SELECT ?1,workspace_id,'子代理',?2,?2,?3,?4,?5,policy_json,?6,?7,'idle',?8,?8,id
            FROM session WHERE id=?9 AND state<>'deleted' AND parent_session_id IS NULL",
            (&sid,tier_to_str(tier),&provider,&model,&features,&settings,thinking_to_str(thinking),now,&parent))?;
        if inserted == 0 { return Err(harness_store::StoreError::NotFound { entity: "parent session", id: parent }); }
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
            VALUES (?1,?2,1,'session.created',1,?3,?4)", (&event,&sid,now,&created))?;
        Ok(())
    }).map_err(Error::from))
}

/// 标题是否仍是创建时的占位符（服务端统一判定，避免各端各自猜测）。
/// Whether a title is still the creation-time placeholder; one server-side rule for every client.
pub(super) fn is_placeholder_session_title(raw: &str) -> bool {
    let title = raw.trim();
    if title.is_empty() || title.eq_ignore_ascii_case("new session") || title == "新会话" {
        return true;
    }
    let rest = title.strip_prefix("会话").unwrap_or(title);
    let rest = rest.trim_start_matches(|c: char| c == '/' || c.is_whitespace());
    let rest = rest.strip_prefix("Session").unwrap_or(rest).trim();
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

/// 用首条用户消息的首行生成规范标题（折叠空白，最多 36 个字符）。
/// Build the canonical title from the first non-empty line of the first user message.
pub(super) fn derive_session_title(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let title: String = collapsed.chars().take(36).collect();
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}

/// 最近一个结束的回合是否未成功 / Whether the latest finished run did not succeed.
pub(super) fn last_run_unsettled(store: &Store, sid: &str) -> bool {
    store.read_with(|c| Ok(c.query_row(
        "SELECT json_extract(payload_json,'$.status')<>'succeeded' FROM event WHERE stream_id=?1 AND type='run.finished' ORDER BY seq DESC LIMIT 1",
        [sid], |r| r.get::<_, bool>(0)).unwrap_or(false))).unwrap_or(false)
}

/// 当前窗口内同一供应商和模型的最后一次实测用量 / Last reported usage of this window for the same provider and model.
pub(super) fn last_reported_usage(store: &Store, sid: &str, provider: &str, model: &str) -> Option<Value> {
    let raw = store.read_with(|c| Ok(c.query_row(
        "SELECT payload_json FROM event WHERE stream_id=?1 AND type='context.usage'
           AND json_extract(payload_json,'$.source')='reported_canonical'
           AND seq>COALESCE((SELECT MAX(seq) FROM event WHERE stream_id=?1 AND type='context.activated'),0)
         ORDER BY seq DESC LIMIT 1", [sid], |r| r.get::<_, String>(0)).ok())).ok().flatten()?;
    serde_json::from_str::<Value>(&raw).ok().filter(|v| v["provider_id"] == provider && v["model_id"] == model)
}
