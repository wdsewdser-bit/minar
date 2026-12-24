//! Native session resume refs, checkpoint lookup, and context operations.

use super::*;

type StoreResult<T> = std::result::Result<T, harness_store::StoreError>;

/// 后端原生会话引用的持久化键：按后端种类与会话区分，重启后据此续接。
/// Meta key for a backend-native resume ref, scoped by backend kind and session.
fn backend_resume_key(backend_kind: &str, session_id: &str) -> String {
    format!("provider_resume:{backend_kind}:{session_id}")
}

/// A failed read or write of the native conversation state ends the step. Going on as if nothing were stored
/// would open a new conversation, and the user would lose the cached one without a word.
pub(super) fn store_error(error: harness_store::StoreError) -> ProviderError {
    ProviderError::Protocol { message: error.to_string() }
}

/// The native conversation a later turn of this session can resume.
pub(super) fn load_backend_resume(store: &Store, backend_kind: &str, session_id: &str) -> StoreResult<Option<String>> {
    let key = backend_resume_key(backend_kind, session_id);
    let raw = store.read_with(|c| harness_store::meta::get_raw(c, &key))?;
    let saved: Option<Value> = raw.and_then(|raw| serde_json::from_str(&raw).ok());
    let native_ref = saved.as_ref().and_then(|saved| saved["native_ref"].as_str()).map(str::trim);
    Ok(native_ref.filter(|s| !s.is_empty()).map(str::to_owned))
}

/// A handoff pins the SDK prefix to the native ref, not to the changing Harness assembly.
pub(super) fn load_claude_resume_system_prompt(
    store: &Store,
    kind: &str,
    sid: &str,
    native_ref: &str,
) -> StoreResult<Option<String>> {
    let key = backend_resume_key(kind, sid);
    store.read_with(|c| {
        let mut stmt = c.prepare(
            "SELECT json_extract(value_json,'$.system_prompt') FROM meta
            WHERE key=?1 AND json_extract(value_json,'$.native_ref')=?2",
        )?;
        let mut rows = stmt.query((&key, native_ref))?;
        match rows.next()? {
            Some(row) => Ok(row.get(0)?),
            None => Ok(None),
        }
    })
}

/// 持久化某会话的后端原生会话引用（幂等覆盖）/ Persist the native resume ref of a session.
pub(super) fn persist_backend_resume(
    store: &Store,
    backend_kind: &str,
    session_id: &str,
    native_ref: &str,
    run: &str,
) -> bool {
    let Some(save) = save_backend_resume(backend_kind, session_id, native_ref, run) else { return false };
    saved_backend_resume(backend_kind, session_id, store.write_with(move |tx, _| save(tx)))
}

/// The write that saves a native reference, or none for an empty one.
fn save_backend_resume(
    backend_kind: &str,
    session_id: &str,
    native_ref: &str,
    run: &str,
) -> Option<impl Fn(&rusqlite::Transaction<'_>) -> StoreResult<()> + Send + 'static> {
    let native_ref = native_ref.trim().to_owned();
    if native_ref.is_empty() {
        return None;
    }
    let key = backend_resume_key(backend_kind, session_id);
    let value = json!({ "native_ref": native_ref }).to_string();
    let claude = harness_types::is_claude_kind(backend_kind);
    let (sid, run) = (session_id.to_owned(), run.to_owned());
    Some(move |tx: &rusqlite::Transaction<'_>| {
        // A queued checkpoint from the retiring native stream cannot overwrite the committed candidate.
        if claude && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND run_id=?2 AND type='context.bridge_handoff' AND json_extract(payload_json,'$.old_native_session')=?3)",
            (&sid, &run, &native_ref), |r| r.get::<_, bool>(0))? { return Ok(()); }
        tx.execute(
            "INSERT INTO meta(key,value_json) VALUES (?1,?2)
             ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json
             WHERE NOT ?3 OR json_extract(meta.value_json,'$.native_ref') IS NOT json_extract(excluded.value_json,'$.native_ref')",
            (&key, &value, claude),
        )?;
        Ok(())
    })
}

fn saved_backend_resume(backend_kind: &str, session_id: &str, saved: StoreResult<()>) -> bool {
    if let Err(e) = &saved {
        eprintln!("failed to persist backend resume ref ({backend_kind}/{session_id}): {e}");
    }
    saved.is_ok()
}

