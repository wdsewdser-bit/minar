//! The first user message of a forked child: the parent's new ledger notes, the child's identity and its task.
use super::*;

/// The parent's latest ledger notes that the inherited prefix does not have yet, oldest first.
pub(super) fn post_seal_ledger_notes(store: &Store, session_id: &str, sealed_at_ms: i64) -> String {
    let mut lines = store
        .read_with(|c| {
            let mut q = c.prepare(
                "SELECT kind, COALESCE(status, ''), content FROM ledger_note
                 WHERE session_id = ?1 AND updated_at_ms > ?2 ORDER BY updated_at_ms DESC, rowid DESC LIMIT 20",
            )?;
            let rows = q.query_map((session_id, sealed_at_ms), |r| {
                let (kind, status, content): (String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
                let kind = harness_context::skeletal_tower::note_display_kind(&kind);
                let tag = if status.is_empty() { kind.to_owned() } else { format!("{kind}/{status}") };
                Ok(format!("- [{tag}] {}", content.trim()))
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
        .unwrap_or_default();
    lines.reverse();
    newest_within(lines.iter().map(String::as_str), "\n", 4000)
}

pub(super) fn build_fork_user_prompt(notes: &str, brief: &str) -> String {
    const IDENTITY: &str = "你是子代理，不是主代理。系统提示中的项目背景和账本属于主代理的工作环境，仅供参考。只完成下面这一个任务，不要续做账本里的其他待办，不要修改主代理的账本、笔记或记忆；用当前工具支持的方式记录自己的任务进展。每隔几步用 report 汇报一次进度（与其他工具在同一批里并发调用，不单独占一个回合）；有可视成果时在 images 里附上工作区内的图片路径。完成后返回简明的发现、证据和下一步建议。";
    if notes.is_empty() {
        format!(
            "[子代理身份声明]
{IDENTITY}

[任务]
{brief}"
        )
    } else {
        format!(
            "[最新账本笔记（封口后新增）]
{notes}

[子代理身份声明]
{IDENTITY}

[任务]
{brief}"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_bridge::w11_review_tests::Fixture;

    /// One active decision per entry of `(text, created, updated)`.
    fn add_notes(f: &Fixture, session: &str, notes: &[(String, i64, i64)]) {
        let (session, notes) = (session.to_owned(), notes.to_vec());
        f.service
            .store
            .write_with(move |tx, _| {
                for (index, (text, created, updated)) in notes.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO ledger_note(id, session_id, kind, status, content, source_event_id, created_at_ms, updated_at_ms)
                         SELECT ?1, ?2, 'decision', 'active', ?3, event_id, ?4, ?5 FROM event WHERE stream_id = ?2 LIMIT 1",
                        (format!("note-{index}"), &session, text, created, updated),
                    )?;
                }
                Ok(())
            })
            .unwrap();
    }

    #[harness_fixture_test::test]
    async fn a_fork_gets_the_newest_parent_notes_oldest_first() {
        let f = Fixture::new();
        let session = f.create();
        let mut notes: Vec<_> = (0..25).map(|i| (format!("decision {i}."), 1_000 + i, 1_000 + i)).collect();
        notes[0].2 = 5_000; // an old note that was changed last
        add_notes(&f, &session, &notes);

        let text = post_seal_ledger_notes(&f.service.store, &session, 900);

        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 20, "{text}");
        assert!(lines[0].ends_with("decision 6."), "{text}");
        assert!(lines[18].ends_with("decision 24."), "{text}");
        assert!(lines[19].ends_with("decision 0."), "{text}");
        assert_eq!(
            post_seal_ledger_notes(&f.service.store, &session, 5_000),
            "",
            "notes before the seal are already in the prefix"
        );
    }

    #[harness_fixture_test::test]
    async fn long_parent_notes_drop_the_oldest_first_and_are_never_cut_in_between() {
        let f = Fixture::new();
        let session = f.create();
        let long = "x".repeat(1_500);
        let notes: Vec<_> = (0..5).map(|i| (format!("start {i} {long} end {i}"), 1_000 + i, 1_000 + i)).collect();
        add_notes(&f, &session, &notes);

        let text = post_seal_ledger_notes(&f.service.store, &session, 0);

        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains("start 3") && text.contains("end 3") && text.ends_with("end 4"), "{text}");
    }

    #[test]
    fn fork_prompt_separates_parent_notes_from_child_progress() {
        let brief = "Synthetic task: locate the parser error.\n完成条件：给出证据。";
        for notes in ["", "Synthetic parent ledger excerpt"] {
            let prompt = build_fork_user_prompt(notes, brief);
            assert!(prompt.contains("不要修改主代理的账本、笔记或记忆"));
            assert!(prompt.contains("用当前工具支持的方式记录自己的任务进展"));
            assert!(!prompt.contains("不要写账本、笔记或记忆"));
            assert!(prompt.ends_with(brief));
            if !notes.is_empty() {
                assert!(prompt.starts_with(&format!("[最新账本笔记（封口后新增）]\n{notes}\n\n")));
            }
        }
    }
}
