//! Session directory, lifecycle RPCs, and durable session titles.

use super::*;


/// 会话目录语句。每次目录轮询都会跑，事件表上的子查询必须走索引；计划由
/// session_list_tests::directory_queries_use_event_indexes 守住。
/// Directory statements run on every directory poll, so their event subqueries must stay
/// index-only; session_list_tests::directory_queries_use_event_indexes guards the plan.
pub(super) const SESSION_LIST_SQL: &str = "SELECT s.id, s.workspace_id, w.path_display, s.title, s.baseline_tier, s.active_tier, s.backend_id, s.model_id, s.state,
                        s.created_at_ms, s.updated_at_ms, st.last_seq,
                        COALESCE((SELECT COALESCE(e.part_max_at_ms,e.at_ms) FROM event e
                                  WHERE e.stream_id = s.id ORDER BY COALESCE(e.part_max_at_ms,e.at_ms) DESC LIMIT 1),
                                 s.updated_at_ms) AS last_active_at_ms,
                        COALESCE((SELECT e.gseq FROM event e WHERE e.stream_id = s.id ORDER BY e.gseq DESC LIMIT 1), 0) AS last_event_gseq,
                        (SELECT id FROM run WHERE session_id=s.id AND state IN ('starting','running','gated','stopping')) AS active_run_id,
                        COALESCE(json_type(s.settings_json,'$.ultra')='true',0) AS ultra,
                        (SELECT MAX(e.at_ms) FROM event e WHERE e.stream_id = s.id AND e.type='input.enqueued'
                           AND COALESCE(json_extract(e.payload_json,'$.role'),'user')='user') AS last_user_at_ms,
                        json_extract(s.settings_json,'$.origin') AS origin
                 FROM session s
                 JOIN stream st ON st.id = s.id
                 LEFT JOIN workspace w ON w.id = s.workspace_id
                 WHERE s.state <> 'deleted' AND s.parent_session_id IS NULL
                   AND (?1 IS NULL OR s.workspace_id = ?1)
                   AND (?2 IS NULL OR (?2 = 1 AND s.state = 'archived') OR (?2 = 0 AND s.state <> 'archived'))
                   AND (?4 IS NULL OR last_event_gseq > ?4)
                 ORDER BY CASE WHEN ?4 IS NOT NULL THEN last_event_gseq END ASC,
                           COALESCE(last_user_at_ms, s.created_at_ms) DESC,
                           last_active_at_ms DESC, last_event_gseq DESC, s.id DESC
                 LIMIT ?3";
