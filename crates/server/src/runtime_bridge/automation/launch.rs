//! Starts the session of one run and archives it when the run is complete.

use super::*;

impl RuntimeService {
    /// Resolve main and child routes for any `WorkflowAutomation`.
    pub(in crate::runtime_bridge) fn resolve_automation_routes(
        &self,
        automation: &WorkflowAutomation,
        router: &mut TierRouterConfig,
    ) -> Result<(TierBindingTarget, TierBindingTarget)> {
        let legacy = auto_makefun::Settings::from_automation(automation);
        self.makefun_routes(&legacy, router)
    }

    /// Launch one session + opening turn for a `WorkflowAutomation`.
    pub(in crate::runtime_bridge) async fn launch_automation(
        &self,
        device: &Device,
        automation: &WorkflowAutomation,
        prompt_override: Option<&str>,
    ) -> Result<(String, String)> {
        let root_buf = automation.effective_root()?;
        let root = root_buf.as_path();
        if !root.is_absolute() {
            return Err(Error::invalid());
        }
        tokio::fs::create_dir_all(root).await.map_err(|_| Error::rpc(-32603, "AUTOMATION_WORKSPACE"))?;
        let workspace_str = root.to_str().ok_or_else(Error::invalid)?;
        let canonical = Self::validate_explicit_workspace_dir(workspace_str)?;
        if !Path::new(&Self::display_workspace_path(&canonical)).eq(root) {
            return Err(Error::rpc(-32603, "AUTOMATION_WORKSPACE_REDIRECTED"));
        }

        let prompt = if let Some(ov) = prompt_override {
            ov.to_owned()
        } else if automation.template == "auto_makefun" {
            let prompt_path = harness_tools::files::resolve_workspace_path(root, ".auto/prompt.md")
                .map_err(|_| Error::rpc(-32603, "MAKEFUN_PROMPT"))?;
            match tokio::fs::read_to_string(prompt_path.abs).await {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if automation.prompt_template.trim().is_empty() {
                        auto_makefun::DEFAULT_PROMPT.to_owned()
                    } else {
                        automation.prompt_template.clone()
                    }
                }
                Err(_) => return Err(Error::rpc(-32603, "MAKEFUN_PROMPT")),
            }
        } else if !automation.prompt_template.trim().is_empty() {
            automation.prompt_template.clone()
        } else {
            return Err(Error::invalid());
        };

        let id = auth::random_secret()?;
        let stamp: String = self.store.read_with(|db| {
            Ok(db.query_row("SELECT strftime('%Y%m%d-%H%M%f','now','localtime')", [], |r| r.get(0))?)
        })?;
        let run_workspace = root.join(format!("{stamp}-{}", &id[..8]));
        tokio::fs::create_dir(&run_workspace).await.map_err(|_| Error::rpc(-32603, "AUTOMATION_WORKSPACE"))?;

        let cmd_prefix = if automation.template == "auto_makefun" { "makefun" } else { "automation" };
        let session = self.create_with_automation(
            device,
            json!({
                "command": { "id": format!("{cmd_prefix}-create-{id}"), "created_at_ms": auth::now_ms() },
                "workspace_path": run_workspace,
                "title": format!("{} ({})", automation.name, &stamp[..stamp.len().min(13)]),
                "policy_id": "auto_approve",
            }),
            automation,
        )?;
        let sid = session["session_id"].as_str().ok_or_else(Error::internal)?.to_owned();
        let sent = self
            .turn_send(
                device,
                json!({
                    "command": { "id": format!("{cmd_prefix}-send-{id}"), "created_at_ms": auth::now_ms() },
                    "session_id": sid,
                    "content": [{ "type": "text", "text": prompt }],
                }),
            )
            .await?;
        let input_id = sent["input_id"].as_str().unwrap_or("").to_owned();

        let last_key = format!("automation:last_run:{}", automation.id);
        let now = auth::now_ms();
        let _ = self.store.write_with(move |tx, _| {
            tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES(?1,?2)", (&last_key, now.to_string()))?;
            Ok(())
        });
        Ok((sid, input_id))
    }

    pub(super) fn automation_device(&self, automation: &WorkflowAutomation) -> Result<Device> {
        if automation.id == AUTO_MAKEFUN_ID && automation.owner_device_id.is_none() {
            return self.makefun_device();
        }
        let owner = automation.owner_device_id.as_deref().unwrap_or(auth::LOCAL_ADMIN_ID).to_owned();
        let (mut device, scopes) = self.store.read_with(move |db| {
            Ok(db.query_row(
                "SELECT id,label,auth_revision,created_at_ms,expires_at_ms,revoked_at_ms,scopes_json
                 FROM device WHERE id=?1",
                [&owner],
                |r| {
                    Ok((
                        Device {
                            id: r.get(0)?,
                            label: r.get(1)?,
                            auth_revision: r.get(2)?,
                            created_at_ms: r.get(3)?,
                            expires_at_ms: r.get(4)?,
                            revoked_at_ms: r.get(5)?,
                            scopes: vec![],
                        },
                        r.get::<_, String>(6)?,
                    ))
                },
            )?)
        })?;
        device.scopes = serde_json::from_str(&scopes)?;
        auth::Auth::new(self.store.clone()).current(&device, auth::now_ms())?;
        device.require(harness_types::DeviceScope::Manage)?;
        device.require(harness_types::DeviceScope::Send)?;
        Ok(device)
    }

    pub(in crate::runtime_bridge) async fn archive_automation_session(&self, sid: String, run: String) -> Result<()> {
        let key = sid.clone();
        let run_key = run.clone();
        let row: Option<(i64, String, Option<String>)> = self.store.read_with(move |db| {
            Ok(db
                .query_row(
                    "SELECT st.last_seq, json_extract(s.settings_json,'$.origin'), json_extract(s.settings_json,'$.automation_id')
                     FROM stream st JOIN session s ON st.id=s.id
                     WHERE s.id=?1 AND s.state NOT IN ('archived','deleted') AND s.parent_session_id IS NULL
                     AND json_extract(s.settings_json,'$.origin') IN ('auto_makefun','automation')
                     AND EXISTS(SELECT 1 FROM event i JOIN event r ON r.stream_id=i.stream_id AND r.type='run.started' AND r.run_id=?2
                        AND json_extract(r.payload_json,'$.input_ids[0]')=json_extract(i.payload_json,'$.input_id')
                        WHERE i.stream_id=s.id AND i.type='input.enqueued'
                          AND (json_extract(i.payload_json,'$.command_id') GLOB 'makefun-send-*'
                               OR json_extract(i.payload_json,'$.command_id') GLOB 'automation-send-*')
                        AND NOT EXISTS(SELECT 1 FROM event u WHERE u.stream_id=s.id AND u.type='input.enqueued' AND u.seq<>i.seq
                            AND COALESCE(json_extract(u.payload_json,'$.role'),'user')='user'))",
                    (key, run_key),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok())
        })?;
        if let Some((seq, origin, aid)) = row {
            let device = if origin == "auto_makefun" {
                self.makefun_device()?
            } else {
                let list = load_automations(&self.store)?;
                match aid.as_deref().and_then(|id| list.iter().find(|a| a.id == id)) {
                    Some(a) => self.automation_device(a)?,
                    None => auth::Auth::new(self.store.clone()).local_admin()?,
                }
            };
            self.session_archive(
                &device,
                json!({
                    "session_id": sid,
                    "expected_seq": seq.to_string(),
                    "archived": true,
                    "command": { "id": format!("automation-archive-{run}"), "created_at_ms": auth::now_ms() }
                }),
            )
            .await?;
        }
        Ok(())
    }
}
