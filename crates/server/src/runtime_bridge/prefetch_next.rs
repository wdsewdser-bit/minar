//! Opt-in progress/cancellation owned by a prefetch invocation, never by the main run.
use super::*;
pub(super) struct Progress {
    registry: Arc<ProviderRegistry>,
    sid: String,
    id: String,
    phase: &'static str,
    start: std::time::Instant,
    done: bool,
    pub cancel: CancellationToken,
}
impl Progress {
    pub fn new(model: &ProviderPrefetchModel) -> Self {
        let input = model.timings.lock().expect("timings").input_id.clone();
        let p = Self {
            registry: model.registry.clone(),
            sid: model.session_id.clone(),
            id: format!(
                "prefetch-{}",
                if input.is_empty() {
                    auth::random_secret().unwrap_or_default()
                } else {
                    input
                }
            ),
            phase: "local",
            start: std::time::Instant::now(),
            done: false,
            cancel: CancellationToken::new(),
        };
        p.emit("running", "locating");
        p
    }
    fn emit(&self, state: &str, reason: &str) {
        append_observed_event(
            &self.registry.dispatcher,
            &self.sid,
            "prefetch.progress",
            None,
            json!({"input_id":self.id.strip_prefix("prefetch-").unwrap_or(&self.id),"call_id":self.id,"phase":self.phase,"state":state,"reason":reason,"duration_ms":self.start.elapsed().as_millis() as u64,"skippable":self.phase=="agent" && state=="running","started_at_ms":auth::now_ms()-self.start.elapsed().as_millis() as i64}),
            None,
            auth::now_ms(),
        );
    }
    pub fn agent(&mut self) {
        self.phase = "agent";
        self.registry
            .prefetch_controls
            .lock()
            .expect("prefetch controls")
            .insert(self.id.clone(), (self.sid.clone(), self.cancel.clone()));
        self.emit("running", "investigating");
    }
    pub fn finish(&mut self, state: &str, reason: &str) {
        if self.done {
            return;
        }
        self.done = true;
        self.registry
            .prefetch_controls
            .lock()
            .expect("prefetch controls")
            .remove(&self.id);
        self.emit(state, reason);
    }
}
impl Drop for Progress {
    fn drop(&mut self) {
        if !self.done {
            self.cancel.cancel();
            self.finish("completed", "fallback");
        }
    }
}
impl RuntimeService {
    pub fn prefetch_skip(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Send)?;
        let cmd = parse_idempotent_command(device, "prefetch.skip", &params)?;
        if let Some(prev) = lookup_dedupe(&self.store, &cmd)? {
            return Ok(prev);
        }
        let sid = params["session_id"].as_str().ok_or_else(Error::invalid)?;
        let call = params["call_id"].as_str().ok_or_else(Error::invalid)?;
        // Exact invocation key prevents stale tabs cancelling a later turn; no main cancellation token here.
        let token = self
            .registry
            .prefetch_controls
            .lock()
            .expect("prefetch controls")
            .get(call)
            .filter(|(s, _)| s == sid)
            .map(|(_, c)| c.clone());
        let response = json!({"skipped":token.is_some()});
        let acceptance = response.clone();
        let encoded = serde_json::to_string(&response)?;
        let saved=self.store.write_with(move |tx, _| {
            if let Some(previous)=query_dedupe_in_tx!(tx,&cmd)? {return Ok(previous)}
            let gseq: u64 = tx.query_row(
                "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='event'),0)",
                [],
                |r| r.get(0),
            )?;
            insert_dedupe_in_tx!(tx, &cmd, gseq, &encoded)?;
            Ok(acceptance)
        })?;
        if saved["skipped"]==true { if let Some(token) = token {token.cancel();} }
        Ok(saved)
    }
}
