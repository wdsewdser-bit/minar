//! The continuation after a turn that ended with a high context: one more turn in a fresh window, without the user.

use super::*;

pub(crate) const AUTO_WAKE_KIND: &str = "context.auto_handoff";
pub(crate) const AUTO_WAKE_DELAY: std::time::Duration = std::time::Duration::from_secs(5);
/// The input of a turn that nobody typed.
pub(crate) const AUTO_WAKE_PROMPT: &str = "The window was switched. Read the ledger and do only the next_step of its latest entry in progress; without a next_step, stop and report. Do not repeat finished work and do not start other tasks.";
// An unattended chain must have a finite budget even if a model keeps inventing next steps.
pub(super) const AUTO_WAKE_MAX_DEPTH: u8 = 3;
pub(super) const AUTO_WAKE_SUMMARY: &str = "自动换窗：读账本，继续下一步";
/// Check again when queuing, accepting, and opening the candidate. The optional
/// run ID excludes only the wake's own run.started event. Only the bridge of the SDK keeps
/// its window in `meta`; the last parameter says that the actor opens the next one.
pub(crate) const AUTO_WAKE_VALID: &str = "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state IN ('idle','running'))
             AND NOT EXISTS(SELECT 1 FROM meta WHERE key='job_wake_paused:'||?1)
             AND (?7 OR EXISTS(SELECT 1 FROM meta WHERE key='claude_window:'||?1 AND json_extract(value_json,'$.native')=?2))
             AND NOT EXISTS(SELECT 1 FROM job WHERE session_id=?1 AND state IN ('queued','running')
                 AND json_type(spec_json,'$.bridge_background') IS NOT 'true')
             AND NOT EXISTS(SELECT 1 FROM event p WHERE p.stream_id=?1 AND p.type='permission.requested'
                 AND NOT EXISTS(SELECT 1 FROM event r WHERE r.stream_id=?1 AND r.seq>p.seq AND r.type='permission.resolved'
                    AND json_extract(r.payload_json,'$.permission_id')=json_extract(p.payload_json,'$.permission_id')))
             AND NOT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq>?3 AND type='input.enqueued'
                    AND COALESCE(json_extract(payload_json,'$.role'),'user')='user')
             AND NOT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq>?4 AND
                    (type='context.activated' OR (type='run.started' AND run_id IS NOT ?5)))
             AND NOT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND type='context.bridge_handoff'
                    AND ((run_id=?6 AND seq>?4) OR json_extract(payload_json,'$.old_native_session')=?2))
             AND NOT EXISTS(SELECT 1 FROM quota_wait WHERE session_id=?1)";

/// Durable binding between the finished user turn and the single fresh-window wake.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct AutoHandoff {
    pub(super) native: String,
    #[serde(default)]
    pub(super) depth: u8,
    pub(super) origin_run: String,
    pub(super) input_seq: u64,
    pub(super) finished_seq: u64,
    pub(crate) provider_id: String,
    pub(crate) model_id: String,
    /// The actor opens the window before the turn begins. Otherwise the bridge of the SDK does, in the conversation of
    /// this model.
    #[serde(default)]
    pub(crate) by_actor: bool,
}

impl AutoHandoff {
    /// The continuation that a notification carries.
    pub(crate) fn of(payload: &Value) -> Option<Self> {
        Self::deserialize(payload).ok()
    }

    pub(super) fn id(&self, sid: &str) -> String {
        let key = format!("{sid}\0{}", self.native);
        format!("context-wake-{}", blake3::hash(key.as_bytes()).to_hex())
    }

    pub(crate) fn guard_params<'a>(
        &'a self,
        sid: &'a str,
        wake_run: Option<&'a str>,
    ) -> (&'a str, &'a str, u64, u64, Option<&'a str>, &'a str, bool) {
        (sid, &self.native, self.input_seq, self.finished_seq, wake_run, &self.origin_run, self.by_actor)
    }

    pub(crate) fn enqueue(&self, store: &Store, sid: &str) -> Result<bool, String> {
        let wake = self.clone();
        let sid = sid.to_owned();
        let mut payload = serde_json::to_value(&wake).map_err(|e| e.to_string())?;
        payload["summary"] = json!(AUTO_WAKE_SUMMARY);
        store
            .write_with(move |tx, _| {
                if !tx.query_row(AUTO_WAKE_VALID, wake.guard_params(&sid, None), |row| row.get::<_, bool>(0))? {
                    return Ok(false);
                }
                harness_store::enqueue_job_notification_in_tx(
                    tx,
                    &wake.id(&sid),
                    &sid,
                    AUTO_WAKE_KIND,
                    &payload.to_string(),
                    auth::now_ms(),
                )
            })
            .map_err(|e| e.to_string())
    }
}

