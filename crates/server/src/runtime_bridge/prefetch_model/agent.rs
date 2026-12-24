//! The read-only subagent that investigates for the turn: whether it is worth its price, its brief, and its report.

use super::*;
use harness_runtime::prefetch::PrefetchAgentResult;

pub(in crate::runtime_bridge) fn build_prefetch_agent_brief(
    prompt: &PrefetchPrompt,
    ranked_files: &[(f64, String)],
    seed_slices: &[(SliceCoordinate, String)],
) -> String {
    let recent_msgs = if prompt.recent_text_turns.is_empty() {
        "(无历史消息)".to_owned()
    } else {
        prompt.recent_text_turns.join("\n---\n")
    };
    let tool_outputs = if prompt.recent_tool_outputs.is_empty() {
        "(无近期工具输出或报错)".to_owned()
    } else {
        prompt.recent_tool_outputs.join("\n\n")
    };
    let ledger = if prompt.ledger_and_notes.trim().is_empty() {
        "(无账本笔记)".to_owned()
    } else {
        prompt.ledger_and_notes.clone()
    };
    let ranked_desc = if ranked_files.is_empty() {
        "(无高分候选文件)".to_owned()
    } else {
        ranked_files.iter().map(|(score, path)| format!("- {path} (score={score:.2})")).collect::<Vec<_>>().join("\n")
    };
    let seeds_desc = if seed_slices.is_empty() {
        "(本地词条未定位到种子窗口，请自行用 grep/glob/read/session_logs 调查)".to_owned()
    } else {
        seed_slices
            .iter()
            .map(|(coord, body)| {
                let excerpt: String = body.chars().take(1200).collect();
                format!(
                    "线索窗口 {}:{}..{}（仅作线索，勿直接当成结论）：\n{}",
                    coord.path, coord.start_line, coord.end_line, excerpt
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    };

    format!(
        "你是一个只读预取调查子代理，只能在工作区内使用 read、grep、glob、session_logs 或只读版 run_code；run_code 只能调用相应的 h.* 助手。绝不执行任何写入或有副作用的命令。\n\n\
         ## 1. 本轮用户原话\n{}\n\n\
         ## 2. 最近几轮消息摘要\n{}\n\n\
         ## 3. 最近工具输出与报错/堆栈\n{}\n\n\
         ## 4. 账本笔记\n{}\n\n\
         ## 5. 决策 API 高分候选文件\n{}\n\n\
         ## 6. 本地定位种子窗口（只作线索，不作结论）\n{}\n\n\
         ## 输出要求\n\
         请用只读工具核实相关源码、调用链和报错堆栈，给出让主模型可以直接采纳的精准结论。\n\
         每条发现必须严格包含：\n\
         文件:行号（或 文件:起始行-结束行） + 摘录 + 判断\n\
         示例：\n\
         src/worker.py:218-225\n\
         摘录：<关键代码行>\n\
         判断：<根因或关键逻辑说明>",
        prompt.user_text, recent_msgs, tool_outputs, ledger, ranked_desc, seeds_desc
    )
}

impl ProviderPrefetchModel {
    /// With `prefetch_next`, places that the request or a traceback names win over a subagent, and the subagent has to be
    /// worth its price. `None`: it is, and it goes on.
    pub(super) async fn decide_without_agent(
        &self,
        prompt: &PrefetchPrompt,
        config: &DecisionConfig,
        decision: &TurnDecision,
        candidates: &[String],
        named: Option<Named>,
        progress: &mut prefetch_next::Progress,
    ) -> Option<PrefetchDecision> {
        let (mut exact, explicit_files) = match named {
            Some(found) => found,
            None => self.locate_exact(prompt, &prompt.recent_tool_outputs).await,
        };
        progress.located("exact", exact.len());
        if !exact.is_empty() && decision.multi_hop_probability.is_some_and(|p| p < 0.5) {
            progress.finish("completed", "precise_local");
            return Some(local_note(exact, explicit_files));
        }
        let estimate = self.estimate_agent(prompt, config, decision.prefetch_probability);
        if config.prefetch_cost_gate && !estimate.allowed {
            if exact.is_empty() && !candidates.is_empty() {
                // Same-price models can receive anchored evidence, never fuzzy head fallback.
                let search = harness_runtime::prefetch_locate::locate_matches_in_workspace;
                exact = self.locate_ranked(prompt, candidates, search).await;
                progress.located("ranked", exact.len());
            }
            progress.skip_agent_for_cost(estimate.reason);
        } else if config.prefetch_mode == "agent" {
            progress.agent();
            return None;
        } else {
            progress.finish("completed", "subagent_disabled");
        }
        Some(local_note(exact, explicit_files))
    }

    fn estimate_agent(
        &self,
        prompt: &PrefetchPrompt,
        config: &DecisionConfig,
        probability: f64,
    ) -> harness_providers::prefetch_cost::NetEstimate {
        let (input_id, main) = {
            let t = self.timings();
            (t.input_id.clone(), t.main_model.clone())
        };
        let child = format!("{}/{}", prompt.target.provider_id, prompt.target.model_id);
        let estimate = harness_providers::prefetch_cost::estimate(&config.prefetch_prices, &main, &child, probability);
        append_observed_event(
            &self.registry.dispatcher,
            &self.session_id,
            "prefetch.cost_estimate",
            None,
            json!({"input_id":input_id,"main_model":main,"child_model":child,"gate_enabled":config.prefetch_cost_gate,"estimate":estimate}),
            None,
            auth::now_ms(),
        );
        estimate
    }

    pub(super) async fn investigate(
        &self,
        prompt: &PrefetchPrompt,
        config: &DecisionConfig,
        ranked: &[(f64, String)],
        candidates: &[String],
        mut progress: Option<prefetch_next::Progress>,
    ) -> PrefetchDecision {
        let seeds = self.first_places(prompt, candidates).await;
        let Some(runner) = &self.tool_runner else {
            return PrefetchDecision::Pass;
        };
        let brief = build_prefetch_agent_brief(prompt, ranked, &self.read_places(seeds).await);
        let (result, meta) = runner
            .execute_subagent_detailed(
                CallId::new(format!("prefetch-agent-{}", auth::random_secret().unwrap_or_else(|_| "0".into()))),
                json!({
                    "brief": brief,
                    "trigger_reason": "决策 API 判定需要预取，派发只读调查子代理",
                    "trigger": "prefetch",
                    "tier": "low",
                    "allow_write": false,
                    "automatic": true,
                    "timeout_ms": config.prefetch_subagent_timeout_ms,
                }),
                progress.as_ref().map(|p| p.cancel.clone()).unwrap_or_default(),
            )
            .await;
        if let Some(progress) = &mut progress {
            let input_id = self.timings().input_id.clone();
            append_observed_event(
                &self.registry.dispatcher,
                &self.session_id,
                "prefetch.child_link",
                None,
                json!({"input_id":input_id,"run_id":meta.request_key}),
                None,
                auth::now_ms(),
            );
            let skipped = progress.cancel.is_cancelled();
            progress.finish(
                if skipped { "skipped" } else { "completed" },
                if meta.timed_out { "timeout" } else { "agent_finished" },
            );
            if skipped {
                return PrefetchDecision::Pass;
            }
        }
        {
            let mut t = self.timings();
            t.subagent_duration_ms = meta.duration_ms;
            t.subagent_timed_out = meta.timed_out;
            t.subagent_partial = meta.partial;
        }
        // A child that failed, other than by running out of time, has nothing to say that would help the main model.
        if result.is_error && !meta.timed_out {
            return PrefetchDecision::Pass;
        }
        // The runtime reads the cited places itself and formats the note from this raw text.
        let conclusion = result.output;
        let (report, root, files) = (conclusion.clone(), self.workspace_root.clone(), hot_paths(prompt));
        let cited_slices =
            off_worker(move || crate::prefetch_outcome::extract_cited_slices_from_conclusion(&report, &root, &files))
                .await;
        PrefetchDecision::AgentNote(PrefetchAgentResult {
            conclusion,
            cited_slices,
            duration_ms: meta.duration_ms,
            token_usage: meta.usage,
            timed_out: meta.timed_out,
            partial: meta.partial,
        })
    }

    /// Where the subagent starts to look: frames of recent tracebacks, then the best places in the other candidates.
    async fn first_places(&self, prompt: &PrefetchPrompt, candidates: &[String]) -> Vec<SliceCoordinate> {
        let outputs = prompt.recent_tool_outputs.clone();
        self.locate_ranked(prompt, candidates, move |root, candidates, user_text, ledger| {
            let (mut places, diagnostics) =
                harness_runtime::prefetch_locate::locate_in_workspace(root, candidates, user_text, ledger);
            let framed = prefetch_stack_seeds(&outputs, candidates);
            let framed_paths: BTreeSet<_> = framed.iter().map(|s| s.path.clone()).collect();
            places.retain(|s| !framed_paths.contains(&s.path));
            places.splice(0..0, framed);
            (places, diagnostics)
        })
        .await
    }

    async fn read_places(&self, places: Vec<SliceCoordinate>) -> Vec<(SliceCoordinate, String)> {
        let root = self.workspace_root.clone();
        off_worker(move || {
            let read = |place: &SliceCoordinate| {
                let lines = harness_tools::files::ReadOptions {
                    start: Some(place.start_line as usize),
                    end: Some(place.end_line as usize),
                    outline_only: false,
                };
                harness_tools::files::read_file(&root, &place.path, lines).map(|r| r.content).unwrap_or_default()
            };
            places.into_iter().map(|place| (place.clone(), read(&place))).collect()
        })
        .await
    }
}