/// 清除某会话持久化的后端原生会话引用（用于路由切换后强制新开原生会话）。
pub(super) async fn clear_backend_resume(store: &Store, backend_kind: &str, session_id: &str) {
    let key = backend_resume_key(backend_kind, session_id);
    let cleared = persistence::write_in_order(store, move |tx| harness_store::meta::delete(tx, &key).map(|_| ()));
    if let Err(e) = cleared.await {
        eprintln!("failed to clear backend resume ref ({backend_kind}/{session_id}): {e}");
    }
}

fn native_model_key(session_id: &str) -> String {
    format!("claude_native_model:{session_id}")
}

/// The model that wrote the native Claude conversation of a session.
pub(super) fn native_model(store: &Store, session_id: &str) -> StoreResult<Option<String>> {
    store.read_with(|c| harness_store::meta::get(c, &native_model_key(session_id)))
}

/// Record the model that is about to use the native conversation. A switch drops the stored resume ref in the
/// same transaction: when the first turn on the new model fails, the next one must not resume the old conversation.
pub(super) async fn claim_native_model(
    store: &Store,
    backend_kind: &str,
    session_id: &str,
    model_id: &str,
    switched: bool,
) -> StoreResult<()> {
    let resume_key = backend_resume_key(backend_kind, session_id);
    let model_key = native_model_key(session_id);
    let model_id = model_id.to_owned();
    let claim = move |tx: &rusqlite::Transaction<'_>| {
        if switched {
            harness_store::meta::delete(tx, &resume_key)?;
        }
        harness_store::meta::set(tx, &model_key, &model_id)
    };
    persistence::write_in_order(store, claim).await
}

/// Saves the native conversation of a running turn, so that a restarted process resumes the same one.
#[derive(Clone)]
pub(super) struct BackendCheckpointSink {
    pub store: Store,
    pub session_id: String,
    pub backend_kind: String,
}

impl BackendCheckpointSink {
    pub(super) async fn save_native_ref(&self, native_ref: &str, run: &str) -> bool {
        let Some(save) = save_backend_resume(&self.backend_kind, &self.session_id, native_ref, run) else {
            return false;
        };
        saved_backend_resume(&self.backend_kind, &self.session_id, persistence::write_in_order(&self.store, save).await)
    }

    /// The place in the native transcript that a rewind to the end of this run needs. Only Claude has one.
    pub(super) async fn save_anchor(&self, anchor: &str, run: &str) -> StoreResult<()> {
        if !harness_types::is_claude_kind(&self.backend_kind) {
            return Ok(());
        }
        let key = format!("backend_anchor:{}:{run}", self.session_id);
        let value = json!({ "anchor": anchor }).to_string();
        persistence::write_in_order(&self.store, move |tx| harness_store::meta::set_raw(tx, &key, &value)).await
    }

    /// The backend has seen the context change up to `seq`: do not send it again.
    pub(super) async fn acknowledge_context(&self, seq: u64) -> StoreResult<()> {
        let key = format!("context_ack:{}:{}", self.backend_kind, self.session_id);
        persistence::write_in_order(&self.store, move |tx| harness_store::meta::set_raw(tx, &key, &seq.to_string()))
            .await
    }
}

/// 持久激活事件就是后端同步发件箱，ACK 持久化后不重复闪回。
/// Durable activation events form the backend synchronization outbox.
pub(super) fn pending_backend_context(
    store: &Store,
    sid: &str,
    kind: &str,
) -> std::result::Result<Option<(u64, harness_runtime::ContextSpecPayload)>, ProviderError> {
    let load = || -> Result<_> {
        let key = format!("context_ack:{kind}:{sid}");
        let row: Option<(u64,String)> = store.read_with(|c| {
            let mut q = c.prepare("SELECT gseq,payload_json FROM event WHERE stream_id=?1 AND type='context.activated' AND gseq>COALESCE((SELECT CAST(value_json AS INTEGER) FROM meta WHERE key=?2),0) AND COALESCE(operation_id,'') NOT LIKE 'undo:%' AND COALESCE(operation_id,'') NOT IN (SELECT substr(operation_id,6) FROM event WHERE stream_id=?1 AND operation_id LIKE 'undo:%') ORDER BY gseq DESC LIMIT 1")?;
            let mut rows = q.query((sid,key))?;
            Ok(if let Some(r)=rows.next()? {Some((r.get(0)?,r.get(1)?))}else{None})
        })?;
        let Some((seq, payload)) = row else {
            return Ok(None);
        };
        let payload: Value = serde_json::from_str(&payload)?;
        let hash = payload["context_spec_ref"]["blake3"].as_str().ok_or_else(Error::internal)?;
        let bytes = store.get_blob(hash)?.ok_or_else(Error::internal)?;
        Ok(Some((seq, serde_json::from_slice(&bytes)?)))
    };
    load().map_err(|e| ProviderError::Protocol { message: e.to_string() })
}

