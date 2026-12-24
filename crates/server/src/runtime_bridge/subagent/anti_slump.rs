//! Repeated tool failures of a session start a read-only child that looks for the cause.

use super::*;
use harness_types::features::AntiSlumpMode;

#[derive(Clone)]
pub(in crate::runtime_bridge) struct SlumpContext {
    pub user_input: String,
    pub tier: Tier,
    pub failures: Vec<(String, String)>,
    pub consulted: bool,
}

impl Default for SlumpContext {
    fn default() -> Self {
        Self { user_input: String::new(), tier: Tier::Low, failures: Vec::new(), consulted: false }
    }
}

impl SessionToolRunner {
    pub(in crate::runtime_bridge) fn execute_observed(
        &self,
        call_id: CallId,
        name: String,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        let runner = self.clone();
        Box::pin(async move {
            // The input can hold a whole file: keep only what a diagnosis quotes, and only if one can follow.
            let arguments = if runner.diagnoses_failures() { bounded(&input.to_string(), 2000) } else { String::new() };
            let mut result = runner.execute_once(call_id.clone(), name.clone(), input, cancel.clone()).await;
            if !result.images.is_empty() {
                let (owner, call, tool) = (runner.clone(), call_id.clone(), name.clone());
                result = off_worker(move || {
                    tool_images::retain(&owner, &call, &tool, &mut result);
                    result
                })
                .await;
            }
            if name == "subagent" || result.is_behavior_soft_reject() {
                return result;
            }
            if !runner.diagnoses_failures() {
                runner.slump_context.lock().expect("slump context").failures.clear();
                return result;
            }
            let automatic = {
                let mut context = runner.slump_context.lock().expect("slump context");
                if context.tier != Tier::Low {
                    context.failures.clear();
                    return result;
                }
                if context.consulted {
                    return result;
                }
                let outcomes = if !result.slump_outcomes.is_empty() {
                    result.slump_outcomes.clone()
                } else if let Some(signal) = &result.slump_signal {
                    vec![Some(signal.clone())]
                } else if !result.is_error
                    && (harness_runtime::SlumpGuard::is_tracked_tool(&name)
                        || result.tracked_op_succeeded
                        || result.applied_file_changes > 0)
                {
                    vec![None]
                } else {
                    Vec::new()
                };
                for outcome in outcomes {
                    if let Some(signal) = outcome {
                        let label = signal.label().to_owned();
                        let detail = format!(
                            "Tool: {name}\nArguments: {arguments}\nFailure: {label}\nOutput excerpt:\n{}",
                            bounded(&result.output, 2500)
                        );
                        context.failures.push((label, detail));
                    } else {
                        context.failures.clear();
                    }
                }
                if context.failures.len() < 2 {
                    None
                } else {
                    context.consulted = true;
                    let start = context.failures.len().saturating_sub(2);
                    let recent: Vec<(String, String)> = context.failures.drain(..).skip(start).collect();
                    Some((context.user_input.clone(), recent))
                }
            };
            if let Some((request, recent)) = automatic {
                let labels: Vec<String> = recent.iter().map(|(l, _)| l.clone()).collect();
                let failures: Vec<String> = recent.into_iter().map(|(_, d)| d).collect();
                let trigger_reason = format!("连续 {} 次工具失败：{}", labels.len(), labels.join(" → "));
                // 失败命令里点名的文件也要给到子代理：只靠 file_workset 时，纯 bash 失败的回合常常一个锚点都没有，
                // 子代理只能复述两个失败标记，主模型就会抱怨"不存在可采纳的结论"。
                // Files named by the failed commands are added too: a bash-only failure turn often has an
                // empty file_workset, and a brief without anchors yields a conclusion made of failure labels.
                let (owner, failed) = (runner.clone(), failures.clone());
                let (files, referenced) =
                    off_worker(move || (owner.workset_anchors(), owner.failure_file_anchors(&failed))).await;
                let brief = format!(
                    "Original user request:\n{}\nConsecutive failed tool operations (recorded by Harness):\n{}\nRelevant workset files and anchors:\n{}{}\n前面失败的做法不要重试。Do not repeat the failed operations above. Diagnose the blockage and return a concrete safe next step. This is an advisory consultation; do not perform writes or execute commands.",
                    bounded(&request, 6000),
                    failures.join("\n\n"),
                    files,
                    referenced
                );
                let child = runner
                    .execute_subagent(
                        CallId::new(format!("{}-anti-slump", call_id.as_str())),
                        json!({
                            "brief": brief,
                            "trigger_reason": trigger_reason,
                            "tier": "med",
                            "allow_write": false,
                            "automatic": true
                        }),
                        cancel,
                    )
                    .await;
                let note = if child.is_error {
                    format!(
                        "Harness 运行时状态通告（非工具输出；主会话保持原模型不变）。\n\
                        连续两次工具执行失败后，Harness 运行时尝试派发只读诊断子代理，但未能完成：{}\n\
                        请勿重复此前失败的命令，改用其他方式排查。",
                        child.output
                    )
                } else {
                    format!(
                        "Harness 运行时诊断通告（非工具输出；主会话保持原模型不变）。\n\
                        连续两次工具执行失败后，Harness 运行时已自动派发只读诊断子代理完成排查。以下是子代理给出的安全下一步建议，请直接采纳并据此调整操作（勿重复已失败的命令）：\n\n{}",
                        child.output
                    )
                };
                result.harness_notes.push(("harness_runtime".to_owned(), note));
                result.applied_file_changes += child.applied_file_changes;
            }
            result
        })
    }

