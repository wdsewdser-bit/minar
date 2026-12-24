import type { ModelPoolItem, ThinkingLevel, TierBindingTarget } from "./types.ts";
export interface ProviderModelCapability {
  supports_effort?: boolean;
  effort_levels?: string[];
  adaptive?: boolean;
  supports_vision?: boolean;
  display_name?: string;
  context_window?: number;
  default_cache_ttl_secs?: number;
  default_thinking?: ThinkingLevel;
  native_persistent?: boolean;
  effort_variants?: Partial<Record<ThinkingLevel, string>>;
  model_aliases?: string[];
}
export interface ProviderStatus {
  key_source?: "direct" | "env" | null;
  provider_id: string;
  kind: string;
  base_url: string;
  api_key_env: string;
  models_supplemental?: string[];
  custom_models?: string[];
  discover_models?: boolean;
  extra_body?: Record<string, unknown>;
  model_extra_body?: Record<string, unknown>;
  thinking_capabilities?: Record<string, ProviderModelCapability>;
  folded_models?: string[];
  resolved_model_capabilities?: Record<string, ProviderModelCapability>;
  models: string[];
  available: boolean;
  reason: string;
  checked_at_ms: number | null;
  connectivity?: "unchecked" | "reachable" | "unreachable";
  conversation_status?: "unverified" | "checking" | "unknown" | "ready" | "auth_invalid" | "unavailable";
  last_error?: string | null;
  models_source: string;
  models_error?: string | null;
  key_set: boolean;
  account?: string | null;
}
export function providerAvailability(p: ProviderStatus | undefined): "ready" | "checking" | "unknown" | "unavailable" {
  if (!p) return "unknown";
  if (p.available) return "ready";
  if (p.conversation_status === "unknown") return "unknown";
  // Old backends use a null timestamp for a still-running check.
  return p.conversation_status === "checking" || p.checked_at_ms === null ? "checking" : "unavailable";
}
export const unavailableProviderLabel = (p: ProviderStatus): string => {
  const availability = providerAvailability(p);
  return availability === "checking" ? "检测中" : availability === "unknown" ? "未确认" : "不可用";
};