pub(super) fn checkpoint_native_ref(store: &Store, sid: &str, checkpoint: &str) -> Option<(String, u64)> {
    harness_runtime::rewind::sealed_checkpoint_native_ref(store, sid, checkpoint)
}

/// Validate the sealed anchor against the persisted native session, not the bridge process.
pub(super) fn validate_claude_checkpoint_anchor(
    store: &Store,
    bridge: &ClaudeBridge,
    kind: &str,
    sid: &str,
    anchor: &str,
) -> std::result::Result<(), RuntimeError> {
    let native = load_backend_resume(store, kind, sid)?
        .ok_or_else(|| RuntimeError::InvalidArgument("UNSAFE_REWIND_ANCHOR: no persisted native session".into()))?;
    if bridge.claude_session_id(sid).as_deref().is_some_and(|live| live != native) {
        return Err(RuntimeError::InvalidArgument(
            "UNSAFE_REWIND_ANCHOR: live and persisted native sessions differ".into(),
        ));
    }
    let path: String = store.read_with(|c| {
        Ok(c.query_row(
            "SELECT w.path_display FROM session s JOIN workspace w ON w.id=s.workspace_id WHERE s.id=?1",
            [sid],
            |r| r.get(0),
        )?)
    })?;
    let path = PathBuf::from(path);
    let cwd = std::fs::canonicalize(&path).unwrap_or(path);
    bridge
        .validate_transcript_rewind(&native, &cwd, anchor)
        .map_err(|err| RuntimeError::InvalidArgument(err.to_string()))
}

type Gate = tokio::sync::OwnedMutexGuard<()>;

/// A revert or compact request, with the state of the idle session it applies to.
struct ContextChange {
    service: RuntimeService,
    device: Device,
    sid: String,
    operation: String,
    params: Value,
    provider: ProviderId,
    context: harness_runtime::actor::ContextStateSnapshot,
}

struct RevertPlan {
    operation: String,
    target: RevertTarget,
    cutoff: u64,
    mode: harness_types::rpc::RevertMode,
    reviewed: Option<String>,
}

impl ContextChange {
    fn requested_checkpoint(&self) -> Result<Option<&harness_runtime::rewind::CheckpointEntry>> {
        let id = self.params.get("target_checkpoint_id").and_then(Value::as_str);
        id.map(|id| {
            let known = self.context.checkpoints.iter().find(|c| c.checkpoint_id.as_str() == id);
            known.ok_or_else(Error::not_found)
        })
        .transpose()
    }

    /// Where the revert goes. A request that cannot work is refused here, before any job is cancelled.
    fn plan_revert(&self) -> Result<RevertPlan> {
        use harness_types::rpc::RevertMode;
        let Self { service, device, sid, params, .. } = self;
        let checkpoint = self.requested_checkpoint()?;
        // Undo returns to just before the revert; backends skip the pair.
        let undo = if params["undo"].as_bool() == Some(true) {
            Some(service.undoable_revert(sid)?.ok_or_else(|| Error::rpc(-32019, "NOTHING_TO_UNDO"))?)
        } else {
            None
        };
        let (target, cutoff) = match &undo {
            Some((_, before)) => (RevertTarget::Seq(*before), *before),
            None => service.resolve_revert_target(sid, params, &self.context.window_messages, checkpoint)?,
        };
        let reviewed = params
            .get("reviewed_fingerprint")
            .map(|value| {
                let hash = value.as_str().filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
                hash.map(str::to_owned).ok_or_else(Error::invalid)
            })
            .transpose()?;
        let mode: RevertMode = serde_json::from_value(params["mode"].clone())?;
        if undo.is_some() && (mode != RevertMode::ContextOnly || reviewed.is_some()) {
            return Err(Error::invalid());
        }
        if mode != RevertMode::ContextOnly {
            device.require(harness_types::DeviceScope::Exec)?;
        }
        if let Some(checkpoint) = checkpoint.filter(|_| mode != RevertMode::FilesOnly) {
            self.check_native_target(Some(checkpoint))?;
        }
        let operation = undo.map_or_else(|| self.operation.clone(), |(reverted, _)| format!("undo:{reverted}"));
        Ok(RevertPlan { operation, target, cutoff, mode, reviewed })
    }