pub(super) const WORKSPACE_LIST_SQL: &str = "SELECT w.id, w.path_display, w.created_at_ms,
                        COALESCE(MAX(COALESCE(
                            (SELECT COALESCE(e.part_max_at_ms,e.at_ms) FROM event e
                             WHERE e.stream_id = s.id ORDER BY COALESCE(e.part_max_at_ms,e.at_ms) DESC LIMIT 1),
                            s.updated_at_ms
                        )), 0) AS last_active_at_ms,
                        COUNT(s.id) AS session_count
                 FROM workspace w
                 LEFT JOIN session s ON s.workspace_id = w.id AND s.state <> 'deleted'
                      AND s.parent_session_id IS NULL
                      AND COALESCE(json_extract(s.settings_json, '$.origin'), '') NOT IN ('auto_makefun', 'automation')
                 GROUP BY w.id, w.path_display, w.created_at_ms
                 HAVING COUNT(s.id) > 0 OR w.id = 'default'
                 ORDER BY last_active_at_ms DESC,
                          CASE WHEN w.id = 'default' THEN 0 ELSE 1 END,
                          w.path_display ASC,
                          w.id ASC";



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

    pub fn session_create(&self, device: &Device, params: Value) -> Result<Value> {
        self.create_with_origin(device, params, None)
    }

    pub(super) fn create_with_origin(
        &self,
        device: &Device,
        params: Value,
        makefun: Option<&auto_makefun::Settings>,
    ) -> Result<Value> {
        let automation = makefun.map(|cfg| {
            automation::WorkflowAutomation::from_makefun_settings(cfg, Some(device.id.clone()))
        });
        self.create_with_automation_opt(device, params, automation.as_ref())
    }

    pub(super) fn create_with_automation(
        &self,
        device: &Device,
        params: Value,
        automation: &automation::WorkflowAutomation,
    ) -> Result<Value> {
        self.create_with_automation_opt(device, params, Some(automation))
    }

    fn create_with_automation_opt(
        &self,
        device: &Device,
        mut params: Value,
        automation_cfg: Option<&automation::WorkflowAutomation>,
    ) -> Result<Value> {
        let origin = automation_cfg.map(automation::WorkflowAutomation::origin_tag);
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
        let ultra = automation_cfg.is_none() && params
            .get("ultra")
            .map(|v| v.as_bool().ok_or_else(Error::invalid))
            .transpose()?
            .unwrap_or(false);
        let inherited_selection = params
            .get("auto_tier_selection")
            .filter(|_| automation_cfg.is_none())
            .cloned()
            .map(serde_json::from_value::<harness_types::auto_tier::AutoSelection>)
            .transpose()?
            .or_else(|| {
                // Ordinary sessions inherit the last choice; a new Ultra root uses its own default.
                if automation_cfg.is_none() && !ultra && (params["inherit_auto_selection"].as_bool() == Some(true)
                    || ["baseline_tier", "thinking", "explicit_model"]
                        .iter()
                        .all(|k| params.get(*k).is_none()))
                {
                    auto_selection::last(&self.store)
                } else {
                    None
                }
            });
        let use_ultra_default = ultra && inherited_selection.is_none() && params["baseline_tier"].is_null();
        if let Some(s) = &inherited_selection {
            params["baseline_tier"] = json!(s.baseline_tier);
            params["thinking"] = json!(s.baseline_effort);
        } else if use_ultra_default {
            params["baseline_tier"] = json!(session_settings::ultra_default_tiers(&self.store)?.main);
        }
        let baseline_tier = parse_tier(params["baseline_tier"].as_str().unwrap_or("med"))?;
        let policy_id = params
            .get("policy_id")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_owned();
        // A configured automation carries its owner's Manage grant; running it only takes Send.
        if automation_cfg.is_none() {
            session_settings::require_policy_scope(device, Some(&policy_id))?;
        }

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

        let mut router_config =
            self.load_tier_config(&session_id, baseline_tier, Some(&workspace_id))?;
        let child_target = if let Some(config) = automation_cfg {
            let (main, child) = self.resolve_automation_routes(config, &mut router_config)?;
            params["explicit_model"] = json!(format!("{}/{}", main.provider_id, main.model_id));
            params["thinking"] = json!(main.default_thinking);
            Some(child)
        } else { None };
        let baseline_tier = router_config.baseline_tier;
        let baseline_tier_str = tier_to_str(baseline_tier);
        let mut router = TierRouter::new(router_config).map_err(|_| Error::invalid())?;
        let selector = parse_session_selector(&params, baseline_tier)?;
        router
            .update_baseline(selector.clone())
            .map_err(|_| Error::invalid())?;
        let mut settings = serde_json::to_value(&selector)?;
        settings["ultra"] = json!(ultra);
        if let (Some(origin), Some(cfg)) = (origin, automation_cfg) {
            settings["origin"] = json!(origin);
            settings["automation_id"] = json!(cfg.id);
            settings["completion_markers"] = json!(cfg.completion_markers);
            if let Some(target) = child_target {
                let ov = automation::ChildRouteOverride {
                    target: target.clone(),
                    slots: cfg.subagent_slots.map(usize::from),
                    label: Some(cfg.name.clone()),
                };
                settings["child_override"] = json!(ov);
                if origin == "auto_makefun" {
                    // Backwards-compatible legacy field for older inspection tools.
                    settings["makefun_child"] = json!(target);
                }
            }
        }
        let settings_str = serde_json::to_string(&settings)?;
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
            "ultra": ultra,
            "origin": origin,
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
                    // Neither an Ultra role default nor a scheduled run is a new user preference.
                    if !use_ultra_default && origin.is_none() {
                        tx.execute("INSERT INTO meta(key,value_json) VALUES ('auto_selection:last',?1) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",[&selection_json])?;
                    }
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
        let (items, ws_rows, has_default, directory_gseq) = self.store.read_with(move |c| {
            // Capture the cut first. Concurrent commits can be listed early, but
            // must never be skipped by the next incremental directory request.
            let directory_gseq: i64 = c.query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                [], |r| r.get(0),
            )?;
            // Backfilled events can advance the delta cursor without being recent activity.
            let mut q = c.prepare(SESSION_LIST_SQL)?;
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
                    "ultra": r.get::<_, bool>(15)?,
                    // 侧栏按用户最后发言排序，助手输出不改变顺序 / Sidebar order follows the user's last message.
                    "last_user_at_ms": r.get::<_, Option<i64>>(16)?,
                    "origin": r.get::<_, Option<String>>(17)?,
                }));
            }

            // 最近使用的目录：从所有未删除会话（含已归档）的 workspace 去重，
            // 按最近活跃时间倒序；default 即使没有会话也保留。
            // Recent directories: dedupe workspaces of all non-deleted sessions (archived included),
            // newest activity first; default is retained even with no sessions.
            // Keep filesystem `Path::is_dir()` checks OUTSIDE this SQLite ReadPool closure so
            // slow or network-mounted directories never hold one of the shared read connections.
            let mut wq = c.prepare(WORKSPACE_LIST_SQL)?;
            let mut wrows = wq.query([])?;
            let mut ws_rows: Vec<(String, String, i64, i64, i64)> = Vec::new();
            let mut has_default = false;
            while let Some(r) = wrows.next()? {
                let id: String = r.get(0)?;
                let path_raw: String = r.get(1)?;
                if id == "default" {
                    has_default = true;
                }
                ws_rows.push((id, path_raw, r.get(2)?, r.get(3)?, r.get(4)?));
            }

            // A limited delta must not acknowledge changes that did not fit.
            let directory_gseq = if after.is_some() && out.len() == limit as usize {
                directory_gseq.min(through)
            } else {
                directory_gseq
            };
            Ok((out, ws_rows, has_default, directory_gseq))
        })?;
        let mut items = items;
        let mut workspaces = Vec::with_capacity(ws_rows.len() + usize::from(!has_default));
        for (id, path_raw, created_at_ms, last_active_at_ms, session_count) in ws_rows {
            let display = Self::display_workspace_path(Path::new(&path_raw));
            workspaces.push(json!({
                "workspace_id": id,
                "path_display": display,
                "created_at_ms": created_at_ms,
                "last_active_at_ms": last_active_at_ms,
                "session_count": session_count,
                "exists": Path::new(&path_raw).is_dir(),
            }));
        }
        if !has_default {
            workspaces.insert(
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
        for item in &mut items {
            if let Some(id) = item["backend"].as_str().map(str::to_owned) {
                item["selection_status"] = json!(self.registry.selection_status(&id));
            }
        }
        Ok(json!({ "items": items, "workspaces": workspaces, "directory_gseq": directory_gseq.to_string() }))
    }

    pub fn session_get(&self, params: Value) -> Result<Value> {
        Ok(self.session_get_with_cache_activity(params)?.0)
    }

    pub(super) fn session_get_with_cache_activity(&self, params: Value) -> Result<(Value, Option<i64>)> {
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
            return Err(Error::invalid());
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
                            COALESCE((SELECT e.at_ms FROM event e WHERE e.stream_id = s.id ORDER BY e.gseq DESC LIMIT 1), s.updated_at_ms) AS last_active_at_ms,
                            (SELECT COUNT(*) FROM session ch WHERE ch.parent_session_id = s.id AND ch.state <> 'deleted') AS subagent_count,
                            COALESCE(json_type(s.settings_json,'$.ultra')='true',0) AS ultra,
                            json_extract(s.settings_json,'$.origin') AS origin
                     FROM session s JOIN stream st ON st.id = s.id
                     WHERE s.id = ?1 AND s.state <> 'deleted'",
                )?;
                let mut r = q.query([&sid_q])?;
                Ok(if let Some(row) = r.next()? {
                    let features: Value = serde_json::from_str(&row.get::<_, String>(8)?)?;
                    let state: String = row.get(9)?;
                    let last_seq: i64 = row.get(12)?;
                    let subagent_count: i64 = row.get(15)?;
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
                            "subagent_count": subagent_count,
                            "ultra": row.get::<_, bool>(16)?,
                            "origin": row.get::<_, Option<String>>(17)?,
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
        resp["summary"][session_constraint::KEY] = json!(
            session_constraint::load(&self.store, &session_id, Some(cut))?
        );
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
        let mut observed_at_ms = resp["summary"]["last_active_at_ms"].clone();
        resp["context_usage"] = if let Some((tokens, at_ms)) =
            super::context_usage::last_reported_usage(&self.store, &session_id, backend, model, Some(cut))?
        {
            observed_at_ms = json!(at_ms);
            self.registry.context_usage_value(backend, model, tokens, "reported_canonical")
        } else if let Some(usage) = context.last_canonical_input_usage.filter(|u| u.total_input_tokens > 0) {
            self.registry.context_usage_value(
                backend,
                model,
                usage.total_input_tokens,
                "reported_canonical",
            )
        } else if has_request {
            let estimated = super::context_usage::local_context_estimate(
                &self.store,
                &session_id,
                backend,
                model,
                Some(cut),
                &context.window_messages,
            )?;
            self.registry.context_usage_value(
                backend,
                model,
                estimated,
                "local_estimated",
            )
        } else {
            self.registry.empty_context_usage_value(backend, model)
        };
        resp["context_usage"]["observed_at_ms"] = observed_at_ms;
        resp["active_checkpoint_id"] = json!(context.active_checkpoint_id);
        if include == "tower" {
            let features = self.load_features("session", &session_id)?;
            let mut engine = harness_runtime::TowerEngine::from_snapshot(
                ContextAssemblyConfig::default(),
                context.tower_state.clone(),
            );
            let rendered = engine.rebuild_sealed_layer3(&features, &context.window_messages);
            resp["tower_summary"] = build_tower_summary_value(
                &context.tower_state,
                json!(rendered),
                json!(engine.tower_budget()),
            );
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
        fit_session_get_response_budget(
            &mut resp,
            harness_types::rpc::MAX_WS_FRAME_BYTES.saturating_sub(65_536),
        );
        Ok((resp, context.last_cache_activity_ms))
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
        let stopped_jobs = self.registry.agy_mcp().cancel_background(&session_id, None).await;
        let stopped_children = self.registry.cancel_subagents(Some(&session_id), None).await?;
        let expected_seq = if (stopped_jobs || stopped_children) && expected_seq.is_some() {
            Some(self.store.read_with(|c| Ok(c.query_row("SELECT last_seq FROM stream WHERE id=?1",[&session_id],|r| r.get(0))?))?)
        } else { expected_seq };
        let (out, files_to_delete, deleted_children) = self.dispatcher.commit(move |store| {
            store
                .write_with(move |tx, root_dir| {
                    if let Some(prev) = query_dedupe_in_tx!(tx, &cmd_clone)? {
                        return Ok((prev, Default::default(), Vec::new()));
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
                    Ok((acceptance, del.files_to_delete, del.deleted_children))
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
        self.delete_background_session(&session_id);
        self.registry.agy_mcp().unregister_session(&session_id);
        if let Some(agy) = self.registry.agy_bridge() {
            agy.close_session(&session_id);
        }
        if let Some(claude) = self.registry.claude_bridge() {
            claude.close_session(&session_id);
        }
        self.permissions.forget_deleted_session(&session_id);
        self.dispatcher.remove_session_live(&session_id);
        self.registry.clear_child_cache(&session_id);
        self.session_init_locks.lock().expect("init locks").remove(&session_id);
        self.session_gates.lock().expect("session_gates").remove(&session_id);
        self.registry.subagent_projections.lock().expect("subagent projections").remove(&session_id);
        self.usage_projections.lock().expect("usage projections").remove(&session_id);
        self.registry.safety_window_switch.lock().expect("safety_window_switch").remove(&session_id);
        for child in deleted_children {
            let state = self.sessions.lock().expect("sessions").remove(&child);
            if let Some(st) = state {
                st._job_notifications.shutdown().await;
                let _ = st.handle.shutdown().await;
            }
            self.delete_background_session(&child);
            self.registry.clear_child_cache(&child);
            self.registry.agy_mcp().unregister_session(&child);
            if let Some(agy) = self.registry.agy_bridge() {
                agy.close_session(&child);
            }
            if let Some(claude) = self.registry.claude_bridge() {
                claude.close_session(&child);
            }
            self.permissions.forget_deleted_session(&child);
            self.dispatcher.remove_session_live(&child);
            self.session_init_locks.lock().expect("init locks").remove(&child);
            self.session_gates.lock().expect("session_gates").remove(&child);
            self.registry.subagent_projections.lock().expect("subagent projections").remove(&child);
            self.usage_projections.lock().expect("usage projections").remove(&child);
            self.registry.safety_window_switch.lock().expect("safety_window_switch").remove(&child);
        }
        self.store.cleanup_deleted_session_files(files_to_delete);

        Ok(out)
    }
}

impl RuntimeService {
    pub fn session_subagents(&self, params: Value) -> Result<Value> {
        let session_id = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "global")
            .ok_or_else(Error::invalid)?
            .to_owned();
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 500) as i64;

        let items = list_subagents(&self.store, Some(&self.registry), &session_id, Some(limit))?;
        let mut result = json!({ "items": items });
        if params["include_team_board"] == true {
            result["team_board"] = self.store.read_with(|db| {
                let mut board = harness_store::team::read_root(db, &session_id, "")?;
                if let Some(team) = board["team"].as_str() {
                    board["usage"] = harness_store::team::usage_by_tier(db, team)?;
                }
                Ok(board)
            })?;
        }
        Ok(result)
    }
}

/// Parent events are applied only once per stream. Never transfer old tool output bodies to the projection.
pub(super) const SUBAGENT_EVENTS_SQL: &str = "SELECT type, payload_json, at_ms FROM (
     SELECT type, payload_json, at_ms, seq FROM event
     WHERE stream_id = ?1 AND seq > ?2 AND seq <= ?3 AND type IN ('subagent.started','subagent.completed','subagent.failed')
     UNION ALL
     SELECT type, json_remove(payload_json,'$.output','$.summary','$.arguments','$.images','$.report_handle'), at_ms, seq FROM event
     WHERE stream_id = ?1 AND seq > ?2 AND seq <= ?3 AND type = 'tool.state' AND json_extract(payload_json,'$.name') = 'subagent')
     ORDER BY seq ASC";

#[derive(Default)]
pub(super) struct SubagentEventProjection {
    seq: i64,
    by_child: HashMap<String, Value>,
    by_call: HashMap<String, Value>,
    reports: HashMap<String, (i64, Value)>,
}

impl SubagentEventProjection {
    fn apply(&mut self, etype: &str, raw: &str, at_ms: i64) {
        let Ok(mut payload) = serde_json::from_str::<Value>(raw) else { return };
        if let Some(brief) = payload["brief"].as_str() {
            payload["brief"] = json!(brief.chars().take(240).collect::<String>());
        }
        if payload.get("at_ms").is_none() {
            payload["at_ms"] = json!(at_ms);
        }
        if etype == "subagent.completed" {
            payload["state"] = json!("completed");
            payload["finished_at_ms"] = json!(at_ms);
        } else if etype == "subagent.failed" {
            if payload["state"].is_null() { payload["state"] = json!("failed"); }
            payload["finished_at_ms"] = json!(at_ms);
        } else if etype == "subagent.started" {
            payload["started_at_ms"] = json!(at_ms);
        } else if etype == "tool.state" && payload["state"] != "running" {
            payload["finished_at_ms"] = json!(at_ms);
        }
        let child_key = payload["child_id"].as_str().map(str::to_owned);
        let call_key = payload["call_id"].as_str().map(str::to_owned);
        if let Some(cid) = child_key {
            let entry = self.by_child.entry(cid).or_insert_with(|| json!({}));
            if let (Some(dst), Some(src)) = (entry.as_object_mut(), payload.as_object()) {
                if etype == "subagent.started" || (etype == "tool.state" && payload["state"] == "running") {
                    for k in ["state", "status", "finished_at_ms", "duration_ms", "error", "failure_reason", "timed_out", "partial", "output", "summary", "report_handle", "output_truncated", "background"] {
                        dst.remove(k);
                    }
                }
                for (k, v) in src {
                    if !v.is_null() {
                        dst.insert(k.clone(), v.clone());
                    }
                }
            }
        } else if let Some(call) = call_key {
            let entry = self.by_call.entry(call).or_insert_with(|| json!({}));
            if let (Some(dst), Some(src)) = (entry.as_object_mut(), payload.as_object()) {
                for (k, v) in src {
                    if !v.is_null() {
                        dst.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }
}

/// One session-scoped projection for both the UI and the parent tool.
/// The UI keeps its paged session rows; the tool also sees pre-upgrade event-only children.
pub(super) fn list_subagents(store: &Store, registry: Option<&ProviderRegistry>, session_id: &str, limit: Option<i64>) -> Result<Vec<Value>> {
    let mut uncached = HashMap::new();
    let mut guard = registry.map(|r| r.subagent_projections.lock().expect("subagent projections"));
    let projections = guard.as_deref_mut().unwrap_or(&mut uncached);
    if projections.len() >= 32 && !projections.contains_key(session_id) { projections.clear(); }
    let projection = projections.entry(session_id.to_owned()).or_default();
    // A child persists its receipt before leaving the live map. Snapshot live IDs
    // first, so a concurrent completion cannot look terminal in an older SQL view.
    let active: BTreeSet<String> = registry.map(|registry| registry.subagent_runs.lock().expect("subagent runs")
        .iter().filter(|(_, run)| run.parent == session_id).map(|(id, _)| id.clone()).collect()).unwrap_or_default();
    let items = store.read_with(|c| {
            let mut parent = c.prepare_cached(
                "SELECT st.last_seq FROM session s JOIN stream st ON st.id=s.id WHERE s.id=?1 AND s.state<>'deleted'",
            )?;
            let mut rows = parent.query([session_id])?;
            let row = rows.next()?.ok_or_else(|| harness_store::StoreError::NotFound {
                entity: "session", id: session_id.to_owned(),
            })?;
            let seq: i64 = row.get(0)?;
            if seq < projection.seq { *projection = SubagentEventProjection::default(); }
            if seq > projection.seq {
                let mut q = c.prepare_cached(SUBAGENT_EVENTS_SQL)?;
                let mut events = q.query((session_id, projection.seq, seq))?;
                while let Some(row) = events.next()? {
                    projection.apply(&row.get::<_, String>(0)?, &row.get::<_, String>(1)?, row.get(2)?);
                }
                projection.seq = seq;
            }

            let mut q = c.prepare(
                "SELECT s.id, COALESCE(r.tier, s.active_tier), s.backend_id, s.model_id, s.current_thinking,
                        s.settings_json, s.state, s.created_at_ms, s.updated_at_ms,
                        r.state, r.started_at_ms, r.ended_at_ms,
                        (SELECT at_ms FROM event WHERE stream_id=s.id ORDER BY seq DESC LIMIT 1),
                        COALESCE((SELECT last_seq FROM stream WHERE id=s.id), 0)
                 FROM session s
                 LEFT JOIN run r ON r.rowid = (
                     SELECT r2.rowid FROM run r2
                     WHERE r2.session_id = s.id
                     ORDER BY r2.started_at_ms DESC, r2.rowid DESC LIMIT 1
                 )
                 WHERE s.parent_session_id = ?1 AND s.state <> 'deleted'
                 ORDER BY s.created_at_ms DESC, s.rowid DESC
                 LIMIT ?2",
            )?;
            let mut rows = q.query((session_id, limit.unwrap_or(-1)))?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                let child_id: String = r.get(0)?;
                let tier: String = r.get(1)?;
                let provider: String = r.get(2)?;
                let model: String = r.get(3)?;
                let thinking: String = r.get(4)?;
                let settings_raw: String = r.get(5)?;
                let sess_state: String = r.get(6)?;
                let created_at_ms: i64 = r.get(7)?;
                let updated_at_ms: i64 = r.get(8)?;
                let run_state: Option<String> = r.get(9)?;
                let run_started_at: Option<i64> = r.get(10)?;
                let run_ended_at: Option<i64> = r.get(11)?;
                let child_activity_at: Option<i64> = r.get(12)?;

                let settings: Value = serde_json::from_str(&settings_raw).unwrap_or_else(|_| json!({}));
                let call_id = settings.get("call_id").and_then(Value::as_str).map(str::to_owned);
                let mut ev = projection.by_child.get(&child_id).cloned().unwrap_or_else(|| json!({}));
                if let Some(call) = call_id.as_deref() {
                    if let Some(call_ev) = projection.by_call.get(call).and_then(Value::as_object) {
                        if let Some(dst) = ev.as_object_mut() {
                            for (k, v) in call_ev {
                                dst.entry(k.clone()).or_insert_with(|| v.clone());
                            }
                        }
                    }
                }

                let is_active = active.contains(&child_id);
                let ev_state = ev["state"].as_str();
                let state = if is_active {
                    "running"
                } else {
                    match ev_state {
                        Some("completed") => "completed",
                        Some("failed") => "failed",
                        Some("cancelled") => "cancelled",
                        Some("interrupted") => "interrupted",
                        Some("paused") => "paused",
                        _ if ev["status"] == "paused" => "paused",
                        _ => match run_state.as_deref() {
                            Some("running" | "starting" | "gated" | "stopping") => "running",
                            Some("succeeded") => "completed",
                            Some("cancelled") => "cancelled",
                            Some("failed") => "failed",
                            _ if sess_state == "running" => "running",
                            _ => "interrupted",
                        },
                    }
                };

                let started_at_ms = ev["started_at_ms"]
                    .as_i64()
                    .or(run_started_at)
                    .unwrap_or(created_at_ms);
                let finished_at_ms = ev["finished_at_ms"].as_i64().or(run_ended_at);
                let duration_ms = ev["duration_ms"].as_u64().or_else(|| {
                    finished_at_ms.map(|end| end.saturating_sub(started_at_ms) as u64)
                });
                let brief = ev["brief"]
                    .as_str()
                    .or_else(|| settings.get("brief").and_then(Value::as_str))
                    .map(|s| s.chars().take(240).collect::<String>());
                let trigger = settings
                    .get("trigger")
                    .and_then(Value::as_str)
                    .or_else(|| ev["trigger"].as_str());
                let trigger_reason = settings
                    .get("trigger_reason")
                    .and_then(Value::as_str)
                    .or_else(|| ev["trigger_reason"].as_str());
                let readonly = settings
                    .get("readonly")
                    .and_then(Value::as_bool)
                    .or_else(|| ev["readonly"].as_bool());
                let automatic = settings
                    .get("automatic")
                    .and_then(Value::as_bool)
                    .or_else(|| ev["automatic"].as_bool());

                let name = settings["subagent_name"].as_str().map(str::to_owned)
                    .unwrap_or_else(|| legacy_child_name(&child_id));
                let task_summary = settings["task_summary"].as_str().map(str::to_owned)
                    .unwrap_or_else(|| subagent::task_summary(brief.as_deref().unwrap_or("")));
                let status = subagent_status(&ev, state, is_active);
                let last_activity_at_ms = [Some(updated_at_ms), child_activity_at, ev["at_ms"].as_i64(), run_ended_at]
                    .into_iter().flatten().max().unwrap_or(updated_at_ms);
                // Read the current attempt only. Keep its exact receipt ID so a later resume
                // cannot cause a tool to acknowledge a report it never returned.
                let mut notice = c.prepare_cached("SELECT n.id,n.delivered_at,n.payload FROM job_notification n
                    WHERE n.id='notif-subagent-'||(
                        SELECT j.id FROM job j WHERE j.session_id=?1 AND j.kind='subagent'
                        AND json_extract(j.spec_json,'$.child_id')=?2 ORDER BY j.rowid DESC LIMIT 1)
                    AND NOT COALESCE(json_extract(n.payload,'$.superseded'),0)
                    AND NOT COALESCE(json_extract(n.payload,'$.withdrawn'),0)")?;
                let mut notices = notice.query((session_id, &child_id))?;
                let mut pending = false;
                let mut receipt = None;
                let mut report = Value::Null;
                let mut changes = 0;
                if let Some(row) = notices.next()?.filter(|_| ev["background"] != false) {
                    pending = row.get::<_,Option<i64>>(1)?.is_none();
                    if limit.is_none() && !is_active {
                        let payload: Value = serde_json::from_str(&row.get::<_,String>(2)?).unwrap_or_default();
                        if let Some(output) = payload.get("output") {
                            report = json!({"output":output, "handle":payload["report_handle"], "output_truncated":payload["output_truncated"]});
                            if pending { receipt = Some(row.get::<_,String>(0)?); }
                            changes = payload["applied_file_changes"].as_u64().unwrap_or(0);
                        }
                    }
                } else if limit.is_none() && !is_active {
                    if let Some(output) = ev.get("output").or_else(|| ev.get("summary")) {
                        report = json!({"output":output, "handle":ev["report_handle"], "output_truncated":ev["output_truncated"]});
                    }
                }
                let latest_report = if limit.is_some() {
                    let seq: i64 = r.get(13)?;
                    if projection.reports.len() >= 500 && !projection.reports.contains_key(&child_id) { projection.reports.clear(); }
                    let (last_seq, last_report) = projection.reports.entry(child_id.to_owned()).or_default();
                    if seq < *last_seq { (*last_seq, *last_report) = (0, Value::Null); }
                    if seq > *last_seq {
                        let mut q = c.prepare_cached(
                            "SELECT json_extract(payload_json,'$.arguments.text'), json_extract(payload_json,'$.images'), at_ms FROM event
                             WHERE stream_id=?1 AND type='tool.state' AND seq>?2 AND seq<=?3
                               AND json_extract(payload_json,'$.name')='report'
                               AND json_extract(payload_json,'$.state')='completed'
                             ORDER BY seq DESC LIMIT 1",
                        )?;
                        let mut rows = q.query((&child_id, *last_seq, seq))?;
                        if let Some(row) = rows.next()? {
                            let text: Option<String> = row.get(0)?;
                            let images: Option<String> = row.get(1)?;
                            let at_ms: i64 = row.get(2)?;
                            let images: Vec<Value> = images.as_deref().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_default();
                            *last_report = text.as_deref().map(str::trim).filter(|t| !t.is_empty())
                                .map(|text| json!({"text":text,"images":images,"at_ms":at_ms}))
                                .unwrap_or(Value::Null);
                        }
                        *last_seq = seq;
                    }
                    last_report.clone()
                } else { Value::Null };
                let can_resume = !is_active && harness_store::team::resident_phase(c, &child_id)?.as_deref() != Some("released");
                let mut item = json!({
                    "child_id": child_id,
                    "latest_report": latest_report,
                    "result_pending": pending,
                    "name": name,
                    "task_summary": task_summary,
                    "status": status,
                    "last_activity_at_ms": last_activity_at_ms,
                    "failure_reason": listed_failure(&ev, status),
                    "resumable": can_resume,
                    "call_id": ev["call_id"].as_str().or(call_id.as_deref()),
                    "child_session": true,
                    "state": if state == "cancelled" { state } else if status == "succeeded" { "completed" } else { status },
                    "background": ev["background"],
                    "tier": tier,
                    "provider": provider,
                    "model": model,
                    "actual_model": ev["actual_model"],
                    "thinking": thinking,
                    "trigger": trigger,
                    "trigger_reason": trigger_reason,
                    "brief": brief,
                    "readonly": readonly,
                    "automatic": automatic,
                    "started_at_ms": started_at_ms,
                    "finished_at_ms": finished_at_ms,
                    "updated_at_ms": updated_at_ms,
                    "duration_ms": duration_ms,
                    "timed_out": ev["timed_out"],
                    "partial": ev["partial"],
                    "error": ev["error"],
                });
                if limit.is_none() && !report.is_null() {
                    item["report"] = report;
                    item["receipt_id"] = json!(receipt);
                    item["changes"] = json!(changes);
                }
                out.push(item);
            }
            if limit.is_none() {
                // Do not resurrect a deleted durable child or show a rejected dispatch as a child.
                let mut exists = c.prepare("SELECT EXISTS(SELECT 1 FROM session WHERE id=?1)")?;
                let mut legacy: Vec<_> = projection.by_child.iter().filter(|(_, ev)|
                    ev["started_at_ms"].is_number() && ev["child_session"] != true).collect();
                legacy.sort_by(|(a_id, a), (b_id, b)| b["at_ms"].as_i64().cmp(&a["at_ms"].as_i64()).then(a_id.cmp(b_id)));
                for (child_id, ev) in legacy {
                    if exists.query_row([child_id], |row| row.get::<_, bool>(0))? { continue; }
                    let status = subagent_status(&ev, ev["state"].as_str().unwrap_or("interrupted"), false);
                    out.push(json!({
                        "name": legacy_child_name(child_id), "child_id": child_id, "status": status,
                        "task_summary": subagent::task_summary(ev["brief"].as_str().unwrap_or("")),
                        "last_activity_at_ms": ev["at_ms"], "failure_reason": listed_failure(&ev, status), "resumable": true,
                    }));
                }
            }
            Ok(out)
        })?;
    Ok(items)
}

fn subagent_status(ev: &Value, state: &str, active: bool) -> &'static str {
    if active { return "running"; }
    match ev["status"].as_str().unwrap_or(state) {
        "completed" | "succeeded" if ev["timed_out"] != true => "succeeded",
        "completed" | "succeeded" | "failed" | "timed_out" => "failed",
        "paused" => "paused",
        _ => "interrupted",
    }
}

fn listed_failure(ev: &Value, status: &str) -> Option<String> {
    if !matches!(status, "failed" | "interrupted" | "paused") { return None; }
    Some(ev["failure_reason"].as_str().map(str::to_owned).unwrap_or_else(|| {
        let reason = ev["error"].as_str().unwrap_or(if status == "interrupted" {
            "子代理已停止或宿主已重启，未记录终态"
        } else { "未记录具体错误" });
        subagent_background::failure_reason(reason, ev["actual_model"].as_str().or(ev["model"].as_str()),
            ev["timed_out"] == true, status == "interrupted")
    }))
}

pub(super) fn is_child_session(store: &Store, sid: &str) -> Result<bool> {
    Ok(store.read_with(|c| Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND parent_session_id IS NOT NULL)",
        [sid], |row| row.get(0),
    )?))?)
}

pub(super) fn is_api_child(store: &Store, sid: &str) -> Result<bool> {
    is_child_session(store, sid)
}

pub(super) fn is_archived(store: &Store, sid: &str) -> Result<bool> {
    let sid = sid.to_owned();
    Ok(store.read_with(move |c| {
        Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state='archived')", [&sid], |r| r.get::<_, bool>(0))?)
    })?)
}

pub(super) fn legacy_child_name(child_id: &str) -> String {
    let short: String = child_id.chars().rev().take(12).collect::<Vec<_>>().into_iter().rev().collect();
    format!("旧子代理#{short}")
}

pub(super) struct ChildSessionMeta<'a> {
    pub name_base: &'a str,
    pub task_summary: &'a str,
    pub call_id: &'a str,
    pub trigger: &'a str,
    pub trigger_reason: Option<&'a str>,
    pub brief: &'a str,
    pub readonly: bool,
    pub automatic: bool,
}

#[allow(clippy::too_many_arguments)]
fn insert_child_session(
    dispatcher: &Dispatcher,
    parent: &str,
    sid: &str,
    provider: &str,
    model: &str,
    tier: Tier,
    thinking: ThinkingLevel,
    features: &HarnessFeatures,
    meta: ChildSessionMeta<'_>,
    api_child: Option<subagent::api::ChildSettings>,
    background: Option<subagent_background::Job>,
    team_kind: Option<harness_store::team::TeamKind>,
) -> Result<(Option<u64>, String)> {
    let name_base = meta.name_base.to_owned();
    let brief_excerpt: String = meta.brief.chars().take(2000).collect();
    let mut settings_obj = json!({
        "tier": tier,
        "thinking": thinking,
        "explicit_model": format!("{provider}/{model}"),
        "child_mode": if api_child.is_some() { "api" } else { "bridge" },
        "call_id": meta.call_id,
        "trigger": meta.trigger,
        "trigger_reason": meta.trigger_reason,
        "brief": brief_excerpt,
        "task_summary": meta.task_summary,
        "readonly": meta.readonly,
        "automatic": meta.automatic,
    });
    if let Some(child) = api_child {
        settings_obj["api_child"] = json!(child);
    }
    let features = serde_json::to_string(features)?;
    let (parent, sid, provider, model) = (parent.to_owned(), sid.to_owned(), provider.to_owned(), model.to_owned());
    let created = json!({ "session_id": sid, "parent_session_id": parent, "title": "子代理",
        "baseline_tier": tier, "active_tier": tier, "backend": provider, "model": model, "thinking": thinking }).to_string();
    let now = auth::now_ms();
    let event = format!("evt_{}", auth::random_secret()?);
    dispatcher.commit(move |store| store.write_with(move |tx, _| {
        // Allocate within the admission transaction so parallel dispatches cannot claim the same name.
        let name = {
            let mut query = tx.prepare("SELECT EXISTS(SELECT 1 FROM session WHERE parent_session_id=?1
                AND json_extract(settings_json,'$.subagent_name')=?2 COLLATE NOCASE)")?;
            let mut name = name_base.clone();
            let mut suffix = 2;
            while query.query_row((&parent, &name), |row| row.get::<_, bool>(0))? {
                name = format!("{name_base}-{suffix}");
                suffix += 1;
            }
            name
        };
        settings_obj["subagent_name"] = json!(name);
        let settings = settings_obj.to_string();
        tx.execute("INSERT INTO stream (id,kind,last_seq) VALUES (?1,'session',1)", [&sid])?;
        let inserted = tx.execute("INSERT INTO session (id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,
                features_json,policy_json,settings_json,current_thinking, state,created_at_ms,updated_at_ms,parent_session_id)
            SELECT ?1,workspace_id,'子代理',?2,?2,?3,?4,?5,policy_json,?6,?7,'idle',?8,?8,id
            FROM session WHERE id=?9 AND state<>'deleted' AND (parent_session_id IS NULL OR
                (?10 AND EXISTS(SELECT 1 FROM team_cards WHERE child=?9 AND kind='lead' AND state='running')))",
            (&sid,tier_to_str(tier),&provider,&model,&features,&settings,thinking_to_str(thinking),now,&parent,
             matches!(team_kind,Some(harness_store::team::TeamKind::OneShot | harness_store::team::TeamKind::Resident))))?;
        if inserted == 0 { return Err(harness_store::StoreError::NotFound { entity: "parent session", id: parent }); }
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
            VALUES (?1,?2,1,'session.created',1,?3,?4)", (&event,&sid,now,&created))?;
        Ok((background.as_ref().map(|job| job.insert_with_kind(tx, now, team_kind.unwrap_or_default())).transpose()?, name))
    }).map_err(Error::from))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn insert_api_child_session(
    dispatcher: &Dispatcher, parent: &str, sid: &str, provider: &str, model: &str,
    tier: Tier, thinking: ThinkingLevel, features: &HarnessFeatures, child: subagent::api::ChildSettings,
    meta: ChildSessionMeta<'_>, background: Option<subagent_background::Job>, team_kind: Option<harness_store::team::TeamKind>,
) -> Result<(Option<u64>, String)> {
    insert_child_session(dispatcher, parent, sid, provider, model, tier, thinking, features, meta, Some(child), background, team_kind)
}


pub(in crate::runtime_bridge) struct ResumableChild {
    pub child_id: String,
    pub parent_session_id: Option<String>,
    pub provider_id: String,
    pub model_id: String,
    pub tier: Tier,
    pub thinking: ThinkingLevel,
    pub readonly: bool,
    pub trigger_reason: Option<String>,
    pub legacy_events: Vec<(String, String, i64)>,
}

pub(in crate::runtime_bridge) fn lookup_resumable_child(
    store: &Store,
    parent_session_id: &str,
    resume_id: &str,
) -> std::result::Result<ResumableChild, String> {
    let selector = resume_id.to_owned();
    let pid = parent_session_id.to_owned();
    store
        .read_with(move |c| {
            let sid = c.query_row(
                "SELECT COALESCE(
                    (SELECT id FROM session WHERE id=?1),
                    (SELECT id FROM session WHERE parent_session_id=?2 AND state<>'deleted'
                     AND COALESCE(json_extract(settings_json,'$.subagent_name'), '旧子代理#' || substr(id,-12))=?1 COLLATE NOCASE
                     ORDER BY created_at_ms, rowid LIMIT 1),
                    (SELECT json_extract(payload_json,'$.child_id') FROM event
                     WHERE stream_id=?2 AND type='subagent.started' AND ?1='旧子代理#' || substr(json_extract(payload_json,'$.child_id'),-12)
                     ORDER BY seq LIMIT 1), ?1)",
                (&selector, &pid), |r| r.get::<_, String>(0),
            )?;
            let mut q = c.prepare(
                "WITH previous AS (SELECT j.spec_json AS route FROM job j
                     WHERE j.session_id=?2 AND j.kind='subagent' AND json_extract(j.spec_json,'$.child_id')=?1
                       AND EXISTS (SELECT 1 FROM team_card WHERE child=?1) ORDER BY j.rowid DESC LIMIT 1)
                 SELECT parent_session_id,COALESCE(json_extract(route,'$.tier'),json_extract(settings_json,'$.tier'),active_tier),
                     COALESCE(json_extract(route,'$.provider_id'),backend_id),COALESCE(json_extract(route,'$.model_id'),model_id),
                     COALESCE(json_extract(route,'$.thinking'),current_thinking),settings_json
                 FROM session LEFT JOIN previous ON TRUE WHERE id=?1 AND state<>'deleted'",
            )?;
            let mut rows = q.query((&sid,&pid))?;
            let row = if let Some(r) = rows.next()? {
                Some((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            } else {
                None
            };
            if let Some((row_parent, tier_s, backend_id, model_id, thinking_s, settings_raw)) = row {
                if row_parent.as_deref() != Some(pid.as_str()) {
                    return Ok(Err(format!(
                        "CROSS_PARENT_SUBAGENT_RESUME: subagent '{sid}' does not belong to parent session '{pid}'"
                    )));
                }
                let settings: Value = serde_json::from_str(&settings_raw).unwrap_or_else(|_| json!({}));
                let tier: Tier = serde_json::from_value(json!(tier_s)).unwrap_or(Tier::Med);
                let thinking: ThinkingLevel =
                    serde_json::from_value(json!(thinking_s)).unwrap_or(ThinkingLevel::Medium);
                let readonly = settings
                    .get("readonly")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let trigger_reason = settings
                    .get("trigger_reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                return Ok(Ok(ResumableChild {
                    child_id: sid,
                    parent_session_id: row_parent,
                    provider_id: backend_id,
                    model_id,
                    tier,
                    thinking,
                    readonly,
                    trigger_reason,
                    legacy_events: Vec::new(),
                }));
            }

            // Legacy pre-upgrade subagents without a child session row still recorded child_id on parent events.
            let mut q = c.prepare(
                "SELECT stream_id, type, payload_json, at_ms
                 FROM event
                 WHERE (type IN ('subagent.started','subagent.completed','subagent.failed')
                        OR (type = 'tool.state' AND json_extract(payload_json,'$.name') = 'subagent'))
                   AND json_extract(payload_json,'$.child_id') = ?1
                 ORDER BY seq ASC",
            )?;
            let mut rows = q.query([&sid])?;
            let mut legacy_events = Vec::new();
            while let Some(r) = rows.next()? {
                let stream_id: String = r.get(0)?;
                let etype: String = r.get(1)?;
                let payload_json: String = r.get(2)?;
                let at_ms: i64 = r.get(3)?;
                if stream_id != pid {
                    return Ok(Err(format!(
                        "CROSS_PARENT_SUBAGENT_RESUME: subagent '{sid}' belongs to another parent session"
                    )));
                }
                legacy_events.push((etype, payload_json, at_ms));
            }
            if legacy_events.is_empty() {
                return Ok(Err(format!(
                    "UNKNOWN_SUBAGENT_ID: subagent '{sid}' was not found"
                )));
            }
            let (p_tier, p_backend, p_model, p_thinking) = match c.query_row(
                "SELECT active_tier, backend_id, model_id, current_thinking FROM session WHERE id=?1 AND state<>'deleted'",
                [&pid],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            ) {
                Ok(p) => p,
                Err(_) => (
                    "med".to_owned(),
                    String::new(),
                    String::new(),
                    "medium".to_owned(),
                ),
            };
            let mut tier: Tier = serde_json::from_value(json!(p_tier)).unwrap_or(Tier::Med);
            let mut thinking: ThinkingLevel =
                serde_json::from_value(json!(p_thinking)).unwrap_or(ThinkingLevel::Medium);
            let mut provider_id = p_backend;
            let mut model_id = p_model;
            let mut readonly = true;
            let mut trigger_reason = None;
            for (_, raw, _) in &legacy_events {
                if let Ok(v) = serde_json::from_str::<Value>(raw) {
                    if let Ok(t) = serde_json::from_value::<Tier>(v["tier"].clone()) {
                        tier = t;
                    }
                    if let Ok(th) = serde_json::from_value::<ThinkingLevel>(v["thinking"].clone()) {
                        thinking = th;
                    }
                    if let Some(p) = v["provider"].as_str().filter(|s| !s.is_empty()) {
                        provider_id = p.to_owned();
                    }
                    if let Some(m) = v["model"].as_str().filter(|s| !s.is_empty()) {
                        model_id = m.to_owned();
                    }
                    if let Some(ro) = v["readonly"].as_bool() {
                        readonly = ro;
                    }
                    if let Some(tr) = v["trigger_reason"].as_str().filter(|s| !s.is_empty()) {
                        trigger_reason = Some(tr.to_owned());
                    }
                }
            }
            Ok(Ok(ResumableChild {
                child_id: sid,
                parent_session_id: None,
                provider_id,
                model_id,
                tier,
                thinking,
                readonly,
                trigger_reason,
                legacy_events,
            }))
        })
        .map_err(|e| e.to_string())?
}