// Require a recognizable, declarative close. A switch handoff statement is not a
// request for a decision, but a question or confirmation request anywhere in the
// close takes precedence. Ambiguous (including empty) responses stay idle.
pub(super) fn automatic_handoff_blocked(text: &str) -> bool {
    let text = text.trim().to_lowercase();
    text.is_empty()
        || text.contains(['?', '？'])
        || [
            "要不要",
            "是否",
            "能否",
            "可否",
            "能不能",
            "该不该",
            "请确认",
            "请回复",
            "请回答",
            "请告诉",
            "请指示",
            "请批准",
            "请选择",
            "你选",
            "您选",
            "你决定",
            "您决定",
            "等你",
            "等您",
            "等用户",
            "等待",
            "等候",
            "待确认",
            "告诉我",
            "让我知道",
            "回复我",
            "你更倾向",
            "你的偏好",
            "哪一个",
            "哪个方案",
            "选哪",
            "confirm",
            "let me know",
            "tell me",
            "your choice",
            "you decide",
            "up to you",
            "you can decide",
            "please choose",
            "please pick",
            "please select",
            "please reply",
            "please respond",
            "please approve",
            "please indicate",
            "reply with",
            "respond with",
            "do you prefer",
            "choose between",
            "waiting",
            "await",
            "should i",
            "shall i",
            "would you",
            "do you want",
            "which option",
            "when you reply",
            "need your",
            "once you",
            "if you want",
            "if you'd like",
            "your call",
            "decide which",
            "which would",
            "任务已完成",
            "任务做完",
            "全部完成",
            "已全部做完",
            "尚未确定",
            "待定",
            "未定",
            "不清楚",
            "不确定",
            "可能需要",
            "询问用户",
            "征求意见",
            "task is complete",
            "all done",
            "nothing remains",
            "unknown",
            "unclear",
            "not sure",
            "to be decided",
            "haven't decided",
            "maybe",
            "ask the user",
            "暂停",
            "请决定",
            "需要批准",
            "无法继续",
            "不要继续",
            "已结束",
            "do not continue",
            "cannot continue",
            "on hold",
            "blocked",
            "need approval",
            "stop here",
        ]
        .iter()
        .any(|phrase| text.contains(phrase))
        || text.split(['。', '！', '!', '\n']).flat_map(|line| line.split(". ")).any(|sentence| {
            let sentence = sentence.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '-' | '*' | '>'));
            [
                "what ",
                "which ",
                "how ",
                "when ",
                "why ",
                "can you ",
                "could you ",
                "will you ",
                "are you ",
                "is it ",
                "do we ",
                "may i ",
            ]
            .iter()
            .any(|prefix| sentence.starts_with(prefix))
        })
}

/// 明确要求接续之后，只有收尾真的在问用户、或者说要停下，才取消；进度里的“是否”“blocked”不算。
/// After an explicit request to continue, only a close that asks the user something, or says the work stops,
/// cancels it. The close is the last paragraph and a list after it; code is not addressed to the user.
pub(super) fn close_waits_for_user(text: &str) -> bool {
    let text = text.to_lowercase();
    let prose = text.split("```").step_by(2).flat_map(|part| part.split('`').step_by(2)).collect::<Vec<_>>().join(" ");
    let mut close = String::new();
    let mut paragraph = false;
    for line in prose.lines().rev().map(str::trim) {
        if line.is_empty() && paragraph {
            break;
        }
        let item = line.starts_with(['-', '|', '>'])
            || line.starts_with("* ")
            || line.trim_start_matches(|c: char| c.is_ascii_digit()).starts_with(['.', ')', '、']);
        paragraph |= !line.is_empty() && !item;
        close.push_str(line);
        close.push('\n');
    }
    if close.trim().is_empty() || close.contains('？') {
        return true;
    }
    // A "?" that runs into a word is a URL query or code, not the end of a question.
    close
        .split('?')
        .skip(1)
        .any(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '=')))
        || close.split(['。', '！', '!', '，', '*', '\n']).any(|part| part.trim_end().ends_with('吗'))
        || [
            "请确认",
            "请回复",
            "请回答",
            "请告诉",
            "请指示",
            "请批准",
            "请选择",
            "请决定",
            "等你",
            "等您",
            "等用户",
            "等待你",
            "等待您",
            "等待用户",
            "让我知道",
            "回复我",
            "你决定",
            "您决定",
            "需要你",
            "需要您",
            "无法继续",
            "不要继续",
            "please",
            "let me know",
            "your choice",
            "you decide",
            "up to you",
            "should i",
            "shall i",
            "do you want",
            "waiting for you",
            "waiting for approval",
            "awaiting",
            "need your",
            "need approval",
            "your call",
            "do not continue",
            "cannot continue",
        ]
        .iter()
        .any(|phrase| close.contains(phrase))
}

