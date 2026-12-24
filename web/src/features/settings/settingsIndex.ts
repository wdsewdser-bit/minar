import { FEATURE_FLAGS_META, type FeatureFlagMeta } from "../../settingsCore.ts";

export type SettingsSection =
  "features" | "tiers" | "decision" | "providers" | "mcp" | "devices" | "appearance" | "advanced";

interface SectionInfo {
  /** Other views open a section by its id. */
  id: SettingsSection;
  title: string;
  lead: string;
  /** Listed after the others, under a heading of its own. */
  advanced?: true;
  /** What the search shows for the section as a whole. */
  contents: string;
  /** More words that find it. */
  words: string;
}

/** In the order of the navigation. */
export const SETTINGS_SECTIONS: readonly SectionInfo[] = [
  {
    id: "features",
    title: "预设",
    lead: "一键选择工作模式预设，并实时查看磁盘、数据库与热更新健康状态。",
    contents: "工作模式预设（节省上下文 / 均衡 / 原生经典）",
    words: "preset ultra_saver balanced vanilla 预设 磁盘 健康",
  },
  {
    id: "tiers",
    title: "模型与档位",
    lead: "管理共享模型池、四档位主备模型绑定与 Ultra 协作角色默认档位。",
    contents: "共享模型池与四档位绑定（low / med / high / xhigh）",
    words: "model pool tier ultra 模型 档位 输出上限",
  },
  {
    id: "providers",
    title: "供应商与账户",
    lead: "连接模型供应商、管理订阅登录与本机凭据。",
    contents: "供应商连接、ChatGPT 登录与 Claude 通道",
    words: "provider api key chatgpt claude 供应商 密钥 账户",
  },
  {
    id: "devices",
    title: "设备与配对",
    lead: "查看本设备授权状态、生成手机配对码或撤销已配对设备。",
    contents: "设备配对二维码、授权范围与注销",
    words: "device pair qr logout 设备 配对 注销",
  },
  {
    id: "appearance",
    title: "外观与通用",
    lead: "实时预览曜石暗 / 暖炭暗 / 纸白亮三套主题、强调色与本机消息偏好。",
    contents: "三套主题（曜石暗 / 暖炭暗 / 纸白亮）、强调色与通知",
    words: "theme accent dark light charcoal notify draft 主题 外观 通知 草稿",
  },
  {
    id: "advanced",
    title: "功能与上下文",
    lead: "按类别微调上下文上限、换窗阈值、图片留存、安全预检、防滑坡、子代理、缓存保活与实验开关。",
    advanced: true,
    contents: "上下文上限、换窗阈值、图片留存与提示缓存保活",
    words: "context window handoff image_ttl_turns cache keepalive 上下文 换窗 缓存 保活 预检",
  },
  {
    id: "decision",
    title: "自动化",
    lead: "统一管理定时自动化任务、订阅额度收尾唤醒、自动选档与提前停止续跑。",
    advanced: true,
    contents: "定时自动化任务、额度收尾唤醒与自动选档",
    words: "automation schedule cron interval quota decision 定时 自动化 额度 续跑 选档",
  },
  {
    id: "mcp",
    title: "MCP 服务器",
    lead: "连接外部 MCP 服务器并管理可用工具集。",
    advanced: true,
    contents: "外部 MCP 服务器与重连",
    words: "mcp server tools 服务器 工具",
  },
];

/** The rows of the section "advanced" that are not a feature flag, with more words that find them. */
const ROWS = {
  global_context_window: ["全局默认上下文上限", "context_window 256k 上下文上限"],
  default_max_output_tokens: ["全局默认最大输出上限", "default_max_output_tokens max_output 输出上限"],
  handoff_percent: ["换窗阈值", "软提醒 自动换窗 handoff_soft_remind_percent handoff_force_percent"],
  image_ttl_turns: ["图片跨窗留存轮数", "image_ttl_turns 图片 TTL"],
  tool_surface_mode: ["工具面模式", "tool_surface_mode compact_2 classic_tools run_code"],
  anti_slump_mode: ["防滑坡接手方式", "防滑坡模式 anti_slump_mode subagent borrow"],
  session_subagents: ["当前会话允许子代理", "enable_subagents"],
  cache_keepalive: ["提示缓存保活", "cache keepalive TTL 空闲保活"],
} as const;
export type SettingsRowId = keyof typeof ROWS;

const contains = (query: string, ...texts: string[]) =>
  texts.join(" ").toLowerCase().includes(query.trim().toLowerCase());

/** Whether the search leaves a row on the page. An empty query leaves all of them. */
export const showsRow = (query: string, row: SettingsRowId) => contains(query, ...ROWS[row]);
export const showsFlag = (query: string, flag: FeatureFlagMeta) =>
  contains(query, flag.zh, flag.en, flag.descZh, flag.key);

export interface SettingsHit {
  section: SettingsSection;
  label: string;
  sub: string;
}

const MAX_HITS = 8;

/** The places in the settings that a query finds, whole sections first. */
export function searchSettings(query: string): SettingsHit[] {
  if (!query.trim()) return [];
  const advanced = (label: string): SettingsHit => ({ section: "advanced", label, sub: "功能与上下文" });
  return [
    ...SETTINGS_SECTIONS.filter((section) => contains(query, section.contents, section.words)).map((section) => ({
      section: section.id,
      label: section.contents,
      sub: section.title,
    })),
    ...Object.values(ROWS)
      .filter((texts) => contains(query, ...texts))
      .map(([title]) => advanced(title)),
    ...FEATURE_FLAGS_META.filter((flag) => showsFlag(query, flag)).map((flag) => advanced(flag.zh)),
  ].slice(0, MAX_HITS);
}
