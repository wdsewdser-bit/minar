//! The low tier as the judge: a small model reads the request and the file list, and answers in JSON.

use super::*;
use harness_types::ChannelKind;

/// A session that only answers this one question. It never touches the main conversation.
struct JudgeSession {
    registry: Arc<ProviderRegistry>,
    id: String,
    cancel: CancellationToken,
}

impl Drop for JudgeSession {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(bridge) = self.registry.claude_bridge() {
            bridge.close_session(&self.id);
        }
        if let Some(bridge) = self.registry.agy_bridge() {
            bridge.close_session(&self.id);
        }
    }
}

impl ProviderPrefetchModel {
    pub(in crate::runtime_bridge) async fn decide_low(&self, prompt: PrefetchPrompt) -> Decided {
        let started = std::time::Instant::now();
        if let Some(reason) = prefetch_skip_reason(&prompt) {
            return Ok(PrefetchDecision::Skipped { reason: reason.into() });
        }
        let provider = prompt.target.provider_id.clone();
        let entry = self
            .registry
            .get_provider(provider.as_str())
            .ok_or_else(|| format!("low provider {provider} is not registered"))?;
        let session = JudgeSession {
            registry: Arc::clone(&self.registry),
            id: format!("{}-prefetch-{}", self.session_id, auth::random_secret().expect("classifier session entropy")),
            cancel: CancellationToken::new(),
        };
        let mut stream = self.ask_low(entry, &session, &prompt).await?;
        let answering = std::time::Instant::now();
        let mut answer = String::new();
        while let Some(event) = stream.next().await {
            if let ModelEvent::TextDelta { text } = event.map_err(|e| e.to_string())? {
                answer.push_str(&text);
            }
        }
        {
            let mut t = self.timings();
            t.low_stream_ms = answering.elapsed().as_millis() as u64;
            t.low_locate_ms = started.elapsed().as_millis() as u64;
        }
        read_answer(&answer).ok_or_else(|| "classifier returned invalid or empty decision JSON".into())
    }

    /// Asks over HTTP where the provider has an adapter, otherwise through its command line bridge.
    async fn ask_low(
        &self,
        entry: ProviderEntry,
        session: &JudgeSession,
        prompt: &PrefetchPrompt,
    ) -> std::result::Result<ModelStream, String> {
        let question = question(prompt);
        let channel = self.registry.channel_of(&entry.kind, Some(&self.session_id));
        let gateway =
            (channel == ChannelKind::AgyGateway).then(|| self.registry.agy_gateway() as Arc<dyn RequestProvider>);
        if let Some(provider) = gateway.or(entry.provider) {
            let preparing = std::time::Instant::now();
            let wire = provider.prepare(request(&session.id, prompt, question)).map_err(|e| e.to_string())?;
            let low_prepare_ms = preparing.elapsed().as_millis() as u64;
            let starting = std::time::Instant::now();
            let stream = provider.start(wire, session.cancel.clone()).await.map_err(|e| e.to_string())?;
            let mut t = self.timings();
            t.low_prepare_ms = low_prepare_ms;
            t.low_start_ms = starting.elapsed().as_millis() as u64;
            return Ok(stream);
        }
        let system =
            vec!["Readonly prefetch classifier. Never call tools. Return only the requested JSON, no Markdown.".into()];
        let (id, model) = (session.id.as_str(), &prompt.target.model_id);
        let cwd = self.workspace_root.to_string_lossy().into_owned();
        let cancel = session.cancel.clone();
        let events = if channel.is_claude() {
            let bridge = self.registry.claude_bridge().ok_or("Claude bridge unavailable")?;
            bridge.run_turn(id, id, model, cwd, system, question, None, ThinkingLevel::Off, cancel).await
        } else if channel.is_agy() {
            let bridge = self.registry.agy_bridge().ok_or("AGY bridge unavailable")?;
            let model = harness_providers::catalog::agy_model(model, ThinkingLevel::Off);
            bridge.run_turn(id, id, model, cwd, system, question, None, cancel).await
        } else {
            return Err(format!("low provider kind {} has no classifier transport", entry.kind));
        };
        Ok(Box::pin(events.map_err(|e| e.to_string())?.filter_map(|event| {
            std::future::ready(match event {
                Ok(BackendEvent::Model(event)) => Some(Ok(event)),
                Err(error) => Some(Err(error)),
                _ => None,
            })
        })))
    }
}

fn question(prompt: &PrefetchPrompt) -> String {
    let files = prompt
        .hot_files
        .iter()
        .map(|f| format!("- {} (sha/b3={})", f.path, &f.current_blob_hash[..8.min(f.current_blob_hash.len())]))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Hot files:\n{files}\nLedger:\n{}\nUser query: {}\nReply JSON {{\"action\":\"pass\"}} or {{\"action\":\"prefetch\",\"slices\":[{{\"path\":\"...\",\"start_line\":1,\"end_line\":20,\"reason\":\"...\"}}]}}",
        prompt.ledger_and_notes, prompt.user_text
    )
}

fn request(session_id: &str, prompt: &PrefetchPrompt, question: String) -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new(session_id),
        run_id: RunId::new("prefetch"),
        step_id: StepId::new("prefetch"),
        provider_id: prompt.target.provider_id.clone(),
        model_id: prompt.target.model_id.clone(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Off,
        quota_bucket_id: QuotaBucketId::new("prefetch"),
        system_layers: vec!["prefetch-classifier".to_owned()],
        messages: vec![Message {
            id: harness_types::ids::MessageId::new("prefetch-u1"),
            seq: 0,
            role: Role::User,
            blocks: vec![Block::Text { text: question }],
            extracted_notes: Vec::new(),
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::User { device_id: DeviceId::new("prefetch") },
            is_pinned: false,
            complete: true,
            native_items: Vec::new(),
        }],
        tools_schema: json!([]),
        max_output_tokens: 256,
    }
}

fn read_answer(text: &str) -> Option<PrefetchDecision> {
    let answer: Value = serde_json::from_str(text.trim()).ok()?;
    match answer["action"].as_str()? {
        "pass" => Some(PrefetchDecision::Pass),
        "prefetch" => {
            let slices: Vec<SliceCoordinate> =
                answer["slices"].as_array()?.iter().filter_map(|s| serde_json::from_value(s.clone()).ok()).collect();
            (!slices.is_empty()).then_some(PrefetchDecision::Prefetch { slices })
        }
        _ => None,
    }
}