pub(in crate::runtime_bridge) fn next_run_seq_for_stream(store: &Store, sid: &str) -> u64 {
    let sid = sid.to_owned();
    let prefix = format!("{sid}-run-");
    store
        .read_with(move |c| {
            let mut q = c.prepare(
                "SELECT DISTINCT run_id FROM event WHERE stream_id = ?1 AND run_id IS NOT NULL",
            )?;
            let mut rows = q.query([&sid])?;
            let mut max_n: u64 = 0;
            while let Some(r) = rows.next()? {
                let rid: String = r.get(0)?;
                if let Some(rest) = rid.strip_prefix(&prefix) {
                    if let Ok(n) = rest.parse::<u64>() {
                        max_n = max_n.max(n);
                    }
                } else {
                    max_n = max_n.max(1);
                }
            }
            Ok(max_n)
        })
        .unwrap_or(0)
        + 1
}

#[allow(clippy::too_many_arguments)]
pub(in crate::runtime_bridge) fn touch_resumed_child_session(
    dispatcher: &Dispatcher,
    sid: &str,
    provider: &str,
    model: &str,
    tier: Tier,
    thinking: ThinkingLevel,
    features: &HarnessFeatures,
    readonly: bool,
    api_child: Option<subagent::api::ChildSettings>,
    brief: &str,
    task_summary: &str,
    background: Option<subagent_background::Job>,
) -> Result<(Option<u64>, String)> {
    let task_summary = task_summary.to_owned();
    let (sid, provider, model) = (sid.to_owned(), provider.to_owned(), model.to_owned());
    let features_json = serde_json::to_string(features)?;
    let brief_excerpt: String = brief.chars().take(2000).collect();
    let now = auth::now_ms();
    dispatcher.commit(move |store| {
        store
            .write_with(move |tx, _| {
                let raw: String = tx.query_row(
                    "SELECT settings_json FROM session WHERE id=?1 AND state<>'deleted'",
                    [&sid],
                    |r| r.get(0),
                )?;
                let mut settings: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
                settings["tier"] = json!(tier);
                settings["thinking"] = json!(thinking);
                settings["explicit_model"] = json!(format!("{provider}/{model}"));
                settings["readonly"] = json!(readonly);
                settings["brief"] = json!(brief_excerpt);
                let name = settings["subagent_name"].as_str().map(str::to_owned)
                    .unwrap_or_else(|| legacy_child_name(&sid));
                settings["subagent_name"] = json!(name);
                settings["task_summary"] = json!(task_summary);
                settings["child_mode"] = json!(if api_child.is_some() { "api" } else { "bridge" });
                if let Some(child) = api_child {
                    settings["api_child"] = json!(child);
                } else if let Some(obj) = settings.as_object_mut() {
                    obj.remove("api_child");
                }
                let settings_str = settings.to_string();
                tx.execute(
                    "UPDATE session SET active_tier=?2, backend_id=?3, model_id=?4, current_thinking=?5, features_json=?6, settings_json=?7, updated_at_ms=?8 WHERE id=?1",
                    (
                        &sid,
                        tier_to_str(tier),
                        &provider,
                        &model,
                        thinking_to_str(thinking),
                        &features_json,
                        &settings_str,
                        now,
                    ),
                )?;
                // Foreground resumes do not create jobs. Settle outstanding attempts for
                // either kind of resume atomically with admission, not on a later drain.
                tx.execute("UPDATE job_notification SET delivered_at=?2,
                    payload=json_set(payload,'$.superseded',json('true'))
                    WHERE session_id=(SELECT parent_session_id FROM session WHERE id=?1)
                    AND kind='job.subagent' AND delivered_at IS NULL AND json_extract(payload,'$.child_id')=?1", (&sid, now))?;
                Ok((background.as_ref().map(|job| job.insert(tx, now)).transpose()?, name))
            })
            .map_err(Error::from)
    })
}

pub(crate) fn build_child_history_fallback_summary(
    store: &Store,
    child_id: &str,
    legacy_events: &[(String, String, i64)],
) -> String {
    let mut parts = Vec::new();
    let mut gap_after_first = false;
    if !legacy_events.is_empty() {
        for (etype, raw, _) in legacy_events {
            let Ok(v) = serde_json::from_str::<Value>(raw) else { continue };
            match etype.as_str() {
                "subagent.started" => {
                    if let Some(tr) = v["trigger_reason"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(format!("Trigger reason: {}", tr.chars().take(300).collect::<String>()));
                    }
                }
                "tool.state" => {
                    if let Some(b) = v["brief"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(format!("Previous task: {}", b.chars().take(800).collect::<String>()));
                    }
                    if let Some(out) = v["output"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(format!("Previous output: {}", out.chars().take(1800).collect::<String>()));
                    }
                }
                "subagent.completed" => {
                    if let Some(sum) = v["summary"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(format!("Completed summary: {}", sum.chars().take(1800).collect::<String>()));
                    }
                }
                "subagent.failed" => {
                    if let Some(err) = v["error"].as_str().filter(|s| !s.is_empty()) {
                        parts.push(format!("Previous failure: {}", err.chars().take(600).collect::<String>()));
                    }
                }
                _ => {}
            }
        }
    } else {
        let sid = child_id.to_owned();
        // 只读首条消息（原任务）和最近若干条：子会话可能有上万条工具事件。
        // Read only the first message (the original task) and the newest entries: a child can hold tens of thousands of tool events.
        if let Ok((first, mut recent)) = store.read_with(move |c| {
            let mut first: Option<(i64, String, String)> = None;
            let mut q = c.prepare("SELECT seq, type, payload_json FROM event WHERE stream_id=?1 AND type='message.finalized' ORDER BY seq ASC LIMIT 1")?;
            let mut rs = q.query([&sid])?;
            if let Some(r) = rs.next()? {
                first = Some((r.get(0)?, r.get(1)?, r.get(2)?));
            }
            let mut recent: Vec<(i64, String, String)> = Vec::new();
            let mut q = c.prepare(
                "SELECT seq, type, payload_json FROM event WHERE stream_id=?1 AND type IN ('message.finalized','tool.state','error.recorded')
                 AND NOT (type='tool.state' AND COALESCE(json_extract(payload_json,'$.state'),'')='running')
                 ORDER BY seq DESC LIMIT ?2",
            )?;
            let mut rs = q.query((&sid, FALLBACK_RECENT_EVENTS as i64 + 1))?;
            while let Some(r) = rs.next()? {
                recent.push((r.get(0)?, r.get(1)?, r.get(2)?));
            }
            Ok((first, recent))
        }) {
            // 多取的一条只用来判断更早处是否还有内容 / The extra row only tells whether anything older exists.
            let dropped: Option<i64> = if recent.len() > FALLBACK_RECENT_EVENTS { recent.pop().map(|r| r.0) } else { None };
            recent.reverse();
            let oldest = recent.first().map(|r| r.0);
            let lead_seq = first.as_ref().map(|l| l.0);
            let lead = first.filter(|f| oldest.is_none_or(|seq| f.0 < seq));
            gap_after_first = dropped.is_some_and(|seq| lead.as_ref().is_none_or(|l| l.0 != seq));
            // 首条是派给子代理的任务，实际常有几千字，给它预算的一半；其余消息仍按 1000 字截。
            // The first message is the brief, often several thousand characters: it may take half the budget; later messages keep the 1000 cap.
            for (seq, etype, raw) in lead.into_iter().chain(recent) {
                let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
                match etype.as_str() {
                    "message.finalized" => {
                        let role = v["role"].as_str().unwrap_or("unknown");
                        let text = finalized_text(store, &v);
                        let cap = if lead_seq == Some(seq) { FALLBACK_SUMMARY_CHARS / 2 } else { 1000 };
                        if !text.trim().is_empty() {
                            parts.push(format!("[{role}] {}", fallback_excerpt(&text, cap)));
                        }
                    }
                    "tool.state" if v["state"] != "running" => {
                        let name = v["name"].as_str().unwrap_or("tool");
                        let summary = v["output"].as_str().or_else(|| v["error"].as_str()).unwrap_or("");
                        if !summary.is_empty() {
                            parts.push(format!("[tool:{name}] {}", summary.chars().take(350).collect::<String>()));
                        }
                    }
                    "error.recorded" => {
                        if let Some(msg) = v["message_key"].as_str() {
                            parts.push(format!("[error] {}", msg.chars().take(400).collect::<String>()));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    fit_fallback_summary(&parts, gap_after_first, FALLBACK_SUMMARY_CHARS)
}

/// 落库的定稿消息正文在 content_ref 指向的 blob 里；只有少数事件内联 text。
/// A stored finalized message keeps its body in the content_ref blob; only some events inline the text.
pub(super) fn finalized_text(store: &Store, event: &Value) -> String {
    if let Some(text) = event["text"].as_str() {
        return text.to_owned();
    }
    let bytes = event["content_ref"]["blake3"].as_str().and_then(|hash| store.get_blob(hash).ok().flatten());
    let Some(bytes) = bytes else { return String::new() };
    match serde_json::from_slice::<harness_types::Message>(&bytes) {
        Ok(message) => message.blocks.iter().filter_map(|block| match block {
            harness_types::Block::Text { text } => Some(text.as_str()),
            _ => None,
        }).collect::<Vec<_>>().join("\n"),
        Err(_) => crate::attachments::decode_text(&bytes),
    }
}

/// 兜底摘要的字符预算：一半留给原任务，一半留给最近的进展。
/// Character budget of the fallback summary: half for the original task, half for the latest progress.
const FALLBACK_SUMMARY_CHARS: usize = 8000;
/// 兜底摘要读取的最近事件条数 / How many recent events the fallback summary reads.
const FALLBACK_RECENT_EVENTS: usize = 48;
const FALLBACK_GAP_MARKER: &str = "[… earlier entries omitted …]";

fn fallback_excerpt(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_owned();
    }
    let marker = " [… omitted …] ";
    let keep = cap - marker.chars().count();
    let mut excerpt: String = text.chars().take(keep / 2).collect();
    excerpt.push_str(marker);
    let tail = text.char_indices().rev().nth(keep - keep / 2 - 1).unwrap().0;
    excerpt.push_str(&text[tail..]);
    excerpt
}

/// 超出预算时保留首条（原任务）并从最新的往回装，中间标出省略：重开的子代理最需要知道任务是什么、上次停在哪。
/// Over budget, keep the first entry (the original task) and fill backwards from the newest, marking the cut:
/// a resumed subagent most needs the task and where the last attempt stopped.
fn fit_fallback_summary(parts: &[String], gap_after_first: bool, budget: usize) -> String {
    let chars = |s: &str| s.chars().count();
    let marker = chars(FALLBACK_GAP_MARKER) + 1;
    let Some((first, rest)) = parts.split_first() else { return String::new() };
    let gap_after_first = gap_after_first && !rest.is_empty();
    let total = parts.iter().map(|p| chars(p) + 1).sum::<usize>() - 1 + if gap_after_first { marker } else { 0 };
    let (head, tail, cut) = if total <= budget {
        (first.clone(), rest.iter().collect::<Vec<_>>(), gap_after_first)
    } else {
        let head = fallback_excerpt(first, budget / 2);
        let mut used = chars(&head) + marker;
        let mut tail = Vec::new();
        for part in rest.iter().rev() {
            let need = chars(part) + 1;
            if used + need > budget {
                break;
            }
            used += need;
            tail.push(part);
        }
        tail.reverse();
        let cut = gap_after_first || tail.len() < rest.len();
        (head, tail, cut)
    };
    let mut out = vec![head.as_str()];
    if cut {
        out.push(FALLBACK_GAP_MARKER);
    }
    out.extend(tail.into_iter().map(String::as_str));
    out.join("\n")
}

#[allow(clippy::too_many_arguments)]
pub(super) fn insert_bridge_child_session(
    dispatcher: &Dispatcher, parent: &str, sid: &str, provider: &str, model: &str,
    tier: Tier, thinking: ThinkingLevel, features: &HarnessFeatures, meta: ChildSessionMeta<'_>,
    background: Option<subagent_background::Job>,
) -> Result<(Option<u64>, String)> {
    insert_child_session(dispatcher, parent, sid, provider, model, tier, thinking, features, meta, None, background, None)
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

/// Build a compact read-only projection of TowerStateSnapshot for session.get(include="tower").
/// Compacts `recent_skeletal_history` to lightweight metadata rows (preserving exact array
/// length for UI digests) and drops large internal-only fields like `legacy_prompt_prefix`,
/// preventing multi-megabyte sessions from exceeding MAX_WS_FRAME_BYTES (RESULT_TOO_LARGE).
fn build_tower_summary_value(
    tower: &harness_runtime::TowerStateSnapshot,
    projection: Value,
    budget: Value,
) -> Value {
    let recent_history: Vec<Value> = tower
        .recent_skeletal_history
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "seq": m.seq,
                "role": m.role,
                "is_pinned": m.is_pinned,
                "block_count": m.blocks.len(),
            })
        })
        .collect();
    let mut out = json!({
        "epoch_no": tower.epoch_no,
        "epoch_id": tower.epoch_id,
        "handoff_advice_level": tower.handoff_advice_level,
        "handoff_advice_prompt": tower.handoff_advice_prompt,
        "core_ledger_summary": tower.core_ledger_summary,
        "pinned_items": tower.pinned_items,
        "notes": tower.notes,
        "hot_files": tower.hot_files,
        "chapter_cards": tower.chapter_cards,
        "recent_skeletal_history": recent_history,
        "projection": projection,
        "budget": budget,
    });
    if let Some(ref h) = tower.last_prefix_blake3 {
        out["last_prefix_blake3"] = json!(h);
    }
    if let Some(ref h) = tower.last_canonical_blake3 {
        out["last_canonical_blake3"] = json!(h);
    }
    out
}

fn truncate_utf8_with_suffix(s: &str, max_bytes: usize, suffix: &str) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let keep = max_bytes.saturating_sub(suffix.len());
    let mut cut = keep.min(s.len());
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = String::with_capacity(cut + suffix.len());
    out.push_str(&s[..cut]);
    out.push_str(suffix);
    out
}

fn serialized_len(v: &Value) -> usize {
    serde_json::to_string(v).map_or(usize::MAX, |s| s.len())
}

fn trim_tower_projection_field(resp: &mut Value, max_str_bytes: usize) {
    let Some(ts) = resp.get_mut("tower_summary").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(proj) = ts.get_mut("projection") else {
        return;
    };
    let mut truncated = false;
    match proj {
        Value::String(s) if s.len() > max_str_bytes => {
            *s = truncate_utf8_with_suffix(s, max_str_bytes, "
... [truncated for RPC frame limit]");
            truncated = true;
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                if let Value::String(s) = v {
                    if s.len() > max_str_bytes {
                        *s = truncate_utf8_with_suffix(
                            s,
                            max_str_bytes,
                            "
... [truncated for RPC frame limit]",
                        );
                        truncated = true;
                    }
                }
            }
        }
        _ => {}
    }
    if truncated {
        ts.insert("projection_truncated".into(), json!(true));
    }
}

/// Ensure `session.get` replies always fit within the WebSocket RPC frame budget.
fn fit_session_get_response_budget(resp: &mut Value, max_bytes: usize) {
    if serialized_len(resp) <= max_bytes {
        return;
    }
    // 1. Trim large tower_summary projection text if present.
    trim_tower_projection_field(resp, 65_536);
    if serialized_len(resp) <= max_bytes {
        return;
    }
    // 2. Cap recent_skeletal_history tail to 200 rows.
    if let Some(ts) = resp.get_mut("tower_summary").and_then(Value::as_object_mut) {
        if let Some(arr) = ts.get_mut("recent_skeletal_history").and_then(Value::as_array_mut) {
            let total = arr.len();
            if total > 200 {
                arr.drain(..total - 200);
                ts.insert("recent_skeletal_history_total".into(), json!(total));
                ts.insert("truncated".into(), json!(true));
            }
        }
    }
    if serialized_len(resp) <= max_bytes {
        return;
    }
    // 3. Cap checkpoints tail to 200 rows.
    if let Some(cps) = resp.get_mut("checkpoints").and_then(Value::as_array_mut) {
        let total = cps.len();
        if total > 200 {
            cps.drain(..total - 200);
            resp["checkpoints_total"] = json!(total);
        }
    }
    if serialized_len(resp) <= max_bytes {
        return;
    }
    // 4. Trim tower_summary further if still oversized (e.g., thousands of notes/pins).
    trim_tower_projection_field(resp, 8_192);
    for key in ["recent_skeletal_history", "hot_files", "chapter_cards", "pinned_items", "notes"] {
        if serialized_len(resp) <= max_bytes {
            return;
        }
        if let Some(ts) = resp.get_mut("tower_summary").and_then(Value::as_object_mut) {
            if let Some(arr) = ts.get_mut(key).and_then(Value::as_array_mut) {
                let total = arr.len();
                if total > 50 {
                    arr.drain(..total - 50);
                    ts.insert(format!("{key}_total"), json!(total));
                    ts.insert("truncated".into(), json!(true));
                }
            }
        }
    }
    // 5. Guard timeline responses with huge message text/reasoning as well.
    if serialized_len(resp) > max_bytes {
        let mut dropped = 0usize;
        let mut original_total = 0usize;
        if let Some(msgs) = resp.get_mut("messages").and_then(Value::as_array_mut) {
            original_total = msgs.len();
            for msg in msgs.iter_mut() {
                for field in ["reasoning", "text"] {
                    if let Some(s) = msg.get(field).and_then(Value::as_str).map(str::to_owned) {
                        if s.len() > 32_768 {
                            msg[field] = json!(truncate_utf8_with_suffix(
                                &s,
                                32_768,
                                "
... [truncated for RPC frame limit]"
                            ));
                        }
                    }
                }
            }
        }
        while serialized_len(resp) > max_bytes {
            let can_pop = resp
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|a| a.len() > 1);
            if !can_pop {
                break;
            }
            if let Some(msgs) = resp.get_mut("messages").and_then(Value::as_array_mut) {
                msgs.remove(0);
                dropped += 1;
            }
        }
        if dropped > 0 {
            resp["messages_truncated"] = json!(true);
            resp["messages_total"] = json!(original_total);
        }
    }
}

#[cfg(test)]
mod tower_budget_tests {
    use super::*;
    use harness_types::{Block, Message, Provenance, Role};

    #[test]
    fn tower_summary_compacts_multimegabyte_skeletal_history_within_ws_limit() {
        let mut tower = harness_runtime::TowerStateSnapshot::default();
        let big_text = "x".repeat(6_000);
        for i in 0..400u64 {
            tower.recent_skeletal_history.push(Message {
                id: format!("m-{i}").into(),
                seq: i + 1,
                role: Role::Assistant,
                source: Provenance::Model {
                    provider_id: "test".into(),
                    model_id: "test".into(),
                    tier: Tier::High,
                },
                blocks: vec![Block::Text { text: big_text.clone() }],
                complete: true,
                is_pinned: i == 0,
                native_items: Vec::new(),
                skeletal_summary: String::new(),
                canonical_bytes_ref: None,
                extracted_notes: Vec::new(),
            });
        }
        // Raw snapshot would exceed 2.4 MiB (> MAX_WS_FRAME_BYTES).
        assert!(serde_json::to_string(&tower).unwrap().len() > harness_types::rpc::MAX_WS_FRAME_BYTES);

        let mut resp = json!({
            "tower_summary": build_tower_summary_value(&tower, json!("rendered layer3"), json!({"used": 100})),
            "checkpoints": [],
        });
        fit_session_get_response_budget(
            &mut resp,
            harness_types::rpc::MAX_WS_FRAME_BYTES - 65_536,
        );
        let serialized = serde_json::to_string(&resp).unwrap();
        assert!(
            serialized.len() < harness_types::rpc::MAX_WS_FRAME_BYTES,
            "expected < MAX_WS_FRAME_BYTES, got {}",
            serialized.len()
        );
        assert_eq!(
            resp["tower_summary"]["recent_skeletal_history"].as_array().unwrap().len(),
            400
        );
        assert_eq!(resp["tower_summary"]["epoch_id"], "epoch-1");
    }
}
