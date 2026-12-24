//! The first user message of a forked child: the parent's new ledger notes, the child's identity and its task.
use super::*;

pub(super) fn post_seal_ledger_notes(store: &Store, session_id: &str, sealed_at_ms: i64) -> String {
    let rows = store.read_with(|c| {
        let mut q = c.prepare(
            "SELECT kind, COALESCE(status, ''), content FROM ledger_note WHERE session_id = ?1 AND updated_at_ms > ?2 ORDER BY created_at_ms ASC LIMIT 20",
        )?;
        let iter = q.query_map((session_id, sealed_at_ms), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        let mut out = Vec::new();
        for row in iter {
            out.push(row?);
        }
        Ok(out)
    }).unwrap_or_default();
    if rows.is_empty() {
        return String::new();
    }
    let mut lines = Vec::new();
    for (kind, status, content) in rows {
        let kind = harness_context::skeletal_tower::note_display_kind(&kind);
        let tag = if status.is_empty() { kind.to_owned() } else { format!("{kind}/{status}") };
        lines.push(format!("- [{tag}] {}", content.trim()));
    }
    bounded(
        &lines.join(
            "
",
        ),
        4000,
    )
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