    /// Whether repeated tool failures of this session start a read-only child that looks for the cause.
    fn diagnoses_failures(&self) -> bool {
        let features = self.features.lock().expect("features");
        features.enable_anti_slump && features.anti_slump_mode == AntiSlumpMode::Subagent
    }

    /// The files this session worked on last, each with its first lines. Reads files: not on an async worker.
    fn workset_anchors(&self) -> String {
        let entries = self.store.read_with(|c| {
            let mut q = c.prepare(
                "SELECT path_display, rev_short FROM file_workset WHERE session_id = ?1 ORDER BY is_pinned DESC, is_hot DESC, last_touched_seq DESC LIMIT 8",
            )?;
            let rows = q.query_map([&self.session_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        });
        let sections: Vec<String> = entries
            .unwrap_or_default()
            .into_iter()
            .map(|(path, rev)| {
                let first_lines =
                    harness_tools::files::ReadOptions { start: Some(1), end: Some(24), ..Default::default() };
                let excerpt = harness_tools::files::read_file(&self.workspace_root, &path, first_lines)
                    .map(|r| bounded(&r.content, 1600))
                    .unwrap_or_default();
                format!("{path} rev={rev}\n{excerpt}")
            })
            .collect();
        if sections.is_empty() {
            "No recorded workset files.".to_owned()
        } else {
            sections.join("\n")
        }
    }

    /// 从失败调用的参数里挑出源码文件名，附上有界摘录作为子代理锚点。
    /// Pick source files named in the failed calls and attach bounded excerpts as subagent anchors.
    fn failure_file_anchors(&self, failures: &[String]) -> String {
        const SOURCE_EXTENSIONS: [&str; 12] =
            ["rs", "ts", "tsx", "js", "mjs", "cjs", "py", "json", "toml", "md", "txt", "sh"];
        let mut seen = BTreeSet::new();
        let mut sections = Vec::new();
        for detail in failures {
            let Some(arguments) = detail.lines().find_map(|line| line.strip_prefix("Arguments: ")) else {
                continue;
            };
            for token in
                arguments.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '\\' | '-')))
            {
                if sections.len() >= 4 {
                    break;
                }
                let token = token.trim();
                if token.chars().count() < 3 || token.chars().count() > 200 || token.contains("..") {
                    continue;
                }
                let Some(extension) = token.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase())
                else {
                    continue;
                };
                if !SOURCE_EXTENSIONS.contains(&extension.as_str()) || !seen.insert(token.to_ascii_lowercase()) {
                    continue;
                }
                let Ok(read) = harness_tools::files::read_file(
                    &self.workspace_root,
                    token,
                    harness_tools::files::ReadOptions { start: Some(1), end: Some(40), ..Default::default() },
                ) else {
                    continue;
                };
                sections.push(format!("{token} rev={}\n{}", read.rev_short, bounded(&read.content, 1600)));
            }
        }
        if sections.is_empty() {
            String::new()
        } else {
            format!("\nFiles referenced by the failed operations:\n{}", sections.join("\n"))
        }
    }
}
