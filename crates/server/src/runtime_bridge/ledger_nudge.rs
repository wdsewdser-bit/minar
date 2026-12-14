//! Automatic ledger hints. Use the source event order (also used by the panel),
//! not pin times or wall-clock ties, to decide which update is authoritative.
use harness_store::{Store, StoreError};
use serde_json::Value;
use std::collections::BTreeMap;

const INTERVAL: usize = 5;

struct Task {
    id: String,
    title: String,
    blocked: bool,
    reason: String,
    seq: i64,
    at_ms: i64,
    turns: usize,
    replied: bool,
}

fn short(text: &str, limit: usize) -> String {
    let mut chars = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = chars.char_indices().nth(limit) {
        chars.truncate(end);
        chars.push('…');
    }
    chars.replace('<', "＜").replace('>', "＞")
}

impl Task {
    fn label(&self) -> String {
        let status = if self.blocked {
            "blocked"
        } else {
            "in_progress"
        };
        format!("{} [{}] {}", short(&self.id, 100), status, self.title)
    }
}

fn open_tasks(store: &Store, sid: &str) -> Result<Vec<Task>, StoreError> {
    store.read_with(|db| {
        // Rank before filtering status: a later done/revoked row closes the task.
        let mut stmt = db.prepare(
            "WITH ranked AS (
               SELECT n.id, e.seq, e.at_ms,
                 ROW_NUMBER() OVER (PARTITION BY n.task_key ORDER BY e.seq DESC) AS revision
               FROM ledger_note n JOIN event e ON e.event_id=n.source_event_id
               WHERE n.session_id=?1 AND n.task_key IS NOT NULL AND trim(n.task_key)<>''
             )
             SELECT n.task_key, n.status, n.content, r.seq, r.at_ms
             FROM ranked r JOIN ledger_note n ON n.id=r.id
             WHERE r.revision=1 AND n.status IN ('active','blocked') ORDER BY r.seq",
        )?;
        let mut tasks = stmt
            .query_map([sid], |row| {
                let content: String = row.get(2)?;
                let entry = serde_json::from_str::<Value>(&content).unwrap_or_default();
                let text = entry["text"].as_str().unwrap_or(&content);
                Ok(Task {
                    id: row.get(0)?,
                    blocked: row.get::<_, String>(1)? == "blocked",
                    title: short(entry["title"].as_str().unwrap_or(text), 60),
                    reason: short(text, 80),
                    seq: row.get(3)?,
                    at_ms: row.get(4)?,
                    turns: 0,
                    replied: false,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let Some(first) = tasks.first() else {
            return Ok(tasks);
        };
        // Count starts, not queued/withdrawn input, tool steps, or jinp_ job wakes.
        // The current user turn has not started at preparation time.
        let mut starts = db.prepare(
            "SELECT seq FROM event WHERE stream_id=?1 AND type='run.started' AND seq>?2
             AND json_extract(payload_json,'$.input_ids[0]') GLOB 'inp_*' ORDER BY seq",
        )?;
        let seqs = starts
            .query_map((sid, first.seq), |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        // A queued user reply can join an API step without starting another turn.
        // Only a confirmed delivery consumes this one-shot follow-up.
        let delivered: i64 = db.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM event WHERE stream_id=?1 AND type='input.delivered'
             AND seq>?2 AND json_extract(payload_json,'$.input_id') GLOB 'inp_*'",
            (sid, first.seq),
            |row| row.get(0),
        )?;
        for task in &mut tasks {
            task.replied = delivered > task.seq || seqs.last().is_some_and(|seq| *seq > task.seq);
            task.turns = seqs.len() - seqs.partition_point(|seq| *seq <= task.seq);
        }
        Ok(tasks)
    })
}

fn elapsed(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    match seconds {
        0..60 => format!("{seconds} 秒"),
        60..3600 => format!("{} 分钟", seconds / 60),
        3600..86400 => format!("{} 小时", seconds / 3600),
        _ => format!("{} 天", seconds / 86400),
    }
}

pub(crate) fn receipt(
    store: &Store,
    sid: &str,
    current: &str,
    now: i64,
) -> Result<Option<String>, StoreError> {
    let mut lines: Vec<_> = open_tasks(store, sid)?
        .into_iter()
        .filter(|task| task.id != current)
        .take(8)
        .map(|task| {
            format!(
                "{} · {} 轮 / {}前",
                task.label(),
                task.turns,
                elapsed(now.saturating_sub(task.at_ms))
            )
        })
        .collect();
    if lines.is_empty() {
        return Ok(None);
    }
    lines.insert(0, "其他未结束任务（最久未更新的在前）：".into());
    lines.push("已完成或已过时的请标 done/superseded。".into());
    Ok(Some(lines.join("\n")))
}

// The actor serializes preparation within a session. Each new note has a new
// source seq, resetting both reminders without touching ledger history.
pub(super) fn reminder(
    store: &Store,
    sid: &str,
    new_turn: bool,
) -> Result<Option<String>, StoreError> {
    let tasks = open_tasks(store, sid)?;
    let mut lines: Vec<_> = tasks
        .iter()
        .filter(|t| t.blocked && !t.replied)
        .map(|t| {
            format!(
                "受阻任务 {}（{}）——用户已回复，判断能否继续或结束。",
                short(&t.id, 100),
                t.reason
            )
        })
        .collect();
    if new_turn && tasks.iter().any(|t| t.turns >= INTERVAL) {
        let key = format!("ledger_nudge:{sid}");
        let mut last: BTreeMap<i64, usize> = store.read_with(|db| {
            let raw: String = db.query_row(
                "SELECT COALESCE((SELECT value_json FROM meta WHERE key=?1),'{}')",
                [&key],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&raw)?)
        })?;
        let mut stale = Vec::new();
        for task in tasks.iter().filter(|t| t.turns >= INTERVAL) {
            let previous = last.get(&task.seq).copied().unwrap_or(0);
            if task.turns.saturating_sub(previous) >= INTERVAL {
                stale.push(task.label());
                last.insert(task.seq, task.turns);
            }
        }
        if !stale.is_empty() {
            last.retain(|seq, _| tasks.binary_search_by_key(seq, |t| t.seq).is_ok());
            let raw = serde_json::to_string(&last)?;
            store.write_with(move |tx, _| {
                tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json", (key, raw))?;
                Ok(())
            })?;
            lines.push("以下账本任务久未更新，请确认状态：".into());
            lines.extend(stale);
        }
    }
    Ok((!lines.is_empty()).then(|| lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::super::{
        append_internal_event,
        w11_review_tests::{command, Fixture},
        Block, CallId, ModelEvent, SessionId,
    };
    use super::*;
    use harness_context::LedgerNoteEntry;
    use serde_json::json;

    fn update(f: &Fixture, sid: &str, task: &str, status: &str) {
        let row = LedgerNoteEntry {
            id: format!("bridge-ledger-{}-{}", sid, f.seq(sid)),
            kind: "progress".into(),
            task_key: Some(task.into()),
            status: Some(status.into()),
            content: json!({"task_id":task,"title":format!("标题 {task}"),"text":"缺少\n输入参数"})
                .to_string(),
            evidence_seq: None,
            is_pinned: false,
        };
        harness_runtime::rewind::execute_store_record_note(
            &f.service.store,
            &SessionId::new(sid),
            &row,
        )
        .unwrap();
    }

    fn start(f: &Fixture, sid: &str, prefix: &str) {
        let seq = f.seq(sid);
        append_internal_event(
            &f.service.dispatcher,
            sid,
            "run.started",
            Some(&format!("r{seq}")),
            json!({"input_ids":[format!("{prefix}_{seq}")]}),
            None,
            crate::auth::now_ms(),
        )
        .unwrap();
        append_internal_event(
            &f.service.dispatcher, sid, "run.finished", Some(&format!("r{seq}")),
            json!({"run_id":format!("r{seq}"),"status":"succeeded","reason":"succeeded","pending_input_ids":[]}),
            None, crate::auth::now_ms(),
        ).unwrap();
    }

    #[harness_fixture_test::test]
    async fn receipt_latest_other_open_tasks_oldest_first_capped() {
        let f = Fixture::new();
        let sid = f.create();
        update(&f, &sid, "current", "active");
        assert!(receipt(&f.service.store, &sid, "current", 0)
            .unwrap()
            .is_none());
        for status in ["done", "revoked"] {
            update(&f, &sid, status, "blocked");
            update(&f, &sid, status, status);
        }
        update(&f, &sid, "refreshed", "active");
        update(&f, &sid, "oldest", "blocked");
        start(&f, &sid, "inp");
        start(&f, &sid, "jinp");
        for i in 1..=8 {
            update(&f, &sid, &format!("work-{i}"), "active");
        }
        update(&f, &sid, "refreshed", "blocked");
        let text = receipt(
            &f.service.store,
            &sid,
            "current",
            crate::auth::now_ms() + 7_200_000,
        )
        .unwrap()
        .unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 10, "{text}");
        assert_eq!(lines[1], "oldest [blocked] 标题 oldest · 1 轮 / 2 小时前");
        for i in 1..=7 {
            assert!(
                lines[i + 1].starts_with(&format!("work-{i} [in_progress] 标题 work-{i} · 0 轮")),
                "{text}"
            );
        }
        assert_eq!(lines[9], "已完成或已过时的请标 done/superseded。");
    }

    #[harness_fixture_test::test]
    async fn five_real_turns_per_revision_and_cooldown_survives_restart() {
        let f = Fixture::new();
        let sid = f.create();
        let check = || reminder(&f.service.store, &sid, true).unwrap();
        update(&f, &sid, "A", "active");
        for _ in 0..4 {
            start(&f, &sid, "inp");
        }
        start(&f, &sid, "jinp");
        assert!(check().is_none());
        update(&f, &sid, "B", "active");
        start(&f, &sid, "inp");
        assert!(reminder(&f.service.store, &sid, false).unwrap().is_none());
        let text = check().unwrap();
        assert!(
            text.contains("A [in_progress] 标题 A")
                && !text.contains("标题 B")
                && !text.contains("输入参数")
        );
        assert!(reminder(&f.restart().store, &sid, true).unwrap().is_none());
        for _ in 0..4 {
            start(&f, &sid, "inp");
        }
        let text = check().unwrap();
        assert!(text.contains("标题 B") && !text.contains("标题 A"));
        start(&f, &sid, "inp");
        assert!(check().unwrap().contains("标题 A"));
        update(&f, &sid, "A", "active");
        update(&f, &sid, "B", "done");
        for _ in 0..4 {
            start(&f, &sid, "inp");
        }
        assert!(check().is_none());
        start(&f, &sid, "inp");
        assert!(check().unwrap().contains("标题 A"));
    }

    fn send(sid: &str, id: &str) -> Value {
        command(
            id,
            json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":id}]}),
        )
    }
    fn assert_blocked_tail(f: &Fixture) {
        let reqs = f.model.requests.lock().unwrap();
        let tail = reqs.last().unwrap().messages.last().unwrap();
        assert!(tail.blocks.iter().any(|block| matches!(block,Block::HarnessNote{source,text} if source=="ledger" && text=="受阻任务 T（缺少 输入参数）——用户已回复，判断能否继续或结束。")),"{:?}",tail.blocks);
    }

    #[harness_fixture_test::test]
    async fn blocked_followup_only_next_user_reply_per_revision() {
        let f = Fixture::new();
        let sid = f.create();
        update(&f, &sid, "T", "blocked");
        start(&f, &sid, "jinp");
        f.model
            .scripts
            .lock()
            .unwrap()
            .push_back(vec![ModelEvent::TextDelta { text: "ok".into() }]);
        f.service
            .turn_send(&f.admin, send(&sid, "reply"))
            .await
            .unwrap();
        f.finalized(&sid).await;
        assert_blocked_tail(&f);
        assert!(reminder(&f.service.store, &sid, true).unwrap().is_none());
        update(&f, &sid, "T", "blocked");
        assert!(reminder(&f.service.store, &sid, true)
            .unwrap()
            .unwrap()
            .contains("受阻任务 T"));
        update(&f, &sid, "T", "revoked");
        assert!(reminder(&f.service.store, &sid, true).unwrap().is_none());
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn in_step_user_reply_consumes_blocked_followup_without_counting_a_turn() {
        let f = Fixture::new();
        let sid = f.create();
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
        f.model.scripts.lock().unwrap().extend([
            vec![ModelEvent::ToolCall {
                call_id: CallId::new("read1"),
                name: "read".into(),
                input: json!({"path":"missing"}),
            }],
            vec![ModelEvent::TextDelta { text: "ok".into() }],
        ]);
        f.service
            .turn_send(&f.admin, send(&sid, "initial"))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while f.model.started_requests.lock().unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        update(&f, &sid, "T", "blocked");
        f.service
            .turn_send(&f.admin, send(&sid, "answer"))
            .await
            .unwrap();
        gate.notify_one();
        f.finalized(&sid).await;
        assert_blocked_tail(&f);
        assert_eq!(f.events(&sid, "input.delivered").len(), 1);
        assert_eq!(open_tasks(&f.service.store, &sid).unwrap()[0].turns, 0);
        assert!(reminder(&f.service.store, &sid, true).unwrap().is_none());
    }
}
