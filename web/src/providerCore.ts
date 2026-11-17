import type { ThinkingLevel, TierBindingTarget } from "./types.ts";
export interface ProviderStatus {
  provider_id: string; kind: string; base_url: string; api_key_env: string;
  models_supplemental?: string[];
  thinking_capabilities?:Record<string,{supports_effort?:boolean;effort_levels?:string[];adaptive?:boolean}>;
  models: string[]; available: boolean; reason: string; checked_at_ms: number | null;
  connectivity?: "unchecked" | "reachable" | "unreachable";
  conversation_status?: "unverified" | "ready" | "auth_invalid" | "unavailable";
  last_error?: string | null;
  models_source: string; models_error?: string | null; key_set: boolean; account?: string | null;
}
export const family = (model: string) => model.replace(/-(off|low|medium|high|xhigh)$/, "");
export function modelChoices(p?: ProviderStatus, showSonnet=false): string[] {
  const models=[...new Set((p?.models ?? []).map(m => p?.kind === "agy" ? family(m) : m))];
  const version=(id:string)=>id.match(/^claude-(fable|opus|haiku|sonnet)-(\d+)-(\d+)$/);
  return models.filter(m=>showSonnet || !p?.kind.startsWith("claude") || !/sonnet/i.test(m)).filter(id=>{
    const current=version(id);if(!current)return true;
    return !models.some(other=>{const next=version(other);return next?.[1]===current[1] && (+next[2]>+current[2] || (+next[2]===+current[2] && +next[3]>+current[3]));});
  });
}
export function modelOptionLabel(id:string,p?:ProviderStatus):string {
  return modelLabel(id)+(p?.models_supplemental?.includes(id)?" · 列表未收录，按已知可用加入":"");
}
export function modelLabel(id: string): string {
  const match=id.match(/^claude-(fable|opus|haiku|sonnet)-(\d+)-(\d+)(.*)$/);
  return match ? match[1][0].toUpperCase()+match[1].slice(1)+" "+match[2]+"."+match[3]+" ("+id+")" : id;
}
export function modelMismatch(selected?: string, actual?: string): boolean {
  if (!selected || !actual) return false;
  const aliases:Record<string,string>={haiku:"claude-haiku-5-5",opus:"claude-opus-5-5",sonnet:"claude-sonnet-5-5",fable:"claude-fable-5-2"};
  return (aliases[selected]??selected)!==actual;
}
export function autoThinkingReason(p:ProviderStatus|undefined,model:string):string|null {
 if(!p?.available)return "供应商不可用";
 if(p.kind==="agy")return "AGY 当前协议不能独立调强度而保持模型不变";
 if(p.kind==="claude"||p.kind==="claude-bridge")return p.thinking_capabilities?.[model]?.supports_effort===true?null:"SDK 未确认当前模型支持 effort，请重新检测";
 return thinkingChoices(p,model).length>1?null:"当前模型不支持可调思考强度";
}
export function thinkingChoices(p: ProviderStatus | undefined, model: string): ThinkingLevel[] {
  if (p?.kind === "chatgpt") return (["off","low","medium","high","xhigh"] as ThinkingLevel[]).filter(level => p.thinking_capabilities?.[model]?.effort_levels?.includes(level));
  if (p?.kind === "agy") return (["off","low","medium","high","xhigh"] as ThinkingLevel[]).filter(t => p.models.includes(family(model) + "-" + t));
  if (/deepseek/i.test(model)) return ["off", "high"];
  if (p?.kind.startsWith("claude") || p?.kind === "anthropic") return /opus/.test(model) ? ["off","low","medium","high","xhigh"] : ["off","low","medium","high"];
  return /gpt-[56]|o[134]/.test(model) ? ["off","low","medium","high","xhigh"] : ["off"];
}
export function normalizeTarget(t: TierBindingTarget, p?: ProviderStatus): TierBindingTarget {
  const model = p?.kind === "agy" ? family(t.model_id) : t.model_id;
  const levels = thinkingChoices(p, model);
  return {...t, model_id:model, default_thinking:levels.includes(t.default_thinking) ? t.default_thinking : levels[0] ?? "off"};
}
/** 给出可操作说明；原始信息只在折叠详情中显示 / Actionable summaries; raw diagnostics stay collapsed. */
export function explainError(raw: string): string {
  if (/NOTHING_TO_REVERT/.test(raw)) return "没有可回退的内容 / Nothing to revert.";
  if (/reasoning_extraction|safeguards flagged/i.test(raw)) return "所选模型拒绝了后续请求（安全策略），不是发送或网络超时；可在新会话重述请求 / The selected model refused a later request; this is not a send/network timeout.";
  if (/AGY_TIMEOUT/.test(raw)) return "AGY 响应超时，回合已失败，可以重试 / AGY timed out; the run failed and can be retried.";
  if (/^AGY 回合已提交/.test(raw)) return raw;
  if (/FILE_REVERT_EXEC_REQUIRED|session\.revert.*FORBIDDEN/.test(raw)) return "当前设备没有文件恢复（exec）权限。请在电脑本机通过管理员登录链接或主密钥登录后再回退文件；普通配对码不授予此权限 / File restore requires exec; use local administrator login, not a phone pairing code.";
  if (/FORBIDDEN/.test(raw)) return "当前设备没有执行此操作所需的权限，请使用有相应权限的电脑本机管理员登录 / This device lacks permission; use an authorized local administrator login.";
  if (/WORKSPACE_PATH_INVALID/.test(raw)) return "工作目录不存在或不是有效文件夹，请检查路径后重试";
  if (/SESSION_BUSY|\bBUSY\b/.test(raw)) return "会话仍在运行或收尾，请先停止并等待完成后重试 / Stop the run and wait for finalization before retrying.";
  if (/REVISION_CONFLICT/.test(raw)) return "会话刚有更新，请等待同步后重试；不要重复发送 / Session changed; wait for synchronization and retry.";
  if (/密钥无效或过期/.test(raw)) return raw;
  if (/主供应商.*备用/.test(raw)) return raw;
  if (/REWIND_RECOVERED|Squash.*prefix|Squash.*上下文/.test(raw)) return "回退上下文已恢复，已新开后端会话，可以继续对话 / Context recovered in a new backend conversation.";
  if (/key missing|missing key|auth required|401|缺密钥|未登录/i.test(raw)) return "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置 / Check provider login and key configuration.";
  if (/UNSAFE_REWIND|WHITELIST/.test(raw)) return "无法使用这个回退点，请选择其他检查点或新建会话 / Choose another checkpoint or start a new conversation.";
  if (/CAPABILITY_UNSUPPORTED|METHOD_NOT_FOUND/.test(raw)) return "此操作暂不可用，请重新检测供应商并检查设置 / Recheck provider capabilities and settings.";
  if (/WebSocket|connect|transport|timeout|网络/i.test(raw)) return "连接中断或超时，请检查网络和供应商状态后重试 / Check connectivity and retry.";
  if (/中断|cancel|interrupt|user_stop/i.test(raw)) return "已中断 / Interrupted";
  const first = raw.split(/\r?\n/).find((l) => l.trim())?.trim() ?? "";
  if (!first) return "后端提示：请检查供应商状态；必要时重试 / Check provider status and retry if needed.";
  return first.length > 200 ? first.slice(0, 200) + "…" : first;
}
