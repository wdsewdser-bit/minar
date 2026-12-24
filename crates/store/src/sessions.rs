//! Creates workspaces and sessions.

use harness_types::{EventId, SessionId, Tier, WorkspaceId};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::commands::{check_command_dedupe, record_command_dedupe, CommandOutcome, IdempotentCommand};
use crate::file_changes::normalize_workspace_path_key;
use crate::writer::Store;
use crate::StoreError;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    pub session_id: SessionId,
    pub workspace_id: WorkspaceId,
    pub title: String,
    pub baseline_tier: Tier,
    pub backend_id: String,
    pub model_id: String,
    pub features_json: Value,
    pub policy_json: Value,
    pub settings_json: Value,
    pub created_at_ms: i64,
    pub event_id: EventId,
    pub command: Option<IdempotentCommand>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSessionResult {
    pub session_id: SessionId,
    pub seq: u64,
    pub gseq: u64,
}

impl Store {
    pub fn create_workspace(
        &self,
        workspace_id: WorkspaceId,
        path_display: impl Into<String>,
        path_key: impl Into<String>,
        created_at_ms: i64,
    ) -> Result<(), StoreError> {
        let path_display = path_display.into();
        let path_key_raw = path_key.into();
        if workspace_id.as_str().trim().is_empty() || path_display.trim().is_empty() {
            return Err(StoreError::InvalidArgument("workspace_id and path_display must not be empty".to_owned()));
        }
        let normalized_key = normalize_workspace_path_key(&path_key_raw)?;
        self.write_with_config(move |tx, _, _| {
            let existing_by_id: Option<String> = tx
                .query_row("SELECT path_key FROM workspace WHERE id = ?1", params![workspace_id.as_str()], |row| {
                    row.get(0)
                })
                .optional()?;
            if let Some(existing_key) = existing_by_id {
                let norm_existing = normalize_workspace_path_key(&existing_key)?;
                if norm_existing == normalized_key {
                    return Ok(());
                }
                return Err(StoreError::InvalidArgument(format!(
                    "workspace {} already exists with path_key {}, cannot rebind to {}",
                    workspace_id, existing_key, normalized_key
                )));
            }

            let mut ws_stmt = tx.prepare("SELECT id, path_key FROM workspace")?;
            let mut rows = ws_stmt.query([])?;
            while let Some(row) = rows.next()? {
                let existing_id: String = row.get(0)?;
                let existing_key: String = row.get(1)?;
                if normalize_workspace_path_key(&existing_key).map(|k| k == normalized_key).unwrap_or(false) {
                    return Err(StoreError::InvalidArgument(format!(
                        "workspace path_key {} already bound to workspace {}",
                        normalized_key, existing_id
                    )));
                }
            }

            tx.execute(
                "INSERT INTO workspace (id, path_display, path_key, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![workspace_id.as_str(), path_display, normalized_key, created_at_ms],
            )?;
            Ok(())
        })
    }

    pub fn create_session(&self, req: CreateSessionRequest) -> Result<CommandOutcome<CreateSessionResult>, StoreError> {
        if req.session_id.as_str().trim().is_empty()
            || req.workspace_id.as_str().trim().is_empty()
            || req.event_id.as_str().trim().is_empty()
        {
            return Err(StoreError::InvalidArgument(
                "session_id, workspace_id, and event_id must not be empty".to_owned(),
            ));
        }
        let features_str = serde_json::to_string(&req.features_json)?;
        let policy_str = serde_json::to_string(&req.policy_json)?;
        let settings_str = serde_json::to_string(&req.settings_json)?;
        let tier_str = tier_to_str(req.baseline_tier);

        self.write_with_config(move |tx, _, _| {
            if let Some(cmd) = &req.command {
                if let Some(replayed) = check_command_dedupe::<CreateSessionResult>(tx, cmd)? {
                    return Ok(replayed);
                }
                if let Some(expected) = cmd.expected_seq {
                    let actual: u64 = tx
                        .query_row(
                            "SELECT last_seq FROM stream WHERE id = ?1",
                            params![req.session_id.as_str()],
                            |row| row.get::<_, i64>(0),
                        )
                        .optional()?
                        .unwrap_or(0) as u64;
                    if expected != 0 || actual != 0 {
                        return Err(StoreError::RevisionConflict {
                            stream_id: req.session_id.to_string(),
                            expected_seq: expected,
                            actual_seq: actual,
                        });
                    }
                }
            }

            tx.execute(
                "INSERT INTO stream (id, kind, last_seq) VALUES (?1, 'session', 1)",
                params![req.session_id.as_str()],
            )?;
            tx.execute(
                "INSERT INTO session (
                    id, workspace_id, title, baseline_tier, active_tier,
                    backend_id, model_id, features_json, policy_json, settings_json,
                    state, created_at_ms, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9, 'idle', ?10, ?10)",
                params![
                    req.session_id.as_str(),
                    req.workspace_id.as_str(),
                    req.title,
                    tier_str,
                    req.backend_id,
                    req.model_id,
                    features_str,
                    policy_str,
                    settings_str,
                    req.created_at_ms
                ],
            )?;
            tx.execute(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms, payload_json
                 ) VALUES (?1, ?2, 1, 'session.created', 1, ?3, ?4)",
                params![req.event_id.as_str(), req.session_id.as_str(), req.created_at_ms, "{}"],
            )?;
            let gseq = tx.last_insert_rowid() as u64;
            let res = CreateSessionResult { session_id: req.session_id.clone(), seq: 1, gseq };

            if let Some(cmd) = &req.command {
                record_command_dedupe(tx, cmd, gseq, &res)?;
            }

            Ok(CommandOutcome { replayed: false, accepted_gseq: gseq, result: res })
        })
    }
}

fn tier_to_str(tier: Tier) -> &'static str {
    match tier {
        Tier::Low => "low",
        Tier::Med => "med",
        Tier::High => "high",
        Tier::XHigh => "xhigh",
    }
}
