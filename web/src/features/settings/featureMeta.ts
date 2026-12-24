import type { FeaturePreset, HarnessFeatures, Tier, UltraRole } from "../../types.ts";

export interface PresetMeta {
  id: FeaturePreset;
  zh: string;
  descZh: string;
  highlights: string[];
}

export const PRESET_META: PresetMeta[] = [
  {
    id: "ultra_saver",
    zh: "节省上下文",
    descZh: "以 run_code 精简工具入口运行，自动压缩长对话、折叠日志并开启行为防循环保护。",
    highlights: ["精简工具入口", "长对话压缩", "日志折叠", "防循环提醒"],
  },
  {
    id: "balanced",
    zh: "均衡模式",
    descZh: "使用读、写、改、执行命令等独立工具，保留长对话压缩、语法预检与防滑坡保护。",
    highlights: ["独立工具集", "长对话压缩", "语法预检", "低干预"],
  },
  {
    id: "vanilla_classic",
    zh: "原生经典模式",
    descZh: "使用独立工具并关闭各类历史压缩与行为干预，保留浏览器、截图预览与订阅额度记录。",
    highlights: ["独立工具集", "原样保留历史", "零行为干预"],
  },
];

export type BooleanFeatureKey = Exclude<
  keyof HarnessFeatures,
  "tool_surface_mode" | "anti_slump_mode" | "image_ttl_turns" | "handoff_soft_remind_percent" | "handoff_force_percent"
>;

export type FeatureFlagGroup = "core" | "experimental";

export type FeatureCategory = "context" | "tooling" | "routing" | "subagents" | "experimental";

export interface FeatureCategoryMeta {
  id: FeatureCategory;
  title: string;
  sub: string;
}

export const FEATURE_CATEGORIES: ReadonlyArray<FeatureCategoryMeta> = [
  { id: "context", title: "上下文与换窗", sub: "管理上下文窗口上限、自动换窗阈值、图片跨窗留存与历史压缩。" },
  { id: "tooling", title: "工具面与安全预检", sub: "控制工具暴露形式、写后语法/编译预检、命令输出折叠与内置浏览器。" },
  { id: "routing", title: "路由与防滑坡", sub: "在轻量档连续报错或停滞时提供自动支援与前置代码切片预取。" },
  { id: "subagents", title: "子代理与用量追踪", sub: "控制子代理协作权限、回合额度采样，以及当前选中会话的单独覆盖。" },
  { id: "experimental", title: "实验功能", sub: "面向特定通道或实验性工作流的可选增强，默认保持精简稳定。" },
];

export interface FeatureFlagMeta {
  descZh: string;
  key: BooleanFeatureKey;
  zh: string;
  en: string;
  group: FeatureFlagGroup;
  category: FeatureCategory;
}

