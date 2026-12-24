//! The prompts of Ultra mode: how the main session distributes reviews, and what each reviewer looks for.

/// Added behind the standing layers: switching Ultra on or off keeps their cache.
pub const ULTRA_ORCHESTRATION_RULES: &str = "Ultra 模式 · 编排规则
1. 目标是不计成本把质量做到极致；先把任务拆成互不修改同一文件的子任务，并发派发给子代理。
2. 每轮并行安排 5～8 个审查视角（见下方「Ultra 模式 · 审查视角库」：正确性、边界与并发、安全、回归、用户真实流程、简化、文档一致性、对抗式找茬）。派审查子代理时用 subagent 的 perspective 参数指定视角（填视角 id），并使用干净上下文（context: \"fresh\"、allow_write: false）；task 只写共享的任务背景与改动范围且各视角完全一致，视角说明由系统接在任务末尾，以复用共享前缀缓存。
3. 串行修复；也可在独立 worktree 中修复后合并，避免语义冲突。
4. 每条审查意见必须带真实触发场景；没有触发场景的假设性加固一律驳回。
5. 连续两轮没有新的「已复现」级问题就收尾。每轮修复后必须运行全部测试；使测试变红的修复必须回滚。
6. 默认最多 20 轮，可调整上限。达到上限或额度见底时，写台账，停在可恢复点并汇报。
7. 子代理预算沿用现有的「换窗次数」计量，不用 token 数。";

/// One point of view of a review.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UltraReviewPerspective {
    pub id: &'static str,
    pub name: &'static str,
    pub task: &'static str,
}

/// A fixed order and no changing values: the text is part of a cached prompt.
pub const ULTRA_REVIEW_PERSPECTIVES: [UltraReviewPerspective; 8] = [
    UltraReviewPerspective {
        id: "correctness",
        name: "正确性",
        task: "审查核心逻辑、状态机流转、数据校验、计算口径与错误分支是否满足需求与接口契约。有效意见标准：必须给出真实可到达的输入、状态或调用路径，指明会产生何种错误结果或违反哪条不变量；没有真实触发场景的假设性担忧一律无效。",
    },
    UltraReviewPerspective {
        id: "boundary_concurrency",
        name: "边界与并发",
        task: "审查空集合/极值/超长截断/时钟跳变、锁顺序、异步竞态、重试幂等、部分失败与重启恢复。有效意见标准：必须给出具体的边界输入或交错时序（如两步并发、超时竞态或中途重启），说明如何触发死锁、丢失更新、越界或状态撕裂；没有真实触发场景的推测一律无效。",
    },
    UltraReviewPerspective {
        id: "security",
        name: "安全",
        task: "审查权限校验、输入验证与注入、路径穿越、越权访问、敏感信息泄露与资源耗尽风险。有效意见标准：必须指出可实际到达的输入路径及具体安全后果（越权、泄露、注入或拒绝服务），禁止仅提“建议加强防护”却无真实触发场景的意见。",
    },
    UltraReviewPerspective {
        id: "regression",
        name: "回归",
        task: "审查改动是否破坏既有功能、持久化数据兼容、事件与接口字段约定、其他通道（API/Claude/AGY）行为或现有测试前提。有效意见标准：必须点名具体受影响的调用方、历史存储格式或契约字段，给出新改动导致原有流程退化的真实触发场景。",
    },
    UltraReviewPerspective {
        id: "user_flow",
        name: "用户真实流程",
        task: "站在真实用户端到端使用视角，审查交互入口、状态同步、错误提示、前后端字段衔接以及断线/刷新/重启后的表现。有效意见标准：必须描述从用户操作到界面反馈的完整步骤，指明在哪一步会出现卡死、信息缺失、状态不同步或误导；没有真实触发场景与具体操作路径的泛泛体验建议无效。",
    },
    UltraReviewPerspective {
        id: "simplification",
        name: "简化",
        task: "审查是否存在过度设计、重复逻辑、死代码、冗余抽象或不必要的状态同步，在不损失语义、可靠性与兼容性的前提下识别可简化的实现。有效意见标准：必须指明具体的冗余分支或重复逻辑，给出简化方案，并说明为什么不会破坏任何真实触发场景下的行为。",
    },
    UltraReviewPerspective {
        id: "doc_consistency",
        name: "文档一致性",
        task: "审查实现行为、错误码、注释、工具参数说明、界面文案及项目文档之间是否存在描述漂移或误导。有效意见标准：必须同时指明具体代码位置与不一致的文案/注释/文档内容，并给出真实触发场景说明该不一致会造成什么误判。",
    },
    UltraReviewPerspective {
        id: "adversarial",
        name: "对抗式找茬",
        task: "主动构造反例与极端工况挑战当前实现，专门排查“表面合理但在特定条件下失效”的隐蔽假设（如缓存错用、旧数据残留、跨模块联动漏改、并发关闭）。有效意见标准：必须给出可复现的反例或具体失败场景及直接后果；拿不出真实触发场景的质疑一律驳回。",
    },
];