const ALL_LEVELS: ThinkingLevel[] = ["off", "low", "medium", "high", "xhigh", "max"];
// Offer Max wherever the model exposes XHigh; the wire adapter falls back when needed.
function withMax(levels: ThinkingLevel[]): ThinkingLevel[] {
  return levels.includes("xhigh") && !levels.includes("max") ? [...levels, "max"] : levels;
}
export const family = (model: string) => model.replace(/-(off|low|medium|high|xhigh|max)$/, "");
function splitVariant(model: string): [string, ThinkingLevel] | null {
  const m = model.match(/^(.*)-(off|low|medium|high|xhigh|max)$/);
  return m && m[1] ? [m[1], m[2] as ThinkingLevel] : null;
}
function shouldFoldGroup(kind: string | undefined, variants: Set<ThinkingLevel>): boolean {
  if (variants.size === 0) return false;
  if (kind === "agy") return true;
  return variants.size >= 2 && (variants.has("medium") || variants.has("high"));
}
export function foldProviderModels(models: string[], kind?: string): string[] {
  const groups = new Map<string, Set<ThinkingLevel>>();
  for (const m of models) {
    const split = splitVariant(m);
    if (!split) continue;
    const set = groups.get(split[0]) ?? new Set<ThinkingLevel>();
    set.add(split[1]);
    groups.set(split[0], set);
  }
  const out: string[] = [];
  const seen = new Set<string>();
  for (const m of models) {
    const split = splitVariant(m);
    const id = split && shouldFoldGroup(kind, groups.get(split[0])!) ? split[0] : m;
    if (!seen.has(id)) {
      seen.add(id);
      out.push(id);
    }
  }
  return out;
}
export function findPoolItem(
  pool: ModelPoolItem[] | undefined,
  providerId: string | undefined,
  modelId: string,
): ModelPoolItem | undefined {
  if (!pool?.length || !modelId) return undefined;
  const base = family(modelId);
  return (
    pool.find((m) => (!providerId || m.provider_id === providerId) && m.model_id === modelId) ??
    pool.find((m) => (!providerId || m.provider_id === providerId) && m.model_id === base) ??
    (providerId ? undefined : pool.find((m) => m.model_id === modelId || m.model_id === base))
  );
}
export function modelChoices(p?: ProviderStatus, showSonnet = false): string[] {
  const models = p?.folded_models ?? foldProviderModels(p?.models ?? [], p?.kind);
  const version = (id: string) => id.match(/^claude-(fable|opus|haiku|sonnet)-(\d+)-(\d+)$/);
  return models
    .filter((m) => showSonnet || !p?.kind.startsWith("claude") || !/sonnet/i.test(m))
    .filter((id) => {
      const current = version(id);
      if (!current) return true;
      return !models.some((other) => {
        const next = version(other);
        return (
          next?.[1] === current[1] && (+next[2] > +current[2] || (+next[2] === +current[2] && +next[3] > +current[3]))
        );
      });
    });
}
export function modelOptionLabel(id: string, p?: ProviderStatus, pool?: ModelPoolItem[]): string {
  return (
    modelLabel(id, pool, p?.provider_id, p) +
    (p?.models_supplemental?.includes(id) ? " · 列表未收录，按已知可用加入" : "")
  );
}
function resolvedCapability(p: ProviderStatus | undefined, id: string): ProviderModelCapability | undefined {
  const map = p?.resolved_model_capabilities;
  return (
    map?.[id] ??
    Object.values(map ?? {}).find(
      (cap) => cap.model_aliases?.includes(id) || Object.values(cap.effort_variants ?? {}).includes(id),
    )
  );
}
export function modelLabel(id: string, pool?: ModelPoolItem[], providerId?: string, p?: ProviderStatus): string {
  const fromPool = findPoolItem(pool, providerId, id)?.display_name;
  if (fromPool) return fromPool;
  const fromProvider =
    resolvedCapability(p, id)?.display_name ??
    p?.thinking_capabilities?.[id]?.display_name ??
    p?.thinking_capabilities?.[family(id)]?.display_name;
  if (fromProvider) return fromProvider;
  const match = id.match(/^claude-(fable|opus|haiku|sonnet)-(\d+)-(\d+)(.*)$/);
  return match ? match[1][0].toUpperCase() + match[1].slice(1) + " " + match[2] + "." + match[3] + " (" + id + ")" : id;
}
export function modelMismatch(selected?: string, actual?: string): boolean {
  if (!selected || !actual) return false;
  if (selected === actual) return false;
  // Folded base models (e.g. gemini-4-neon) resolve to effort-suffixed wire IDs (gemini-4-neon-high).
  if (selected === family(actual)) return false;
  // Old replay may contain only a Claude short name, not its resolved model ID.
  const actualFamily = actual.match(/^claude-(fable|opus|haiku|sonnet)-[0-9]/);
  return selected !== actualFamily?.[1];
}
export function modelVisionSupport(
  p: ProviderStatus | undefined,
  model: string,
  pool?: ModelPoolItem[],
): boolean | undefined {
  const item = findPoolItem(pool, p?.provider_id, model);
  if (item) return item.supports_vision;
  const cap =
    resolvedCapability(p, model) ?? p?.thinking_capabilities?.[model] ?? p?.thinking_capabilities?.[family(model)];
  if (cap?.supports_vision !== undefined) return cap.supports_vision;
  return undefined;
}
export function autoThinkingReason(
  p: ProviderStatus | undefined,
  model: string,
  pool?: ModelPoolItem[],
): string | null {
  if (!p?.available) return "供应商不可用";
  if (p.kind === "agy") return "AGY 当前协议不能独立调强度而保持模型不变";
  if (p.kind === "claude" || p.kind === "claude-bridge")
    return p.thinking_capabilities?.[model]?.supports_effort === true
      ? null
      : "SDK 未确认当前模型支持 effort，请重新检测";
  return thinkingChoices(p, model, pool).length > 1 ? null : "当前模型不支持可调思考强度";
}
export function thinkingChoices(p: ProviderStatus | undefined, model: string, pool?: ModelPoolItem[]): ThinkingLevel[] {
  // DeepSeek advertises sparse wire levels, but also accepts medium and disabled.
  if ((/deepseek/i.test(model) || p?.kind === "deepseek") && model !== "deepseek-reasoner") {
    return ["off", "low", "medium", "high", "max"];
  }
  const poolLevels = findPoolItem(pool, p?.provider_id, model)?.supported_thinking_levels;
  if (poolLevels && poolLevels.length > 0) return withMax(poolLevels.filter((level) => level !== "persistent"));
  const base = family(model);
  const capLevels =
    resolvedCapability(p, model)?.effort_levels ??
    p?.thinking_capabilities?.[model]?.effort_levels ??
    p?.thinking_capabilities?.[base]?.effort_levels;
  if (capLevels && capLevels.length > 0) {
    return withMax(ALL_LEVELS.filter((level) => capLevels.includes(level)));
  }
  if (p?.resolved_model_capabilities) return ["off"];
  // Compatibility for older servers without resolved capability data.
  if (p?.kind === "agy") return withMax(ALL_LEVELS.filter((t) => p.models.includes(base + "-" + t)));
  if (p?.models?.length) {
    const folded = foldProviderModels(p.models, p.kind);
    if (folded.includes(base) && !p.models.includes(base)) {
      const variants = ALL_LEVELS.filter((t) => p.models.includes(base + "-" + t));
      if (variants.length > 0) return withMax(variants);
    }
  }
  if (model === "deepseek-reasoner") return ["high"];
  if (p?.kind.startsWith("claude") || p?.kind === "anthropic")
    return /opus|fable/.test(model) ? [...ALL_LEVELS] : ["off", "low", "medium", "high"];
  return /gpt-[56]|o[134]/.test(model) ? [...ALL_LEVELS] : ["off"];
}
// Native Persistent is a distinct session-only opt-in, never an automatic effort
// or a tier default. Neither a model name nor a third-party catalogue suffices.
export function sessionThinkingChoices(
  p: ProviderStatus | undefined,
  model: string,
  pool?: ModelPoolItem[],
): ThinkingLevel[] {
  const ordinary = thinkingChoices(p, model, pool);
  return p?.provider_id === "chatgpt" &&
    p.kind === "chatgpt" &&
    p.available &&
    model === "gpt-6.3-astra" &&
    p.thinking_capabilities?.[model]?.native_persistent === true
    ? [...ordinary, "persistent"]
    : ordinary;
}
// Project an old saved wire ID for display without mutating the saved selection.
export function displayTarget(t: TierBindingTarget, p?: ProviderStatus): TierBindingTarget {
  if (p?.resolved_model_capabilities) {
    if (p.resolved_model_capabilities[t.model_id]) return t;
    for (const [id, cap] of Object.entries(p.resolved_model_capabilities)) {
      const level = ALL_LEVELS.find((l) => cap.effort_variants?.[l] === t.model_id);
      if (level) return { ...t, model_id: id, default_thinking: p.kind === "agy" ? t.default_thinking : level };
    }
    return t;
  }
  const base = family(t.model_id);
  return p && modelChoices(p).includes(base) ? { ...t, model_id: base } : t;
}
export function normalizeTarget(t: TierBindingTarget, p?: ProviderStatus, pool?: ModelPoolItem[]): TierBindingTarget {
  const display = displayTarget(t, p);
  const model = display.model_id;
  const cap = resolvedCapability(p, model);
  const levels = thinkingChoices(p, model, pool);
  const defaultLevel = findPoolItem(pool, p?.provider_id, model)?.default_thinking ?? cap?.default_thinking;
  const level = display.default_thinking;
  const highest =
    level === "max" ? [...ALL_LEVELS].reverse().find((candidate) => levels.includes(candidate)) : undefined;
  const fallback = highest ?? (defaultLevel && levels.includes(defaultLevel) ? defaultLevel : (levels[0] ?? "off"));
  return { ...t, model_id: model, default_thinking: levels.includes(level) ? level : fallback };
}
/** 记住的档位在目标模型上可用就沿用，否则保持归一化结果 / Reuse a remembered level when the target offers it. */
export function restoreThinking(
  t: TierBindingTarget,
  remembered: string | undefined,
  p?: ProviderStatus,
  pool?: ModelPoolItem[],
): TierBindingTarget {
  if (!remembered || remembered === t.default_thinking) return t;
  const candidate = normalizeTarget({ ...t, default_thinking: remembered as ThinkingLevel }, p, pool);
  return candidate.default_thinking === remembered ? candidate : t;
}
/** 已归档会话不能发送：发送前的本地提示和服务端拒绝用同一句话 / One wording for the local pre-check and the server's rejection. */
export const ARCHIVED_SEND_HINT = "会话已归档，请先取消归档再发送";
/** 给出可操作说明；原始信息只在折叠详情中显示 / Actionable summaries; raw diagnostics stay collapsed. */
export function explainError(raw: string): string {
  // 交互式通道的 PTY_* 错误自带可操作的说明，不能归成网络超时 / PTY_* errors carry actionable text; never report them as network timeouts.
  const pty = raw.match(/\[(PTY_[A-Z_]+)\]\s*([\s\S]*)/);
  if (pty) {
    if (pty[1] === "PTY_WORKSPACE_UNTRUSTED") {
      const dir = pty[2].split("Directory: ")[1]?.trim();
      return `交互式 CLI 尚未信任此目录${dir ? `（${dir}）` : ""}。请在该目录打开 PowerShell，运行 $env:CLAUDE_CONFIG_DIR = Join-Path $env:USERPROFILE ".harness/claude-cli"; claude，亲自确认信任后重试`;
    }
    return `交互式 Claude CLI：${pty[2].trim() || pty[1]}`;
  }
  if (/^(?:error|unknown error|failed|backend request failed|internal_error)$/i.test(raw.trim()))
    return "服务端未提供具体原因，请检查供应商状态并先核对工具执行记录。";
  if (/^TURN_PERSIST_SKIPPED/.test(raw)) return "这一轮没存进数据库，只留在当前进程里；服务重启后模型会忘记这一轮";
  if (/capability unsupported: provider:/i.test(raw)) return "此模型通道当前不可用，请重新检测供应商或选择其他模型";
  if (/NOTHING_TO_REVERT/.test(raw)) return "没有可回退的内容";
  if (/NOTHING_TO_UNDO/.test(raw)) return "没有可撤销的回退（发出新消息后不能再撤销）";
  if (/reasoning_extraction|safeguards flagged/i.test(raw))
    return "所选模型拒绝了后续请求（安全策略），不是发送或网络超时；可在新会话重述请求";
  if (/AGY_TIMEOUT/.test(raw)) return "AGY 响应超时，回合已失败，可以重试";
  if (/^AGY 回合已提交/.test(raw)) return raw;
  if (/FILE_REVERT_EXEC_REQUIRED|session\.revert.*FORBIDDEN/.test(raw))
    return "当前设备没有文件恢复（exec）权限。请在电脑本机通过管理员登录链接或主密钥登录后再回退文件；普通配对码不授予此权限";
  if (/FORBIDDEN/.test(raw)) return "当前设备没有执行此操作所需的权限，请使用有相应权限的电脑本机管理员登录";
  if (/WORKSPACE_PATH_INVALID/.test(raw)) return "工作目录不存在或不是有效文件夹，请检查路径后重试";
  if (/SESSION_ARCHIVED/.test(raw)) return ARCHIVED_SEND_HINT;
  if (/SESSION_BUSY|\bBUSY\b/.test(raw)) return "会话仍在运行或收尾，请先停止并等待完成后重试";
  if (/REVISION_CONFLICT/.test(raw)) return "会话刚有更新，请等待同步后重试；不要重复发送";
  if (/密钥无效或过期/.test(raw)) return raw;
  if (/主供应商.*备用/.test(raw)) return raw;
  if (/REWIND_RECOVERED|Squash.*prefix|Squash.*上下文/.test(raw))
    return "回退上下文已恢复，已新开后端会话，可以继续对话";
  if (/key missing|missing key|auth required|401|缺密钥|未登录/i.test(raw))
    return "后端尚未登录或缺少密钥，请到供应商 / 账户重新检测并按指引配置";
  if (/UNSAFE_REWIND|WHITELIST/.test(raw)) return "无法使用这个回退点，请选择其他检查点或新建会话";
  if (/CAPABILITY_UNSUPPORTED|METHOD_NOT_FOUND/.test(raw)) return "此操作暂不可用，请重新检测供应商并检查设置";
  if (/\b(?:overloaded_error|HTTP\s+529)\b/i.test(raw)) return "供应商暂时过载，请稍后重试";
  if (/\binsufficient[ _-]quota\b/i.test(raw))
    return "供应商余额不足或达到计费上限，请检查供应商账户的余额和计费设置后重试";
  if (
    /\b(?:usage[ _-]limit|out of usage credits|quota[ _-]exceeded|resource_exhausted|rate[ _-]limit(?:ed)?(?:_error)?|too many requests|429)\b|hit your[^\r\n]*?\bhour limit\b/i.test(
      raw,
    )
  ) {
    const reset = raw
      .match(/\bresets?\s+(?:at\s+|on\s+|in\s+)?[^·;\r\n"}]+/i)?.[0]
      .trim()
      .replace(/[,.]$/, "");
    return "供应商额度已用尽或达到请求限流，请等待额度恢复后重试" + (reset ? ": " + reset : "");
  }
  if (/WebSocket|connect|transport|timeout|网络/i.test(raw)) return "连接中断或超时，请检查网络和供应商状态后重试";
  if (/中断|cancel|interrupt|user_stop/i.test(raw)) return "已中断";
  const first =
    raw
      .split(/\r?\n/)
      .find((l) => l.trim())
      ?.trim() ?? "";
  if (!first) return "后端提示：请检查供应商状态；必要时重试";
  return first.length > 200 ? first.slice(0, 200) + "…" : first;
}
