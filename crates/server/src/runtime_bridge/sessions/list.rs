//! session.list: the directory of sessions, and the workspaces they ran in.

use super::*;

/// 会话目录语句。每次目录轮询都会跑，事件表上的子查询必须走索引；计划由
/// session_list_tests::directory_queries_use_event_indexes 守住。
/// Directory statements run on every directory poll, so their event subqueries must stay
/// index-only; session_list_tests::directory_queries_use_event_indexes guards the plan.
pub(in crate::runtime_bridge) const SESSION_LIST_SQL: &str = "SELECT s.id, s.workspace_id, w.path_display, s.title, s.baseline_tier, s.active_tier, s.backend_id, s.model_id, s.state,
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

pub(in crate::runtime_bridge) const WORKSPACE_LIST_SQL: &str = "SELECT w.id, w.path_display, w.created_at_ms,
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
    pub fn session_list(&self, params: Value) -> Result<Value> {
        let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(100).min(500);
        let workspace_id = params.get("workspace_id").and_then(Value::as_str).map(str::to_owned);
        let archived = params.get("archived").and_then(Value::as_bool);

        let default_ws_display = Self::display_workspace_path(&self.workspaces_base_dir.join("default"));
        let after = params
            .get("after_gseq")
            .map(|v| {
                let n = decimal(v.as_str().ok_or_else(Error::invalid)?)?;
                i64::try_from(n).map_err(|_| Error::invalid())
            })
            .transpose()?;
        let (items, ws_rows, has_default, directory_gseq) = self.store.read_with(move |c| {
            // Capture the cut first. Concurrent commits can be listed early, but
            // must never be skipped by the next incremental directory request.
            let directory_gseq: i64 =
                c.query_row("SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)", [], |r| {
                    r.get(0)
                })?;
            // Backfilled events can advance the delta cursor without being recent activity.
            let mut q = c.prepare(SESSION_LIST_SQL)?;
            let arch_flag: Option<i64> = archived.map(|b| if b { 1 } else { 0 });
            let mut rows = q.query((workspace_id, arch_flag, limit as i64, after))?;
            let mut out = Vec::new();
            let mut through = after.unwrap_or(0);
            while let Some(r) = rows.next()? {
                let ws_id: String = r.get(1)?;
                let ws_path_raw: Option<String> = r.get(2)?;
                let ws_path =
                    ws_path_raw.map(|p| Self::display_workspace_path(Path::new(&p))).unwrap_or_else(|| ws_id.clone());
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
        let switches = self.registry.switches();
        for item in &mut items {
            if let Some(id) = item["backend"].as_str().map(str::to_owned) {
                item["selection_status"] = json!(switches.selection_status(&id));
            }
        }
        Ok(json!({ "items": items, "workspaces": workspaces, "directory_gseq": directory_gseq.to_string() }))
    }
}