pub(super) fn allows_automatic_handoff(text: &str) -> bool {
    if automatic_handoff_blocked(text) {
        return false;
    }
    let text = text.trim().to_lowercase();
    let last = text
        .trim_end_matches(['.', '。', '！', '!', '\n', ' '])
        .rsplit(['。', '！', '!', '，', '\n'])
        .next()
        .unwrap_or_default();
    let last = last.rsplit(". ").next().unwrap_or_default().trim();
    [
        "可以在这里换窗",
        "现在可以换窗",
        "可以换窗",
        "请换窗",
        "请切换到新窗口",
        "you can switch windows here",
        "we can switch windows here",
        "ready to switch windows",
        "you can switch to a new context window",
        "已更新台账",
        "已记录台账",
        "the ledger is updated",
        "i updated the ledger",
    ]
    .contains(&last)
        || ["下一步：", "下一步:", "下一步是", "接下来我会", "next step:", "the next step is ", "next, i will "]
            .iter()
            .any(|prefix| last.strip_prefix(prefix).is_some_and(|rest| !rest.trim().is_empty()))
}

impl WindowTurn {
    /// 模型明确要求接续却没有开始时的原因 / Why a continuation the model explicitly asked for did not start.
    pub(crate) async fn skipped_continuation(&self, final_text: &str) -> Option<&'static str> {
        if !self.state.lock().await.continue_after_turn {
            return None;
        }
        Some(if close_waits_for_user(final_text) {
            "没有自动继续：这条回答的结尾在等你答复 / Not continued automatically: the reply ends by waiting for you"
        } else {
            "没有自动继续：还不满足换新窗口的条件，发“继续”可以接着做 / Not continued automatically: a fresh window could not be opened; say \"continue\" to go on"
        })
    }

    /// Whether the actor opened this window for the continuation that this turn is. The first window of a run is named like
    /// the run.
    pub(super) fn opened_for_continuation(&self, native: &str) -> bool {
        native == self.run && self.after_turn.as_ref().is_some_and(|wake| wake.by_actor)
    }

    pub(crate) async fn plan_auto_handoff(
        &self,
        run: &str,
        input_id: &str,
        status: harness_types::events::RunStatus,
        final_text: &str,
    ) -> Result<Option<AutoHandoff>, String> {
        if self.run != run
            || status != harness_types::events::RunStatus::Succeeded
            || self.after_turn.as_ref().is_some_and(|w| w.depth >= AUTO_WAKE_MAX_DEPTH)
        {
            return Ok(None);
        }
        let Some((provider, model)) = &self.route else { return Ok(None) };
        let by_actor = self.kind() == WindowKind::ApiInTurn;
        let mut state = self.state.lock().await;
        if by_actor {
            self.refresh_api(&mut state.window);
        }
        let state = &*state;
        let window = &state.window;
        // Legacy declarative closes may start one wake only. Further wakes
        // require an explicit, current ledger request; a question always wins.
        let allow_close = if state.continue_after_turn {
            !close_waits_for_user(final_text)
        } else {
            self.after_turn.is_none() && allows_automatic_handoff(final_text)
        };
        if !allow_close
            || state.degraded
            || (!by_actor && !(state.observed && state.terminal_normal))
            || state.model_requested
            || state.pending.is_some()
            || state.batch_ledger_failed
            || self.level(window.tokens) == 0
            || self.voluntary(window, false)?.is_some()
        {
            return Ok(None);
        }
        let wake = self.store.read_with(|db| {
            let (finished_seq, input_seq): (Option<u64>, Option<u64>) = db.query_row(
                "SELECT (SELECT MAX(seq) FROM event WHERE stream_id=?1 AND run_id=?2 AND type='run.finished'
                    AND json_extract(payload_json,'$.status')='succeeded' AND json_extract(payload_json,'$.reason')='succeeded'),
                    (SELECT MAX(seq) FROM event WHERE stream_id=?1 AND type='input.enqueued'
                    AND json_extract(payload_json,'$.input_id')=?3)",
                (&self.session, run, input_id), |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let (Some(mut finished_seq), Some(input_seq)) = (finished_seq, input_seq) else { return Ok(None) };
            if by_actor {
                // The actor leaves a full window at the end of the turn. After a turn that nobody typed it does so when
                // that end is stored already.
                finished_seq = db.query_row(
                    "SELECT COALESCE(MAX(seq),?2) FROM event WHERE stream_id=?1 AND seq>?2 AND type='context.activated'
                        AND json_extract(payload_json,'$.reason')='skeletal_handoff'",
                    (&self.session, finished_seq), |row| row.get(0),
                )?;
            }
            let ledger: Option<String> = db.query_row(
                "SELECT (SELECT CASE WHEN json_extract(e.payload_json,'$.native')=?3 AND n.status='active' THEN n.content END
                    FROM event e LEFT JOIN ledger_note n ON n.id=json_extract(e.payload_json,'$.note_id') AND n.session_id=e.stream_id
                    WHERE e.stream_id=?1 AND e.run_id=?2 AND e.type='context.bridge_ledger' ORDER BY e.seq DESC LIMIT 1)",
                (&self.session, run, &window.native), |row| row.get(0),
            )?;
            let Some(entry) = ledger.as_deref().and_then(|value| serde_json::from_str::<Entry>(value).ok())
                .filter(|entry| entry.status == "in_progress" && !entry.next_step.trim().is_empty())
            else { return Ok(None) };
            let mut depth = 1;
            if let Some(previous) = &self.after_turn {
                // Re-arming cannot bootstrap from the prompt or a rewritten
                // ledger alone. Require a real switch and successful work before
                // the new checkpoint, for the same task and a different step.
                let prior: Option<String> = db.query_row(
                    "SELECT (SELECT n.content FROM event e JOIN ledger_note n
                       ON n.session_id=e.stream_id AND n.id=json_extract(e.payload_json,'$.note_id')
                       WHERE e.stream_id=?1 AND e.run_id=?2 AND e.type='context.bridge_ledger'
                       ORDER BY e.seq DESC LIMIT 1)",
                    (&self.session, &previous.origin_run), |row| row.get(0),
                )?;
                let changed = prior.as_deref().and_then(|s| serde_json::from_str::<Entry>(s).ok())
                    .is_some_and(|old| old.task_id == entry.task_id && old.next_step.trim() != entry.next_step.trim());
                if !changed || previous.native == window.native { return Ok(None); }
                let advanced: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM event a WHERE a.stream_id=?1 AND a.run_id=?2
                     AND a.type='context.bridge_action' AND json_extract(a.payload_json,'$.is_error')=0
                     AND a.seq>COALESCE((SELECT MAX(seq) FROM event WHERE stream_id=?1 AND run_id=?2
                           AND type IN ('context.bridge_handoff',?4) AND json_extract(payload_json,'$.new_native_session')=?3),?5)
                     AND a.seq<(SELECT MAX(seq) FROM event WHERE stream_id=?1 AND run_id=?2
                           AND type='context.bridge_ledger'))",
                    (&self.session, run, &window.native, API_WINDOW, self.opened_for_continuation(&window.native).then_some(0)),
                    |row| row.get(0),
                )?;
                if !advanced { return Ok(None); }
                depth = previous.depth.max(1) + 1;
            }
            let wake = AutoHandoff { native: window.native.clone(), origin_run: run.into(), input_seq, finished_seq,
                provider_id: provider.clone(), model_id: model.clone(), depth, by_actor };
            let attempted: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM job_notification WHERE id=?1)",
                [wake.id(&self.session)], |row| row.get(0))?;
            let valid = db.query_row(AUTO_WAKE_VALID, wake.guard_params(&self.session, None), |row| row.get::<_, bool>(0))?;
            Ok((!attempted && valid).then_some(wake))
        }).map_err(|e| e.to_string())?;
        if wake.is_some() {
            self.event(
                "context.bridge_auto_handoff_planned",
                json!({"source":self.source(), "native":window.native,
                "cancel_window_ms":AUTO_WAKE_DELAY.as_millis() as u64,
                "message":"将自动换窗；5 秒内发送消息可取消。"}),
            )?;
        }
        Ok(wake)
    }
}