    fn check_squash_target(&self) -> Result<()> {
        let target = self.requested_checkpoint()?.map(|cp| &cp.checkpoint_id);
        let first = self.context.tx_start_checkpoint_id.as_ref();
        let basis = harness_runtime::rewind::resolve_squash_checkpoint(&self.context.checkpoints, first, target)
            .map_err(runtime_rpc_error)?;
        self.check_native_target(basis.as_ref())
    }

    /// The native conversation must be able to go back to the same place.
    fn check_native_target(&self, checkpoint: Option<&harness_runtime::rewind::CheckpointEntry>) -> Result<()> {
        let (service, sid) = (&self.service, &self.sid);
        let native = checkpoint.and_then(|cp| checkpoint_native_ref(&service.store, sid, cp.checkpoint_id.as_str()));
        service.validate_native_target(sid, &self.provider, native.as_ref().map(|(anchor, _)| anchor.as_str()))
    }
}

struct RewindBarrier<'a> {
    service: &'a RuntimeService,
    sid: &'a str,
}
impl Drop for RewindBarrier<'_> {
    fn drop(&mut self) {
        self.service.rewinding.lock().unwrap().remove(self.sid);
        self.service.registry.agy_mcp.wake_jobs(self.sid);
    }
}

impl RuntimeService {
    pub(super) fn reject_while_rewinding(&self, sid: &str) -> Result<()> {
        if self.rewinding.lock().unwrap().contains(sid) {
            return Err(Error::rpc(-32006, "SESSION_BUSY"));
        }
        Ok(())
    }

    /// Read-only preview: no actor creation, native bridge, tools, cancellation, or writer.
    pub fn session_revert_preview(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Read)?;
        let sid = params["session_id"].as_str().ok_or_else(Error::invalid)?;
        let mode: harness_types::rpc::RevertMode = serde_json::from_value(params["mode"].clone())?;
        if params.get("undo").is_some() {
            return Err(Error::invalid());
        }
        if mode != harness_types::rpc::RevertMode::ContextOnly {
            device.require(harness_types::DeviceScope::Exec)?;
        }
        self.reject_while_rewinding(sid)?;
        if self.pending_submissions.lock().expect("pending").contains_key(sid) {
            return Err(Error::rpc(-32006, "SESSION_BUSY"));
        }
        if sessions::is_child_session(&self.store, sid)? {
            return Err(Error::rpc(-32602, "PRIVATE_SUBAGENT_SESSION"));
        }
        let (expected, workspace, busy, archived) = self
            .store
            .read_with(|c| {
                let mut q = c.prepare(
                    "SELECT st.last_seq, w.path_display, EXISTS(SELECT 1 FROM run r WHERE r.session_id=s.id
                   AND r.state IN ('starting','running','gated','stopping')), s.state='archived'
                 FROM session s JOIN stream st ON st.id=s.id JOIN workspace w ON w.id=s.workspace_id
                 WHERE s.id=?1 AND s.state<>'deleted'",
                )?;
                let mut rows = q.query([sid])?;
                Ok(if let Some(row) = rows.next()? {
                    Some((
                        row.get::<_, u64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                } else {
                    None
                })
            })?
            .ok_or_else(Error::not_found)?;
        if busy {
            return Err(Error::rpc(-32006, "SESSION_BUSY"));
        }
        if archived {
            return Err(Error::rpc(-32019, "SESSION_ARCHIVED"));
        }
        let context =
            harness_runtime::reconstruct_session_context_up_to(&self.store, &SessionId::new(sid), Some(expected), None)
                .map_err(runtime_rpc_error)?;
        let checkpoint = params
            .get("target_checkpoint_id")
            .and_then(Value::as_str)
            .map(|id| context.checkpoints.iter().find(|c| c.checkpoint_id.as_str() == id).ok_or_else(Error::not_found))
            .transpose()?;
        let (target, _) = self.resolve_revert_target(sid, &params, &context.window_messages, checkpoint)?;
        let workspace = PathBuf::from(workspace);
        let plan = harness_runtime::rewind::RevertRequest {
            session_id: SessionId::new(sid),
            target,
            mode,
            workspace_root: Some(std::fs::canonicalize(&workspace).unwrap_or(workspace)),
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: Some(expected),
            operation_id: None,
        };
        let preview = harness_runtime::rewind::preview_store_revert(&self.store, &plan).map_err(runtime_rpc_error)?;
        if self.store.get_stream_last_seq(sid)? != Some(expected) {
            return Err(Error::rpc(-32005, "REVISION_CONFLICT"));
        }
        let mut response = serde_json::to_value(preview)?;
        response["expected_seq"] = json!(expected.to_string());
        Ok(response)
    }