export const FEATURE_FLAGS_META: FeatureFlagMeta[] = [
  // Context and handoff
  {
    key: "enable_skeletal_handoff",
    zh: "长对话自动换窗与历史压缩",
    en: "Long Conversation History Compaction",
    descZh: "对话接近上下文上限时，自动将早期历史压缩为章节摘要与记忆账本，在全新上下文窗口中继续工作。",
    group: "core",
    category: "context",
  },
  {
    key: "enable_claude_in_turn_handoff",
    zh: "Claude 回合内自动换窗",
    en: "Claude In-turn Handoff",
    descZh: "在启用历史压缩且当前 Claude 通道支持时，长任务可在工具调用间隙完成换窗并无缝续跑。",
    group: "core",
    category: "context",
  },
  {
    key: "enable_rewind_squash",
    zh: "检查点回退与中间步骤折叠",
    en: "Rewind-Squash Compaction",
    descZh: "在后端支持时，将已完成任务检查点之间的试错过程折叠为精简摘要，节省上下文空间。",
    group: "core",
    category: "context",
  },
  {
    key: "enable_rationale",
    zh: "回合结束后清掉旧的思考内容",
    en: "Strip Outdated Thinking",
    descZh: "在后端支持时，不再把已结束的旧思考带入后续回合；工具调用理由始终选填。",
    group: "core",
    category: "context",
  },
  {
    key: "enable_thinking_tail_strip",
    zh: "空闲边界剥离尾部历史思考",
    en: "Idle Thinking Tail Strip",
    descZh: "在回合结束且通道允许时，清理上下文尾部的历史思考块以减少后续输入占用。",
    group: "core",
    category: "context",
  },
  {
    key: "enable_inline_notes",
    zh: "正文要点自动记入账本",
    en: "Inline <note> Extraction",
    descZh: "自动提取回复正文中用 <note> 标记的关键约束与结论并存入跨换窗账本，自动跳过代码块内文本。",
    group: "core",
    category: "context",
  },

  // Tool surface and safety check
  {
    key: "enable_silent_preflight",
    zh: "文件写入静默语法预检",
    en: "Batch Silent Preflight",
    descZh: "在批量修改源码文件后自动执行轻量语法检查，提前拦截括号不匹配或语法错误。",
    group: "core",
    category: "tooling",
  },
  {
    key: "enable_tier2_preflight",
    zh: "二层编译与类型静默预检",
    en: "Tier-2 Compile & Typecheck Preflight",
    descZh: "开启语法预检后，进一步在写批次后执行增量类型/编译检查（如 tsc / cargo check），更早暴露编译错误。",
    group: "core",
    category: "tooling",
  },
  {
    key: "enable_bash_compress",
    zh: "成功命令长输出自动折叠",
    en: "Bash Exit-0 Log Compression",
    descZh: "对退出码为 0 的长命令日志进行精简折叠，减少上下文浪费；助手仍可在需要时请求完整输出。",
    group: "core",
    category: "tooling",
  },
  {
    key: "enable_browser",
    zh: "内置浏览器工具",
    en: "Browser Tool",
    descZh: "允许新建会话使用内置无头浏览器浏览与截图；不会改变已存在会话的权限。",
    group: "core",
    category: "tooling",
  },
  {
    key: "enable_chat_image_preview",
    zh: "聊天内图片与截图预览",
    en: "Chat Image Preview",
    descZh: "在对话时间线中展示工具截图缩略图，支持悬停预览与点击放大查看。",
    group: "core",
    category: "tooling",
  },

  // Routing and guard rails
  {
    key: "enable_anti_slump",
    zh: "轻量档防滑坡保护",
    en: "Anti-Slump Guard",
    descZh: "当轻量档（low）连续遭遇同类报错或陷入停滞时，自动请主力档子代理支援或临时升档。",
    group: "core",
    category: "routing",
  },
  {
    key: "soft_gate",
    zh: "无进展循环软提醒",
    en: "Dynamic Soft Gate",
    descZh: "检测到助手反复执行相似操作却缺少实质进展时，注入温和提示引导其改变策略。",
    group: "core",
    category: "routing",
  },
  {
    key: "enable_prefetch",
    zh: "回答前源码切片预取",
    en: "Smart Slice Prefetch",
    descZh: "在适合预取的问题上先自动检索相关代码片段，减少主模型反复查找文件的轮次。",
    group: "core",
    category: "routing",
  },

  // Subagents and usage
  {
    key: "enable_subagents",
    zh: "允许派发子代理与团队协作",
    en: "Enable Subagents",
    descZh: "允许主会话派发并行子代理或 Ultra 协作团队；也可针对单个会话在下方单独覆盖。",
    group: "core",
    category: "subagents",
  },
  {
    key: "enable_turn_quota",
    zh: "按回合记录订阅额度变化",
    en: "Per-turn Subscription Quota",
    descZh: "在每次对话回合前后采样账号订阅额度，便于追踪消耗；同账号其他会话的用量也可能并入差值。",
    group: "core",
    category: "subagents",
  },

  // Experiments
  {
    key: "agy_resident",
    zh: "AGY 后台常驻交互进程",
    en: "AGY Resident Interactive Mode",
    descZh: "让可复用的原生 AGY 会话共用后台常驻 AGY 交互进程，缩短首字延迟，异常时自动回退单次运行。",
    group: "experimental",
    category: "experimental",
  },
  {
    key: "agy_gateway",
    zh: "AGY 本地 Gemini 原生网关",
    en: "AGY Local Gemini Native Gateway",
    descZh: "AGY 改走本地 Gemini 原生网关，支持重放思考签名；网关失败会直接报错，不自动回退到 CLI。",
    group: "experimental",
    category: "experimental",
  },
  {
    key: "enable_mistake_notes",
    zh: "自动记错笔记",
    en: "Auto Mistake Notes",
    descZh:
      "全局生效（所有新旧会话、全通道通用）。助手在工具报错并自行验证修正后，自动记下简短避坑笔记，并在长对话换窗时带入新窗口；需开启「长对话自动换窗与历史压缩」。",
    group: "experimental",
    category: "experimental",
  },
  {
    key: "targeted_verify",
    zh: "写后定向测试验证工具",
    en: "Targeted Post-Write Verify",
    descZh: "向助手暴露定向 pytest 验证工具，便于在修改代码后精确验证指定用例并对比基线。",
    group: "experimental",
    category: "experimental",
  },
  {
    key: "trace_bundling",
    zh: "失败堆栈源码上下文抽取",
    en: "Failure Trace Context Bundling",
    descZh: "当命令失败输出可识别的错误堆栈时，自动附带出错行附近的工作区源码片段，减少重复读取。",
    group: "experimental",
    category: "experimental",
  },
  {
    key: "proof_carrying_patch",
    zh: "补丁与验证证据版本绑定",
    en: "Proof-Carrying Patch",
    descZh: "校验定向测试通过的证据是否仍与当前文件哈希一致，防止修改文件后误用过期测试结果。",
    group: "experimental",
    category: "experimental",
  },
  {
    key: "receipt_facts",
    zh: "工具执行事实摘要投影",
    en: "Fact-Backed Receipt Projection",
    descZh: "在受支持的命令返回中附加客观变更文件与验证覆盖事实摘要，并显式标出未知项。",
    group: "experimental",
    category: "experimental",
  },
  {
    key: "compact_edit_ack",
    zh: "精简文件写入回执",
    en: "Compact File Write Receipts",
    descZh: "向模型返回更简短的文件写入确认信息，同时完整保留内部变更快照与三向回退能力。",
    group: "experimental",
    category: "experimental",
  },
  {
    key: "object_object_hint",
    zh: "脚本对象序列化提示",
    en: "Object Stringification Hint",
    descZh: "当 run_code 输出反复出现 [object Object] 时，自动提醒助手使用 JSON.stringify 输出结构化结果。",
    group: "experimental",
    category: "experimental",
  },
  {
    key: "edit_by_string",
    zh: "按唯一原文匹配编辑",
    en: "Edit by String",
    descZh: "允许助手直接按唯一匹配的原文片段定位替换（无需行号或版本校验参数）。",
    group: "experimental",
    category: "experimental",
  },
];

export const TIER_ORDER: Tier[] = ["low", "med", "high", "xhigh"];

export const ULTRA_ROLES: ReadonlyArray<[UltraRole, string]> = [
  ["main", "主会话"],
  ["lead", "组长"],
  ["one_shot", "一次性成员"],
  ["resident", "驻留成员"],
  ["review", "审查"],
];