/// By id, or by the Chinese name.
pub fn find_ultra_review_perspective(key: &str) -> Option<&'static UltraReviewPerspective> {
    let trimmed = key.trim();
    ULTRA_REVIEW_PERSPECTIVES.iter().find(|p| p.id.eq_ignore_ascii_case(trimmed) || p.name == trimmed)
}

pub fn render_ultra_review_perspectives() -> String {
    let mut out = String::from("Ultra 模式 · 审查视角库");
    for (idx, p) in ULTRA_REVIEW_PERSPECTIVES.iter().enumerate() {
        out.push_str(&format!(
            "
{}. {}（{}）：{}",
            idx + 1,
            p.name,
            p.id,
            p.task
        ));
    }
    out
}

/// What Ultra mode adds to the system prompt of the main session.
pub fn ultra_system_suffix() -> String {
    format!("{ULTRA_ORCHESTRATION_RULES}\n\n{}", render_ultra_review_perspectives())
}

/// The shared part comes first and unchanged, so that all reviewers share one prompt cache.
pub fn build_review_subagent_brief(shared_prefix: &str, perspective: &UltraReviewPerspective) -> String {
    let prefix = shared_prefix.trim_end();
    if prefix.is_empty() {
        format!("[审查视角：{}（{}）]\n{}", perspective.name, perspective.id, perspective.task)
    } else {
        format!("{prefix}\n\n[审查视角：{}（{}）]\n{}", perspective.name, perspective.id, perspective.task)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_schema_advertises_every_review_perspective() {
        let schema = harness_types::tool_schema::subagent_tool_schema();
        let listed: Vec<&str> = schema["parameters"]["properties"]["perspective"]["enum"]
            .as_array()
            .expect("perspective enum")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        let ids: Vec<&str> = ULTRA_REVIEW_PERSPECTIVES.iter().map(|p| p.id).collect();
        assert_eq!(listed, ids);
    }

    #[test]
    fn ultra_review_perspectives_are_structured_complete_and_deterministic() {
        assert_eq!(ULTRA_REVIEW_PERSPECTIVES.len(), 8);
        let names: Vec<&str> = ULTRA_REVIEW_PERSPECTIVES.iter().map(|p| p.name).collect();
        assert_eq!(
            names,
            vec!["正确性", "边界与并发", "安全", "回归", "用户真实流程", "简化", "文档一致性", "对抗式找茬",]
        );
        for p in ULTRA_REVIEW_PERSPECTIVES {
            assert!(!p.id.trim().is_empty());
            assert!(!p.task.trim().is_empty());
            assert!(p.task.contains("有效意见标准"), "perspective {} must define validity bar", p.name);
            assert!(
                p.task.contains("触发场景") || p.task.contains("反例"),
                "perspective {} must require concrete trigger",
                p.name
            );
            assert_eq!(find_ultra_review_perspective(p.id), Some(&p));
            assert_eq!(find_ultra_review_perspective(p.name), Some(&p));
        }

        let first = ultra_system_suffix();
        let second = ultra_system_suffix();
        assert_eq!(first, second, "ultra system suffix must be byte-deterministic");
        assert!(first.contains(ULTRA_ORCHESTRATION_RULES));
        assert!(first.contains("Ultra 模式 · 审查视角库"));
        assert!(first.contains("context: \"fresh\""));
    }

    #[test]
    fn review_subagent_brief_keeps_shared_prefix_identical_and_appends_perspective_at_tail() {
        let shared = "请审查本次改动\n改动文件：crates/server/src/usage.rs";
        let sec = find_ultra_review_perspective("安全").unwrap();
        let reg = find_ultra_review_perspective("regression").unwrap();
        let brief_sec = build_review_subagent_brief(shared, sec);
        let brief_reg = build_review_subagent_brief(shared, reg);

        assert!(brief_sec.starts_with(shared));
        assert!(brief_reg.starts_with(shared));
        assert_eq!(&brief_sec[..shared.len()], &brief_reg[..shared.len()]);
        assert!(brief_sec.ends_with(sec.task));
        assert!(brief_reg.ends_with(reg.task));
    }
}