    /// Revert or compact a session. Clients learn about the change from the durable events of the runtime.
    pub async fn session_context_mutate(&self, device: &Device, method: &str, params: Value) -> Result<Value> {
        let cmd = parse_idempotent_command(device, method, &params)?;
        if let Some(prior) = persistence::lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(prior);
        }
        let sid = params["session_id"].as_str().ok_or_else(Error::invalid)?;
        let gate = self.session_gate(sid).lock_owned().await;
        if let Some(prior) = persistence::lookup_dedupe_async(&self.store, &cmd).await? {
            return Ok(prior);
        }
        self.reject_while_rewinding(sid)?;
        self.rewinding.lock().unwrap().insert(sid.to_owned());
        let _barrier = RewindBarrier { service: self, sid };
        let expected = params["expected_seq"].as_str().ok_or_else(Error::invalid).and_then(decimal)?;
        if self.pending_submissions.lock().expect("pending").get(sid).copied().unwrap_or(0) > 0 {
            return Err(Error::rpc(-32006, "SESSION_BUSY"));
        }
        let handle = self.open_main_session(sid).await?;
        let snapshot = handle.snapshot().await.map_err(runtime_rpc_error)?;
        if snapshot.state != harness_runtime::SessionActorState::Idle || snapshot.pending_turns > 0 {
            return Err(Error::rpc(-32006, "SESSION_BUSY"));
        }
        let change = ContextChange {
            service: self.clone(),
            device: device.clone(),
            sid: sid.to_owned(),
            operation: format!("op-{}", cmd.command_id.as_str()),
            params: params.clone(),
            provider: snapshot.active.provider_id,
            context: handle.context_snapshot().await.map_err(runtime_rpc_error)?,
        };
        let (_gate, result) = if method == "session.revert" {
            self.revert_session(&handle, change, expected, gate).await?
        } else {
            self.compact_session(&handle, change, expected, gate).await?
        };
        self.accept_context_change(sid, cmd, result).await
    }

    /// The actor of a session that a user works in. Opening it can replay the whole history.
    async fn open_main_session(&self, sid: &str) -> Result<SessionActorHandle> {
        let (service, sid) = (self.clone(), sid.to_owned());
        crate::blocking(move || {
            if sessions::is_child_session(&service.store, &sid)? {
                return Err(Error::rpc(-32602, "PRIVATE_SUBAGENT_SESSION"));
            }
            service.ensure_session(&sid)
        })
        .await
    }

    async fn revert_session(
        &self,
        handle: &SessionActorHandle,
        change: ContextChange,
        expected: u64,
        gate: Gate,
    ) -> Result<(Gate, Value)> {
        let sid = change.sid.clone();
        let RevertPlan { operation, target, cutoff, mode, reviewed } =
            crate::blocking(move || change.plan_revert()).await?;
        let workspace_root =
            self.sessions.lock().expect("sessions").get(&sid).map(|session| session.workspace_root.clone());
        let request = harness_runtime::rewind::RevertRequest {
            session_id: SessionId::new(&sid),
            target: target.clone(),
            mode,
            workspace_root,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        };
        // Reviewed applies only: reject root CAS or a changed file plan before cancelling jobs.
        if let Some(fingerprint) = &reviewed {
            self.check_reviewed_revert(&request, expected, fingerprint).await?;
        }
        let (gate, refreshed) = self.cancel_rewound_jobs(&sid, cutoff, Some(&request), expected, gate).await?;
        // Allowed settlement events can change the revision and write journal. The
        // user's reviewed scope still must match; actual restoration keeps its own disk CAS.
        if let Some(fingerprint) = &reviewed {
            self.check_reviewed_revert(&request, refreshed, fingerprint).await?;
        }
        let out = handle
            .revert(ActorRevertRequest {
                target,
                mode,
                context_revert_mode: ContextRevertMode::Truncate,
                expected_seq: Some(refreshed),
                operation_id: Some(harness_types::OperationId::new(&operation)),
            })
            .await
            .map_err(runtime_rpc_error)?;
        let result = json!({"epoch_id":out.epoch_id,"operation_id":out.operation_id,"file_report":out.file_report,"rejection":out.rejection});
        Ok((gate, result))
    }

    async fn compact_session(
        &self,
        handle: &SessionActorHandle,
        change: ContextChange,
        mut expected: u64,
        mut gate: Gate,
    ) -> Result<(Gate, Value)> {
        let (sid, operation) = (change.sid.clone(), change.operation.clone());
        let target_checkpoint_id = change.requested_checkpoint()?.map(|cp| cp.checkpoint_id.clone());
        let mode: harness_types::rpc::CompactMode = serde_json::from_value(change.params["mode"].clone())?;
        let request = ActorCompactRequest { mode, target_checkpoint_id, explicit_squash_requested: true };
        if mode == harness_types::rpc::CompactMode::RewindSquash {
            crate::blocking(move || change.check_squash_target()).await?;
            let cutoff = handle.compact_rewind_cutoff(request.clone(), expected).await.map_err(runtime_rpc_error)?;
            if let Some(cutoff) = cutoff {
                (gate, expected) = self.cancel_rewound_jobs(&sid, cutoff, None, expected, gate).await?;
            }
        }
        let out = handle.compact_checked(request, Some(expected)).await.map_err(runtime_rpc_error)?;
        let mut epoch_id = out.epoch_id;
        if let Some(harness_context::SquashOutcome::DegradeToHandoffOnly { warning }) = &out.squash_outcome {
            let (service, warned) = (self.clone(), sid.clone());
            let warning = json!({"code":"SQUASH_HANDOFF_ONLY","message":warning});
            let expected = crate::blocking(move || {
                let at = auth::now_ms();
                append_internal_event(&service.dispatcher, &warned, "provider.warning", None, warning, None, at)?;
                service.store.get_stream_last_seq(&warned)?.ok_or_else(Error::not_found)
            })
            .await?;
            let handoff = ActorCompactRequest {
                mode: harness_types::rpc::CompactMode::SkeletalHandoff,
                target_checkpoint_id: None,
                explicit_squash_requested: false,
            };
            // Return the epoch after the actual handoff.
            epoch_id = handle.compact_checked(handoff, Some(expected)).await.map_err(runtime_rpc_error)?.epoch_id;
        }
        let result = json!({"job_id":operation,"operation_id":operation,"epoch_id":epoch_id,"squash_outcome":out.squash_outcome});
        Ok((gate, result))
    }

    /// Save the answer, so that a repeated request gets the same one.
    async fn accept_context_change(&self, sid: &str, cmd: IdempotentCommand, mut result: Value) -> Result<Value> {
        let (service, sid) = (self.clone(), sid.to_owned());
        crate::blocking(move || {
            let seq = service.store.get_stream_last_seq(&sid)?.ok_or_else(Error::not_found)?;
            result["seq"] = json!(seq.to_string());
            let accepted = result.to_string();
            let save = move |tx: &rusqlite::Transaction<'_>, _: &Path| {
                let gseq: u64 = tx.query_row("SELECT COALESCE(MAX(gseq),0) FROM event", [], |r| r.get(0))?;
                insert_dedupe_in_tx!(tx, &cmd, gseq, &accepted)?;
                Ok(())
            };
            service.dispatcher.commit(move |store| store.write_with(save).map_err(Error::from))?;
            Ok(result)
        })
        .await
    }

    fn resolve_revert_target(
        &self,
        sid: &str,
        params: &Value,
        messages: &[Message],
        checkpoint: Option<&harness_runtime::rewind::CheckpointEntry>,
    ) -> Result<(RevertTarget, u64)> {
        if let Some(cp) = checkpoint {
            return Ok((RevertTarget::Checkpoint(cp.checkpoint_id.clone()), cp.through_seq));
        }
        // Default means undo the latest active user turn, not the latest post-turn checkpoint.
        let before = params.get("before_message_id").and_then(Value::as_str);
        let in_window = match before {
            Some(id) => messages.iter().find(|m| m.id.as_str() == id && m.role == Role::User),
            None => messages.iter().rev().find(|m| m.role == Role::User),
        }
        .map(|m| (m.id.as_str().to_owned(), m.seq));
        // The reconstructed window omits user turns of failed runs and turns before a window
        // change; the visible timeline (unsquashed message rows) is the authority for the target.
        let (message_id, message_seq) = match in_window {
            Some(found) => found,
            None => {
                let row: Option<(String, u64)> = self.store.read_with(|c| {
                    let (sql, id) = match before {
                        Some(id) => ("SELECT id, finalized_seq FROM message WHERE session_id=?1 AND id=?2 AND role='user' AND is_squashed=0", id),
                        None => ("SELECT id, finalized_seq FROM message WHERE session_id=?1 AND role='user' AND is_squashed=0 AND ?2='' ORDER BY finalized_seq DESC LIMIT 1", ""),
                    };
                    let mut q = c.prepare(sql)?;
                    let mut rows = q.query((sid, id))?;
                    Ok(rows.next()?.map(|r| Ok::<_, rusqlite::Error>((r.get::<_, String>(0)?, r.get::<_, u64>(1)?))).transpose()?)
                })?;
                match row {
                    Some(found) => found,
                    None if before.is_some() => return Err(Error::rpc(-32019, "REVERT_TARGET_NOT_ON_TIMELINE")),
                    None => return Err(Error::rpc(-32019, "NOTHING_TO_REVERT")),
                }
            }
        };
        let accepted: Option<u64> = self.store.read_with(|c| {
            let mut q = c.prepare("SELECT seq FROM event WHERE stream_id=?1 AND type='input.enqueued' AND json_extract(payload_json,'$.message_id')=?2 ORDER BY seq LIMIT 1")?;
            let mut rows = q.query((sid, message_id.as_str()))?;
            Ok(rows.next()?.map(|r| r.get(0)).transpose()?)
        })?;
        let cutoff = accepted.unwrap_or(message_seq).saturating_sub(1);
        Ok((RevertTarget::Seq(cutoff), cutoff))
    }

    async fn check_reviewed_revert(
        &self,
        plan: &harness_runtime::rewind::RevertRequest,
        expected: u64,
        fingerprint: &str,
    ) -> Result<()> {
        let store = self.store.clone();
        let mut plan = plan.clone();
        plan.expected_seq = Some(expected);
        let fingerprint = fingerprint.to_owned();
        crate::blocking(move || {
            let current = harness_runtime::rewind::preview_store_revert(&store, &plan).map_err(runtime_rpc_error)?;
            if fingerprint != current.fingerprint {
                return Err(Error::rpc(-32005, "REVERT_PREVIEW_STALE"));
            }
            // This opt-in path never accepts partial file scope or invisible rows.
            if current.conflict_count > 0 || current.path_count != current.paths.len() {
                return Err(Error::rpc(-32019, "REVERT_PREVIEW_BLOCKED"));
            }
            Ok(())
        })
        .await
    }

    /// 最新一次激活是纯上下文回退且之后没有发消息时，返回它的操作号与回退前序号
    /// The latest activation when it is an unsent context-only revert: its operation id and the preceding seq.
    fn undoable_revert(&self, sid: &str) -> Result<Option<(String, u64)>> {
        Ok(self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT a.operation_id, (SELECT MIN(seq) FROM event WHERE stream_id=?1 AND operation_id=a.operation_id)-1
                 FROM (SELECT seq,operation_id,payload_json FROM event WHERE stream_id=?1 AND type='context.activated' ORDER BY seq DESC LIMIT 1) a
                 WHERE json_extract(a.payload_json,'$.reason')='revert' AND a.operation_id IS NOT NULL AND a.operation_id NOT LIKE 'undo:%'
                   AND NOT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq>a.seq AND type IN ('input.enqueued','run.started'))
                   AND NOT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND operation_id=a.operation_id AND type='file.change')")?;
            let mut rows = q.query([sid])?;
            Ok(if let Some(r) = rows.next()? { Some((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)) } else { None })
        })?)
    }

    async fn cancel_rewound_jobs(
        &self,
        sid: &str,
        cutoff: u64,
        plan: Option<&harness_runtime::rewind::RevertRequest>,
        expected: u64,
        gate: Gate,
    ) -> Result<(Gate, u64)> {
        let stream = sid.to_owned();
        let (seq, runs) = persistence::read_off_worker(&self.store, move |c| {
            let seq = c.query_row("SELECT last_seq FROM stream WHERE id=?1", [&stream], |r| r.get::<_,u64>(0))?;
            let mut q = c.prepare("SELECT DISTINCT run_id FROM event WHERE stream_id=?1 AND seq>?2 AND type='run.started' AND run_id IS NOT NULL")?;
            let runs = q.query_map((&stream, cutoff), |r| r.get::<_,String>(0))?.collect::<std::result::Result<std::collections::HashSet<_>,_>>()?;
            Ok((seq, runs))
        })
        .await?;
        if seq != expected {
            return Err(Error::rpc(-32005, "REVISION_CONFLICT"));
        }
        drop(gate);
        // A shell started before the checkpoint can still overwrite a restored file.
        let rewinds_files = plan.is_some_and(|req| req.mode != harness_types::rpc::RevertMode::ContextOnly);
        self.registry.agy_mcp.cancel_background(sid, (!rewinds_files).then_some(&runs)).await;
        if let Some(plan) = plan {
            let (store, plan) = (self.store.clone(), plan.clone());
            crate::blocking(move || {
                harness_runtime::rewind::preflight_store_revert(&store, &plan).map(drop).map_err(runtime_rpc_error)
            })
            .await?;
        }
        // A child started before the target can still have writes after the file cutoff.
        match plan.map(|req| req.mode).unwrap_or(harness_types::rpc::RevertMode::ContextOnly) {
            harness_types::rpc::RevertMode::FilesOnly => {
                self.registry.cancel_writable_subagents(sid).await?;
            }
            harness_types::rpc::RevertMode::Both => {
                self.registry.cancel_subagents(Some(sid), None).await?;
            }
            harness_types::rpc::RevertMode::ContextOnly => {
                self.registry.cancel_subagents(Some(sid), Some(cutoff)).await?;
            }
        }
        let gate = self.session_gate(sid).lock_owned().await;
        let stream = sid.to_owned();
        let (seq, changed) = persistence::read_off_worker(&self.store, move |c| {
            let seq = c.query_row("SELECT last_seq FROM stream WHERE id=?1",[&stream],|r| r.get(0))?;
            // Only tool settlement telemetry may advance the stream while admission is sealed.
            let changed = c.query_row("SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq>?2 AND type NOT IN ('job.changed','subagent.completed','subagent.failed','tool.state','permission.requested','permission.resolved','file.change','file.change.aborted','preflight.checked'))", (&stream,expected), |r| r.get::<_,bool>(0))?;
            Ok((seq, changed))
        })
        .await?;
        if changed {
            return Err(Error::rpc(-32005, "REVISION_CONFLICT"));
        }
        Ok((gate, seq))
    }

    pub(super) fn validate_native_target(&self, sid: &str, provider: &ProviderId, anchor: Option<&str>) -> Result<()> {
        let entry = self.registry.get_provider(provider.as_str()).ok_or_else(Error::not_found)?;
        if entry.kind.starts_with("claude") {
            let bridge = self.registry.claude_bridge().ok_or_else(Error::internal)?;
            if bridge.capabilities().rewind_available {
                let anchor = anchor.ok_or_else(|| Error::rpc(-32019, "UNSAFE_REWIND_ANCHOR"))?;
                validate_claude_checkpoint_anchor(&self.store, &bridge, &entry.kind, sid, anchor)
                    .map_err(|_| Error::rpc(-32019, "UNSAFE_REWIND_ANCHOR"))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "checkpoints_tests.rs"]
mod tests;
