import { For, Show, createEffect, createMemo, createResource, createSignal, onCleanup, onMount, type JSX } from "solid-js";
import { ChatGptLogin, type ChatGptAction } from "./ChatGptLogin.tsx";
import { ModelChoice, thinkingLabel } from "./ModelChoice.tsx";
import { DecisionSection } from "./DecisionSettings.tsx";
import { ClaudeChannelSettings, createChannelDraft, type ClaudeChannel } from "./ClaudeChannelSettings.tsx";
import { CacheKeepaliveSettings, createKeepaliveDraft } from "./CacheKeepaliveSettings.tsx";
import { QuotaAutomationSettings, createQuotaDraft, type QuotaAutomationConfig } from "./QuotaAutomationSettings.tsx";
import { McpSettings, createMcpDraft } from "./McpSettings.tsx";
import type { McpConfig, McpStateResponse } from "./mcpCore.ts";
import type { CacheKeepaliveConfig } from "./cacheKeepaliveCore.ts";
import { ProvidersSection } from "./Providers.tsx";
import { createFieldDrafts } from "./settingsDraft.ts";
import { ModelPoolDropdown } from "./ModelPool.tsx";
import { Devices, type DevicesProps } from "./Devices.tsx";
import { decisionPatch, type DecisionSettings as DecisionConfig } from "./decisionCore.ts";
import type { ProviderStatus } from "./providerCore.ts";
import type { ProviderSave } from "./settingsSave.ts";
import { isMethodUnsupported } from "./state.tsx";
import { describeScopes } from "./pairingCore.ts";
import { ACCENTS, accentPref, notifyPref, previewAppearance, setAccentPref, setNotifyPref, setShowTimePref, setThemePref, showTimePref, themePref, type ThemePref } from "./prefs.ts";
import {
  FEATURE_FLAGS_META,
  PRESET_META,
  TIER_LABELS,
  TIER_ORDER,
  ULTRA_ROLES,
  setUltraRoleTier,
  applyPreset,
  buildTierSetParams,
  detectPreset,
  normalizeFeatures,
  updateTierBinding,
} from "./settingsCore.ts";
import {
  featureSaveRequest,
  runSaveItems, saveWithSecret, saveSetting,
  sameBinding,
  summarizeSave,
  type SaveItem,
  type SaveResult,
} from "./settingsSave.ts";
import { parseContextWindowInput } from "./turnCore.ts";
import type { AutoMakefunSettings, FeaturePreset, HarnessFeatures, ModelListResponse, ModelPoolItem, ProviderDeleteResult, Tier, TierBindingInfo, TierBindingTarget, UltraDefaultTiers } from "./types.ts";
import { Icon, Select, Toggle } from "./ui.tsx";

export type SettingsSection = "features" | "tiers" | "decision" | "providers" | "mcp" | "devices" | "appearance" | "advanced";
/**
 * 两层：基础层只放预设、模型、服务商、设备和外观；其余进“高级”。分区 id 不变，深链（openSettings("tiers") 等）照旧可用 /
 * Two tiers: the basic tier holds presets, models, providers, devices and appearance; everything else is advanced.
 */
export const SETTINGS_SECTIONS: Array<[SettingsSection, string]> = [
  ["features", "预设"],
  ["tiers", "模型与档位"],
  ["providers", "供应商与账户"],
  ["devices", "设备与配对"],
  ["appearance", "外观与通用"],
  ["advanced", "功能与实验"],
  ["decision", "自动化"],
  ["mcp", "MCP 服务器"],
];
export const ADVANCED_SECTIONS: ReadonlySet<SettingsSection> = new Set<SettingsSection>(["advanced", "decision", "mcp"]);
export const isAdvancedSection = (section: SettingsSection) => ADVANCED_SECTIONS.has(section);

const SECTION_DESC: Record<SettingsSection, string> = {
  features: "选择一套预设；单项开关、上下文上限和实验功能在“高级 · 功能与实验”。",
  advanced: "按需要单独调整功能开关、上下文上限、保活和实验功能。",
  tiers: "管理可用模型、档位绑定和 Ultra 角色的默认档位。",
  decision: "设置自动选档、提前停止后的续跑和回答前的代码预取。",
  providers: "连接模型供应商，管理订阅登录和本机凭据。",
  mcp: "连接外部 MCP 服务器，让助手使用它们提供的工具。",
  devices: "查看当前连接、为手机配对或撤销已配对设备。",
  appearance: "主题和强调色可即时预览，保存后记住这台设备的偏好。",
};

export function SettingsNav(props: { section: SettingsSection; onSection: (section: SettingsSection) => void; mobile?: boolean }) {
  return (
    <nav
      class={props.mobile ? "settings-nav settings-nav-mobile" : "settings-nav"}
      aria-label="设置分区"
      ref={el => {
        if (!props.mobile) return;
        createEffect(() => {
          const current = el.querySelector<HTMLElement>(`[data-section="${props.section}"]`);
          if (!current || !el.clientWidth) return;
          const { left, right } = current.getBoundingClientRect();
          const bounds = el.getBoundingClientRect();
          if (left < bounds.left) el.scrollLeft += left - bounds.left - 8;
          else if (right > bounds.right) el.scrollLeft += right - bounds.right + 8;
        });
      }}
    >
      <For each={SETTINGS_SECTIONS}>{([id, label]) => (<>
        <Show when={id === "advanced"}><span class="nav-group-label" role="presentation">高级</span></Show>
        <button type="button" data-section={id} data-nav-tier={isAdvancedSection(id) ? "advanced" : "basic"} class={props.section === id ? "nav-item on" : "nav-item"} aria-current={props.section === id ? "page" : undefined} onClick={() => props.onSection(id)}>
          {label}
        </button>
      </>)}</For>
    </nav>
  );
}

const FLAG_DESC: Record<string, string> = {
  enable_browser: "让助手在新建会话中使用内置浏览器；不会改变已有会话的权限。",
  enable_chat_image_preview: "在聊天里显示工具截图缩略图，悬停预览，点击看大图。",
  enable_turn_quota: "记录回合前后的账号订阅额度；同一账号下其他会话的用量也可能计入。",
  enable_subagents: "允许主会话派发并行子代理与后台协作任务；单个会话可在下方覆盖。",
  enable_prefetch: "遇到适合预取的任务时，先找出相关代码，减少助手作答时自行查找的工作。",
  enable_rewind_squash: "在后端支持且符合条件时，用短摘要代替检查点之间的中间步骤。",
  enable_thinking_tail_strip: "在供应商和连接状态允许时，清理上一轮留在上下文末尾的思考。",
  enable_silent_preflight: "在涉及文件写入的批量操作等场景中提前检查，尽早发现问题。",
  enable_skeletal_handoff: "对话接近上下文上限时，用历史摘要在新的上下文中继续工作。",
  enable_claude_in_turn_handoff: "启用历史压缩且通道和回合符合条件时，Claude 可在工具批次之间压缩历史并继续。",
  enable_inline_notes: "把回复正文中标记的工作要点收进账本，跳过代码中的标签。",
  enable_anti_slump: "轻量档遇到符合条件的失败时，请子代理帮忙或为下一轮临时借用主力档。",
  enable_bash_compress: "折叠成功命令的长日志；助手仍可在调用时要求完整输出。",
  soft_gate: "助手在任务中反复尝试却没进展时，提醒它调整做法。",
  targeted_verify: "提供定向验证工具，助手可主动验证刚修改的部分。",
  trace_bundling: "给可识别的失败堆栈附上出错位置附近的代码。",
  proof_carrying_patch: "让助手检查验证证据是否对应文件的当前版本。",
  receipt_facts: "给受支持的工具结果补充可确认的事实，并标明未知项。",
  compact_edit_ack: "给助手看更简短的写入回执，保留内部变更记录和回滚能力。",
  object_object_hint: "日志反复出现 [object Object] 时，提示助手怎样正确输出对象。",
  edit_by_string: "助手可用唯一匹配的原文定位改动；不按行号编辑时可省略版本校验参数。",
  agy_resident: "让可复用的原生 AGY 会话共用后台常驻 AGY 交互进程，异常时回退到单次运行。",
  agy_gateway: "AGY 改走本地 Gemini 原生网关，可重放思考签名；网关失败会报错，不回退到 CLI。",
};

const PRESET_TITLE: Record<FeaturePreset, string> = {
  ultra_saver: "ultra_saver · compact_2",
  balanced: "balanced · classic_tools",
  vanilla_classic: "vanilla_classic · classic_tools",
};
const DECISION_LABELS: Partial<Record<keyof ReturnType<typeof decisionPatch>, string>> = {
  auto_tier: "自动决策", auto_tier_mode: "自动模式", auto_tier_shadow: "影子模式",
  tier_upgrade_threshold: "升档置信门槛", tier_downgrade_threshold: "降档置信门槛",
  tier_slump_protection_turns: "防滑坡保护轮数", tier_downgrade_confirmations: "降档保守策略",
  api_key_env: "环境变量名", prefetch_backend: "预取分流后端", prefetch_mode: "预取方式",
  prefetch_subagent_timeout_ms: "子代理超时", prefetch_threshold: "预取阈值",
  relevance_threshold: "文件相关性阈值", prefetch_auto_off_window: "净收益自动关统计窗口",
  early_stop: "提前停止时自动续跑一次", early_stop_threshold: "续跑阈值", early_stop_timeout_ms: "回合末决策超时",
  prefetch_next: "省钱预取第二阶段（开发）", prefetch_cost_gate: "净成本门槛（开发）",
};

type SessionExperimentFlags = {
  enable_mistake_notes?: boolean;
  enable_subagents?: boolean;
  enable_claude_in_turn_handoff?: boolean;
  enable_skeletal_handoff?: boolean;
};

export interface SettingsProps {
  sessionExperiment?: { id: string; title: string; editable: boolean };
  loadSessionExperiment?: (id: string) => Promise<SessionExperimentFlags>;
  saveSessionExperiment?: (id: string, patch: SessionExperimentFlags) => Promise<void>;
  loadClaudeChannel?: () => Promise<ClaudeChannel>;
  saveClaudeChannel?: (channel: ClaudeChannel) => Promise<ClaudeChannel>;
  loadCacheKeepalive?: () => Promise<CacheKeepaliveConfig>;
  saveCacheKeepalive?: (config: CacheKeepaliveConfig) => Promise<CacheKeepaliveConfig>;
  loadQuotaAutomation?: () => Promise<QuotaAutomationConfig>;
  saveQuotaAutomation?: (config: QuotaAutomationConfig) => Promise<QuotaAutomationConfig>;
  loadMcp?: () => Promise<McpStateResponse>;
  saveMcp?: (config: McpConfig) => Promise<McpStateResponse>;
  reconnectMcp?: (server?: string) => Promise<McpStateResponse>;
  section: SettingsSection;
  onSection: (s: SettingsSection) => void;
  chatgptAction?: ChatGptAction;
  loadDecision?: () => Promise<DecisionConfig>;
  saveDecision?: (config: Partial<DecisionConfig>, key?: string) => Promise<DecisionConfig>;
  tiers: TierBindingInfo[];
  autoMakefun?: AutoMakefunSettings;
  onSaveAutoMakefun?: (config: AutoMakefunSettings) => Promise<void>;
  ultraDefaultTiers?: UltraDefaultTiers;
  onSaveUltraDefaultTiers?: (tiers: UltraDefaultTiers) => Promise<void>;
  providers: ProviderStatus[];
  onRecheck: (id: string) => Promise<void>;
  onSaveProvider: (provider: ProviderSave) => Promise<string>;
  availableModels: ModelPoolItem[];
  /** 已启用的共享模型池（聊天栏与档位选择共用）/ Enabled shared model pool. */
  pool?: ModelPoolItem[];
  listModels?: () => Promise<ModelPoolItem[] | ModelListResponse>;
  setModelEnabled?: (providerId: string, modelId: string, enabled: boolean) => Promise<void>;
  setProviderContextWindow?: (providerId: string, contextWindow: number | null) => Promise<void>;
  setModelContextWindow?: (providerId: string, modelId: string, contextWindow: number | null) => Promise<void>;
  setModelMaxOutput?: (providerId: string, modelId: string, tokens: number | null) => Promise<void>;
  setGlobalMaxOutput?: (tokens: number | null) => Promise<void>;
  globalContextWindow?: number;
  onSaveGlobalContextWindow?: (tokens: number | null) => Promise<void>;
  deleteProvider?: (providerId: string, force: boolean) => Promise<ProviderDeleteResult>;
  deleteDecisionKey?: (keyId: string) => Promise<DecisionConfig>;
  features: HarnessFeatures;
  activePreset: FeaturePreset | null;
  advertisedMethods?: string[];
  unsupportedMethods: Record<string, boolean>;
  workspaceId?: string;
  loadProjectTiers?: (workspaceId: string) => Promise<TierBindingInfo[]>;
  onSaveTier: (scope: "machine" | "project", binding: TierBindingInfo, workspaceId?: string) => Promise<void>;
  onSaveFeatures: (req: { kind: "preset"; preset: FeaturePreset } | { kind: "patch"; patch: Partial<HarnessFeatures> }, next: HarnessFeatures) => Promise<void>;
  onDirtyChange?: (dirty: boolean) => void;
  devices: DevicesProps & { canManage: boolean; deviceId?: string; scopes: string[] };
  localDrafts?: { enabled: boolean; set: (enabled: boolean) => void };
  logout?: JSX.Element;
}

/** Drafts are collected into one explicit save, with per-item retry. */
export function Settings(props: SettingsProps) {
  const [sessionFlags, { mutate: setSessionFlags, refetch: refreshSessionFlags }] = createResource(
    () => props.section === "advanced" && props.loadSessionExperiment && props.sessionExperiment?.id,
    async (id) => {
      try { return { id, flags: await props.loadSessionExperiment!(id), error: false }; }
      catch { return { id, flags: undefined, error: true }; }
    },
  );
  const [experiment, setExperiment] = createSignal<SessionExperimentFlags>({});
  const experimentSession = createMemo(() => props.sessionExperiment?.id);
  createEffect(() => { experimentSession(); setExperiment({}); });
  const currentSessionFlags = () => {
    const value = sessionFlags();
    return !sessionFlags.loading && value?.id === props.sessionExperiment?.id && value?.flags
      ? { ...value.flags, ...experiment() } : undefined;
  };
  const changeSessionExperiment = (patch: SessionExperimentFlags) => {
    const next = { ...experiment(), ...patch };
    const saved = sessionFlags()?.flags;
    for (const key of Object.keys(next) as (keyof SessionExperimentFlags)[]) {
      if (next[key] === (saved?.[key] ?? (key === "enable_subagents"))) delete next[key];
    }
    setExperiment(next);
  };
  const [selectedScope, setScope] = createSignal<"machine" | "project">("machine");
  const scope = () => props.workspaceId ? selectedScope() : "machine";
  const [savedProjectTiers, setSavedProjectTiers] = createSignal<Record<string, Partial<Record<Tier, TierBindingInfo>>>>({});
  const [tierDrafts, setTierDrafts] = createSignal<Record<string, TierBindingInfo>>({});
  const [providersDirty, setProvidersDirty] = createSignal(false);
  const tierKey = (s: "machine" | "project", t: Tier) => `${s}:${t}`;
  const [makefunDraft, setMakefunDraft] = createSignal<AutoMakefunSettings>();
  const makefun = (): AutoMakefunSettings => makefunDraft() ?? props.autoMakefun ?? { enabled: false, limit: 3 };
  const makefunRoles = ["main", "subagent"] as const;
  type MakefunRole = typeof makefunRoles[number];
  const makefunTarget = (role: MakefunRole): TierBindingTarget => {
    const model = makefun()[`${role}_model`] ?? "";
    const slash = model.indexOf("/");
    const provider_id = slash < 0 ? "" : model.slice(0, slash);
    const model_id = model.slice(slash + 1);
    const item = props.availableModels.find(m => m.provider_id === provider_id && m.model_id === model_id);
    return { provider_id, model_id, default_thinking: makefun()[`${role}_effort`] ?? item?.default_thinking ?? "medium" };
  };
  const setMakefunTarget = (role: MakefunRole, target?: TierBindingTarget) => setMakefunDraft({
    ...makefun(),
    [`${role}_model`]: target ? target.provider_id + "/" + target.model_id : undefined,
    [`${role}_effort`]: target?.default_thinking,
  });
  const makefunDirty = () => !!makefunDraft() && (
    makefun().enabled !== props.autoMakefun?.enabled || makefun().limit !== props.autoMakefun?.limit ||
    (makefun().root?.trim() ?? "") !== (props.autoMakefun?.root ?? "") ||
    makefunRoles.some(role => makefun()[`${role}_model`] !== props.autoMakefun?.[`${role}_model`] ||
      makefun()[`${role}_effort`] !== props.autoMakefun?.[`${role}_effort`])
  );
  const makefunStatus = () => props.autoMakefun as (AutoMakefunSettings & {
    running: number; next_hour_ms: number; latest?: { id: string; title: string; at: number };
  }) | undefined;
  const makefunRoot = () => props.autoMakefun?.effective_root ?? props.autoMakefun?.root ?? "<HarnessHome>/makefun";
  const makefunPrompt = () => {
    const root = makefunRoot();
    const sep = root.includes("\\") ? "\\" : "/";
    return [root.replace(/[\\/]+$/, ""), ".auto", "prompt.md"].join(sep);
  };
  const makefunDisabled = () => saving() || featuresUnavailable() || !props.autoMakefun || !props.onSaveAutoMakefun;
  const [ultraDraft, setUltraDraft] = createSignal<UltraDefaultTiers>();
  const ultraTiers = () => ultraDraft() ?? props.ultraDefaultTiers;
  const ultraDirty = () => !!ultraDraft() && ULTRA_ROLES.some(([role]) => ultraDraft()![role] !== props.ultraDefaultTiers?.[role]);
  const [featureDraft, setFeatureDraft] = createSignal<HarnessFeatures | null>(null);
  const [presetDraft, setPresetDraft] = createSignal<FeaturePreset | null>(null);
  const [globalWindowInput, setGlobalWindowInput] = createSignal<string | null>(null);
  const [globalWindowError, setGlobalWindowError] = createSignal("");
  const [decisionSaved, setDecisionSaved] = createSignal<DecisionConfig>();
  const [decisionDraft, setDecisionDraft] = createSignal<DecisionConfig>();
  const [decisionKey, setDecisionKey] = createSignal("");
  const [decisionError, setDecisionError] = createSignal("");
  const [decisionBusy, setDecisionBusy] = createSignal(false);
  const [checkBusy, setCheckBusy] = createSignal("");
  const [checkError, setCheckError] = createSignal("");
  const [saving, setSaving] = createSignal(false);
  const [results, setResults] = createSignal<SaveResult[]>([]);
  const summary = () => summarizeSave(results());

  const [projectTierStatus, setProjectTierStatus] = createSignal<"loading" | "ready" | "error">("loading");
  const [projectTierRetry, retryProjectTiers] = createSignal(0);
  createEffect(() => {
    const workspaceId = props.workspaceId;
    const load = props.loadProjectTiers;
    projectTierRetry();
    setProjectTierStatus("loading");
    if (scope() !== "project" || !workspaceId || !load) return;
    let stale = false;
    onCleanup(() => { stale = true; });
    void load(workspaceId).then(tiers => {
      if (stale) return;
      setSavedProjectTiers(saved => ({ ...saved, [workspaceId]: Object.fromEntries(tiers.map(t => [t.tier, t])) }));
      setProjectTierStatus("ready");
    }).catch(() => { if (!stale) setProjectTierStatus("error"); });
  });
  const tierRpcUnavailable = () => isMethodUnsupported(props.advertisedMethods ?? [], props.unsupportedMethods, "tier.set");
  const tierUnavailable = () => tierRpcUnavailable() || (scope() === "project" && projectTierStatus() !== "ready");
  const featuresUnavailable = () => isMethodUnsupported(props.advertisedMethods ?? [], props.unsupportedMethods, "features.set");

  const loadDecision = async () => {
    if (!props.loadDecision) return;
    setDecisionBusy(true);
    try {
      const s = await props.loadDecision();
      setDecisionSaved(s);
      setDecisionDraft({ ...s });
      setDecisionError("");
    } catch {
      setDecisionError("当前后端不支持决策设置");
    } finally {
      setDecisionBusy(false);
    }
  };
  onMount(() => void loadDecision());

  // ---- 草稿与脏项 / drafts and dirty items ----
  const savedBindingFor = (s: "machine" | "project", tier: Tier): TierBindingInfo =>
    (s === "project" ? savedProjectTiers()[props.workspaceId ?? ""]?.[tier] : undefined) ??
    props.tiers.find((t) => t.tier === tier) ?? {
      tier,
      primary: { provider_id: "", model_id: "", default_thinking: "off" },
      fallback: null,
    };
  const savedBinding = (tier: Tier): TierBindingInfo => savedBindingFor(scope(), tier);
  const bindingFor = (s: "machine" | "project", tier: Tier) => tierDrafts()[tierKey(s, tier)] ?? savedBindingFor(s, tier);
  const binding = (tier: Tier) => bindingFor(scope(), tier);
  const editTier = (tier: Tier, role: "primary" | "fallback", target: TierBindingTarget | null) => {
    const curScope = scope();
    const base = TIER_ORDER.map((t) => bindingFor(curScope, t));
    const next = updateTierBinding(base, tier, role, target).find((t) => t.tier === tier)!;
    setTierDrafts((d) => ({ ...d, [tierKey(curScope, tier)]: next }));
  };
  const dirtyTierEntries = createMemo(() => {
    const entries: Array<{ scope: "machine" | "project"; tier: Tier; key: string; next: TierBindingInfo }> = [];
    for (const s of ["machine", "project"] as const) {
      if (s === "project" && !props.workspaceId) continue;
      for (const tier of TIER_ORDER) {
        const key = tierKey(s, tier);
        const draft = tierDrafts()[key];
        if (draft && !sameBinding(draft, savedBindingFor(s, tier))) {
          entries.push({ scope: s, tier, key, next: draft });
        }
      }
    }
    return entries;
  });
  const features = () => featureDraft() ?? normalizeFeatures(props.features);
  const featureReq = createMemo(() => (featureDraft() ? featureSaveRequest(normalizeFeatures(props.features), featureDraft()!, presetDraft()) : null));
  const decisionDirty = createMemo(() => {
    const d = decisionDraft();
    const s = decisionSaved();
    if (!d || !s) return false;
    return JSON.stringify(decisionPatch(d)) !== JSON.stringify(decisionPatch(s)) || decisionKey().trim().length > 0;
  });
  const scopeLabel = () => (scope() === "machine" ? "本机" : "项目");
  const savedGlobalWindowText = () => {
    const w = props.globalContextWindow ?? 256_000;
    return w >= 1000 && w % 1000 === 0 ? `${w / 1000}k` : String(w);
  };
  const globalWindowParsed = createMemo(() => {
    const raw = globalWindowInput();
    if (raw === null) return null;
    const parsed = parseContextWindowInput(raw);
    if (!parsed.ok) return parsed;
    const next = parsed.value ?? 256_000;
    if (next === (props.globalContextWindow ?? 256_000)) return null;
    return parsed;
  });
  const globalWindowDirty = createMemo(() => globalWindowParsed() !== null);
  const fields = createFieldDrafts();
  const keepalive = createKeepaliveDraft(() => props.loadCacheKeepalive, () => props.saveCacheKeepalive);
  const quota = createQuotaDraft(() => props.loadQuotaAutomation, () => props.saveQuotaAutomation);
  const channel = createChannelDraft(() => props.loadClaudeChannel?.(), value => props.saveClaudeChannel!(value));
  const mcp = createMcpDraft({
    get load() { return props.loadMcp; },
    get save() { return props.saveMcp; },
    get reconnect() { return props.reconnectMcp; },
    get canManage() { return props.devices.canManage; },
    get saving() { return saving(); },
  });
  const automationBusy = () => keepalive.busy() || quota.busy() || (mcp.dirty() && mcp.pending());
  const decisionLabels = createMemo(() => {
    const d = decisionDraft(), s = decisionSaved();
    if (!d || !s) return [];
    const draft = decisionPatch(d), saved = decisionPatch(s);
    const names = (Object.keys({ ...saved, ...draft }) as Array<keyof typeof draft>)
      .filter(key => JSON.stringify(draft[key]) !== JSON.stringify(saved[key]))
      .map(key => DECISION_LABELS[key] ?? "自动化");
    if (decisionKey().trim()) names.push("决策 API 密钥");
    return [...new Set(names)];
  });
  const featureLabels = createMemo(() => {
    const req = featureReq();
    if (!req) return [];
    if (req.kind === "preset") return [`预设：${PRESET_META.find(p => p.id === req.preset)?.zh ?? "功能预设"}`];
    return [
      ...FEATURE_FLAGS_META.filter(f => f.key in req.patch).map(f => f.zh),
      ...("anti_slump_mode" in req.patch ? ["防滑坡模式"] : []),
      ...("tool_surface_mode" in req.patch ? ["工具面模式"] : []),
    ];
  });
  const ultraLabels = () => ULTRA_ROLES.filter(([role]) => ultraDraft()?.[role] !== props.ultraDefaultTiers?.[role])
    .map(([, label]) => `${label}默认档位`);
  const tierLabels = (s: "machine" | "project", tier: Tier, where: string) => {
    const current = bindingFor(s, tier), saved = savedBindingFor(s, tier);
    const label = `${TIER_LABELS[tier].zh}（${where}）`;
    return [
      ...(JSON.stringify(current.primary) !== JSON.stringify(saved.primary) ? [`${label} 主模型`] : []),
      ...(JSON.stringify(current.fallback ?? null) !== JSON.stringify(saved.fallback ?? null) ? [`${label} 备选模型`] : []),
    ];
  };
  const savedAppearance = () => ({ theme: themePref(), accent: accentPref(), time: showTimePref(),
    notify: notifyPref(), local: props.localDrafts?.enabled ?? false });
  type Appearance = ReturnType<typeof savedAppearance>;
  const [appearanceDraft, setAppearanceDraft] = createSignal<Appearance>();
  createEffect(() => previewAppearance(appearanceDraft()));
  onCleanup(() => previewAppearance());
  const appearance = () => appearanceDraft() ?? savedAppearance();
  const editAppearance = (patch: Partial<Appearance>) => setAppearanceDraft({ ...appearance(), ...patch });
  const appearanceDirty = () => JSON.stringify(appearance()) !== JSON.stringify(savedAppearance());
  const dirtyLabels = createMemo(() => [
    ...(appearanceDirty() ? ["外观与通知"] : []),
    ...fields.items().map(item => item.label),
    ...decisionLabels(),
    ...(makefunDirty() ? ["自动 make.fun"] : []),
    ...(ultraDirty() ? ultraLabels() : []),
    ...dirtyTierEntries().flatMap(({ scope: s, tier }) => { const where = s === "machine" ? "本机" : "项目"; const names = tierLabels(s, tier, where); return names.length ? names : [`${TIER_LABELS[tier].zh}（${where}）`]; }),
    ...featureLabels(),
    ...(globalWindowDirty() ? ["全局默认上下文上限"] : []),
    ...(channel.dirty() ? ["Claude 通道"] : []),
    ...(mcp.dirty() ? ["MCP 服务器"] : []),
    ...(providersDirty() ? ["供应商编辑表单"] : []),
    ...(Object.keys(experiment()).length ? ["会话实验功能"] : []),
    ...keepalive.dirtyLabels(),
    ...quota.dirtyLabels(),
  ]);
  const [savingLabels, setSavingLabels] = createSignal<string[]>([]);
  const savebarVisible = () => dirtyLabels().length > 0 || saving() || results().length > 0;
  createEffect(() => props.onDirtyChange?.(dirtyLabels().length > 0));
  createEffect(() => {
    if (summary().tone !== "ok" || !results().length) return;
    const timer = setTimeout(() => setResults([]), 10000);
    onCleanup(() => clearTimeout(timer));
  });

  const discard = () => {
    setAppearanceDraft(undefined);
    fields.discard();
    channel.discard();
    setExperiment({});
    mcp.discard();
    keepalive.discard();
    quota.discard();
    setTierDrafts({});
    setMakefunDraft(undefined);
    setUltraDraft(undefined);
    setFeatureDraft(null);
    setPresetDraft(null);
    setGlobalWindowInput(null);
    setGlobalWindowError("");
    const s = decisionSaved();
    if (s) setDecisionDraft({ ...s });
    setDecisionKey("");
    setResults([]);
  };

  const readNotifyPermission = (): NotificationPermission | "unsupported" =>
    typeof Notification === "undefined" ? "unsupported" : Notification.permission;
  const [notifyPerm, setNotifyPerm] = createSignal<NotificationPermission | "unsupported">(readNotifyPermission());
  const onToggleNotify = async (enabled: boolean) => {
    setNotifyPref(enabled);
    if (!enabled) return;
    if (typeof Notification === "undefined") {
      setNotifyPerm("unsupported");
      return;
    }
    const current = Notification.permission;
    setNotifyPerm(current);
    if (current === "default" && typeof Notification.requestPermission === "function") {
      try {
        const next = await Notification.requestPermission();
        setNotifyPerm(next);
      } catch {
        setNotifyPerm(readNotifyPermission());
      }
    }
  };

  const save = async () => {
    if (saving() || automationBusy()) return;
    const items: SaveItem[] = [];
    const prefs = appearanceDraft();
    if (prefs && appearanceDirty()) items.push({ key: "appearance", label: "外观与通知", run: async () => {
      if (prefs.theme !== themePref()) setThemePref(prefs.theme);
      if (prefs.accent !== accentPref()) setAccentPref(prefs.accent);
      if (prefs.time !== showTimePref()) setShowTimePref(prefs.time);
      if (props.localDrafts && prefs.local !== props.localDrafts.enabled) props.localDrafts.set(prefs.local);
      if (prefs.notify !== notifyPref()) await onToggleNotify(prefs.notify);
      setAppearanceDraft(current => current === prefs ? undefined : current);
    }});
    if (decisionDirty() && props.saveDecision) {
      const draft = decisionDraft()!;
      const secret = decisionKey();
      items.push({
        key: "decision",
        label: decisionLabels().join("、"),
        run: async () => {
          const s = await saveWithSecret(secret, key => props.saveDecision!(decisionPatch(draft), key), setDecisionKey);
          setDecisionSaved(s);
          setDecisionDraft(current => current === draft ? { ...s } : current);
        },
        describeError: () => "保存失败，请检查连接或改用环境变量引用",
      });
    }
    const workspaceId = props.workspaceId;
    for (const entry of (tierRpcUnavailable() ? [] : dirtyTierEntries())) {
      if (entry.scope === "project" && projectTierStatus() !== "ready") continue;
      const where = entry.scope === "machine" ? "本机" : "项目";
      items.push({
        key: `tier:${entry.key}`,
        label: tierLabels(entry.scope, entry.tier, where).join("、") || `${TIER_LABELS[entry.tier].zh}（${where}）`,
        run: async () => {
          await props.onSaveTier(entry.scope, entry.next, workspaceId);
          if (entry.scope === "project" && workspaceId) {
            setSavedProjectTiers(saved => ({ ...saved, [workspaceId]: { ...saved[workspaceId], [entry.tier]: entry.next } }));
          }
          setTierDrafts((d) => { if (d[entry.key] !== entry.next) return d; const n = { ...d }; delete n[entry.key]; return n; });
        },
      });
    }
    if (makefunDirty() && props.onSaveAutoMakefun) {
      const config = makefun();
      items.push({
        key: "auto_makefun", label: "自动 make.fun",
        run: async () => {
          try { await props.onSaveAutoMakefun!(config); }
          catch (error) {
            if (String(error).includes("MAKEFUN_UNSUPPORTED_ROUTE")) throw new Error("主会话或子代理的模型不可用或不支持该档位，请重新选择。");
            throw error;
          }
          setMakefunDraft(current => current === config ? undefined : current);
        },
      });
    }
    if (ultraDirty() && props.onSaveUltraDefaultTiers) {
      const tiers = ultraDraft()!;
      items.push({
        key: "ultra_default_tiers", label: ultraLabels().join("、"),
        run: async () => {
          await props.onSaveUltraDefaultTiers!(tiers);
          setUltraDraft(current => current === tiers ? undefined : current);
        },
      });
    }
    const req = featureReq();
    if (req && featureDraft()) {
      const next = featureDraft()!;
      items.push({
        key: "features",
        label: featureLabels().join("、"),
        run: async () => {
          await props.onSaveFeatures(req, next);
          if (featureDraft() === next) {
            setFeatureDraft(null);
            setPresetDraft(null);
          }
        },
      });
    }
    const gwParsed = globalWindowParsed();
    const submittedWindowInput = globalWindowInput();
    if (gwParsed) {
      if (!gwParsed.ok) {
        setGlobalWindowError(gwParsed.error);
        setResults([{ key: "global_context_window", label: "全局默认上下文上限", ok: false, message: gwParsed.error }]);
        return;
      }
      setGlobalWindowError("");
      items.push({
        key: "global_context_window",
        label: "全局默认上下文上限",
        run: async () => {
          if (!props.onSaveGlobalContextWindow) throw new Error("当前连接无法保存上下文上限");
          await props.onSaveGlobalContextWindow(gwParsed.value);
          setGlobalWindowInput(current => current === submittedWindowInput ? null : current);
        },
      });
    }
    const patch = experiment();
    const session = props.sessionExperiment;
    if (session && Object.keys(patch).length) items.push({ key: "session", label: "会话实验功能", run: async () => {
      if (!session.editable || !props.saveSessionExperiment) throw new Error("当前会话无法保存设置");
      await props.saveSessionExperiment(session.id, patch);
      if (session.id !== props.sessionExperiment?.id) return;
      setSessionFlags(value => value?.id === session.id ? { ...value, flags: { ...value.flags, ...patch } } : value);
      setExperiment({});
    }});
    items.push(...fields.items());
    const channelItem = channel.saveItem();
    if (channelItem) items.push(channelItem);
    if (mcp.dirty()) items.push(mcp.saveItem());
    for (const state of [keepalive, quota]) {
      const item = state.saveItem();
      if (item) items.push({ ...item, label: state.dirtyLabels().join("、") || item.label });
    }
    if (items.length === 0) return;
    setSavingLabels(dirtyLabels());
    setSaving(true);
    try {
      setResults(await runSaveItems(items));
    } finally {
      setSaving(false);
    }
  };

  const refreshDecision = () => {
    if (decisionDirty() && !window.confirm("决策 API 有未保存的改动，刷新会用服务端配置覆盖草稿。继续？")) return;
    setDecisionKey("");
    void loadDecision();
  };

  const recheck = async (id: string) => {
    setCheckBusy(id);
    setCheckError("");
    try {
      await props.onRecheck(id);
    } catch (err) {
      setCheckError(err instanceof Error ? err.message : String(err));
    } finally {
      setCheckBusy("");
    }
  };

  const currentPreset = () => presetDraft() ?? (featureDraft() ? detectPreset(featureDraft()!) : props.activePreset ?? detectPreset(props.features));
  const sectionTitle = () => SETTINGS_SECTIONS.find(([id]) => id === props.section)?.[1] ?? "";

  return (
    <div class="settings">
      <SettingsNav section={props.section} onSection={props.onSection} mobile />
      <div class="settings-body">
        <div class="settings-scroll" ref={el => createEffect(() => { if (props.section) el.scrollTop = 0; })}>
          <div class="settings-inner">
            <header class="settings-heading">
              <h2>{sectionTitle()}</h2>
              <p class="lead">{SECTION_DESC[props.section]}</p>
            </header>

            <Show when={props.section === "features"}>
              <Show when={featuresUnavailable()}><p class="inline-alert">当前服务不支持修改功能开关（features.set 不可用）</p></Show>
              <h3 class="group-h">预设</h3>
              <div class="settings-group">
                <For each={PRESET_META}>
                  {(preset) => (
                    <button
                      type="button"
                      class="row settings-preset"
                      title={PRESET_TITLE[preset.id]}
                      aria-pressed={currentPreset() === preset.id}
                      disabled={featuresUnavailable()}
                      onClick={() => { setFeatureDraft(applyPreset(preset.id)); setPresetDraft(preset.id); }}
                    >
                      <span class="row-l"><strong>{preset.zh}</strong><span class="row-d">{preset.descZh}</span></span>
                      <span class="settings-choice" aria-hidden="true" />
                    </button>
                  )}
                </For>
              </div>
              <Show when={presetDraft() && featureReq()?.kind === "preset"}><p class="muted">已在草稿里应用预设“{PRESET_META.find((p) => p.id === presetDraft())?.zh}”，保存后生效。</p></Show>
              <p class="row-d settings-more">需要单独调整某一项？<button type="button" class="btn-link" onClick={() => props.onSection("advanced")}>打开高级 · 功能与实验</button></p>
            </Show>

            <Show when={props.section === "advanced"}>
              <Show when={featuresUnavailable()}><p class="inline-alert">当前服务不支持修改功能开关（features.set 不可用）</p></Show>
              <h3 class="group-h">make.fun</h3>
              <Show when={makefunStatus()}>{status => <>
                <p class="row-d">当前运行：{status().running ?? 0} · 下次整点：{status().enabled && status().next_hour_ms ? new Date(status().next_hour_ms).toLocaleString() : "未启用"}</p>
                <Show when={status().latest}>{s => <p class="row-d">最近会话：{s().title} · {s().id} · {new Date(s().at).toLocaleString()}</p>}</Show>
                <Show when={status().last_skip}>{reason => <p class="inline-alert">最近失败：{reason()}</p>}</Show>
              </>}</Show>
              <div class="settings-group">
                <div class="row">
                  <div class="row-l"><div>自动 make.fun</div>
                    <div class="row-d">开启后立即检查一次，此后每小时整点检查。未达上限时新建一个自动批准的会话。命令不受系统级沙箱隔离。</div>
                  </div>
                  <Toggle label="自动 make.fun" disabled={makefunDisabled()} checked={makefun().enabled} onChange={enabled => setMakefunDraft({ ...makefun(), enabled })} />
                </div>
                <div class="row">
                  <div class="row-l" style={{ "overflow-wrap": "anywhere" }}>
                    <label for="makefun-root">工作目录</label>
                    <div class="row-d">填写服务器上的绝对路径，留空使用默认目录。当前生效：{makefunRoot()}</div>
                    <div class="row-d">编辑提示词：{makefunPrompt()}（文件不存在时使用内置模板）</div>
                    <input id="makefun-root" type="text" autocomplete="off" spellcheck={false}
                      placeholder="留空使用默认目录" disabled={makefunDisabled()} value={makefun().root ?? ""}
                      onInput={e => setMakefunDraft({ ...makefun(), root: e.currentTarget.value })} />
                  </div>
                </div>
                <For each={makefunRoles}>{role => (
                  <div class="row">
                    <div class="row-l">
                      <div>{role === "main" ? "主会话模型与档位" : "子代理模型与档位"}</div>
                      <div class="row-d">{role === "main" ? "仅普通模式，不继承持久、Ultra 或自动调档。" : "新会话启动时确定。与主会话不同的模型或档位使用独立上下文。"}</div>
                      <ModelChoice target={makefunTarget(role)} providers={props.providers} pool={props.pool ?? props.availableModels}
                        inherit={{ label: role === "main" ? "新建会话默认模型" : "沿用主会话", onSelect: () => setMakefunTarget(role) }}
                        disabled={makefunDisabled()} onChange={t => setMakefunTarget(role, t)}
                        onConfigure={() => props.onSection("providers")} onRecheck={props.onRecheck} />
                    </div>
                  </div>
                )}</For>
                <div class="row">
                  <div class="row-l"><div>并发上限</div><div class="row-d">同时运行的自动会话数，每个会话最多同时运行 2 个子代理。</div></div>
                  <Select ariaLabel="并发上限" placement="bottom-end" disabled={makefunDisabled()} value={String(makefun().limit)}
                    options={Array.from({ length: 10 }, (_, i) => ({ value: String(i + 1), label: String(i + 1) }))}
                    onChange={value => setMakefunDraft({ ...makefun(), limit: Number(value) })} />
                </div>
              </div>
              <h3 class="group-h">常用功能</h3>
              <div class="settings-group">
                <For each={FEATURE_FLAGS_META.filter((f) => f.group === "core")}>
                  {(flag) => (
                    <div class="row">
                      <div class="row-l"><div>{flag.zh}</div><div class="row-d">{flag.descZh ?? FLAG_DESC[flag.key] ?? ""}</div></div>
                      <Toggle label={flag.zh} disabled={featuresUnavailable()} checked={Boolean(features()[flag.key])} onChange={(v) => { setFeatureDraft({ ...features(), [flag.key]: v }); setPresetDraft(null); }} />
                    </div>
                  )}
                </For>
                <div class="row">
                  <div class="row-l"><div>防滑坡模式</div><div class="row-d">轻量档遇到符合条件的失败时，选择如何接手</div></div>
                  <Select ariaLabel="防滑坡模式" placement="bottom-end" width={280} disabled={featuresUnavailable()} value={features().anti_slump_mode ?? "subagent"} onChange={(v) => { setFeatureDraft({ ...features(), anti_slump_mode: v as HarnessFeatures["anti_slump_mode"] }); setPresetDraft(null); }}
                    options={[{ value: "subagent", label: "请主力档子代理帮忙" }, { value: "borrow", label: "下一轮临时换到主力档" }]} />
                </div>
                <div class="row">
                  <div class="row-l"><div>工具面模式</div><div class="row-d">选择给助手精简入口还是逐个工具。</div></div>
                  <div title={features().tool_surface_mode}>
                    <Select ariaLabel="工具面模式" placement="bottom-end" disabled={featuresUnavailable()} value={features().tool_surface_mode} onChange={(v) => { setFeatureDraft({ ...features(), tool_surface_mode: v as HarnessFeatures["tool_surface_mode"] }); setPresetDraft(null); }}
                      options={[{ value: "compact_2", label: "精简工具入口" }, { value: "classic_tools", label: "传统工具集" }]} />
                  </div>
                </div>
                <div class="row">
                  <div class="row-l"><div>全局默认上下文上限</div><div class="row-d">未配置供应商或模型单独上限时的兜底上限（支持 k 后缀，留空恢复默认 256k）</div></div>
                  <div class="settings-window">
                    <input
                      class="ctx-win-input"
                      type="text"
                      aria-label="全局默认上下文上限"
                      placeholder="默认 256k"
                      disabled={featuresUnavailable()}
                      value={globalWindowInput() ?? savedGlobalWindowText()}
                      onInput={(e) => {
                        const raw = e.currentTarget.value;
                        setGlobalWindowInput(raw);
                        const p = parseContextWindowInput(raw);
                        setGlobalWindowError(p.ok ? "" : p.error);
                      }}
                    />
                    <Show when={globalWindowError()}><div class="inline-alert" role="alert">{globalWindowError()}</div></Show>
                  </div>
                </div>
              </div>
              <h3 class="group-h">当前会话 · 实验功能</h3>
              <div class="settings-group">
                <Show when={props.sessionExperiment} fallback={<p class="row-d">先选中一个会话，就可以单独设置自动记错。</p>}>{session =>
                  <>
                    <div class="row">
                      <div class="row-l"><div>自动记错</div><div class="row-d">
                        只影响这个会话。Claude SDK 执行模型验证修正后自行写笔记，只在同一次运行换窗时保留。需要开启 Claude 回合内换窗和长对话历史压缩。可以和子代理同时开启，但不会直接记入子代理的报告。保存后下次运行生效。
                      </div></div>
                      <Toggle label="自动记错" checked={currentSessionFlags()?.enable_mistake_notes === true}
                        disabled={featuresUnavailable() || !session().editable || saving() || !currentSessionFlags()}
                        onChange={v => void changeSessionExperiment({ enable_mistake_notes: v })} />
                    </div>
                    <div class="row">
                      <div class="row-l"><div>允许子代理</div><div class="row-d">只影响这个会话。可与自动记错同时开启。</div></div>
                      <Toggle label="当前会话允许子代理" checked={Boolean(currentSessionFlags() && currentSessionFlags()?.enable_subagents !== false)}
                        disabled={featuresUnavailable() || !session().editable || saving() || !currentSessionFlags()}
                        onChange={v => void changeSessionExperiment({ enable_subagents: v })} />
                    </div>
                    <Show when={currentSessionFlags()?.enable_skeletal_handoff === false || currentSessionFlags()?.enable_claude_in_turn_handoff === false}>
                      <p class="row-d">这个会话未启用所需的换窗设置，自动记错暂不会生效。</p>
                    </Show>
                    <Show when={sessionFlags.loading}><p class="row-d" role="status">正在读取会话设置…</p></Show>
                    <Show when={sessionFlags()?.error}><p class="inline-alert">未能读取会话设置。<button type="button" onClick={() => void refreshSessionFlags()}>重试</button></p></Show>

                  </>
                }</Show>
              </div>
              <h3 class="group-h">实验功能</h3>
              <div class="settings-group">
                <For each={FEATURE_FLAGS_META.filter((f) => f.group === "experimental")}>
                  {(flag) => (
                    <div class="row">
                      <div class="row-l"><div>{flag.zh}</div><div class="row-d">{flag.descZh ?? FLAG_DESC[flag.key] ?? ""}</div></div>
                      <Toggle label={flag.zh} disabled={featuresUnavailable()} checked={Boolean(features()[flag.key])} onChange={(v) => { setFeatureDraft({ ...features(), [flag.key]: v }); setPresetDraft(null); }} />
                    </div>
                  )}
                </For>
              </div>
              <Show when={props.loadCacheKeepalive}><CacheKeepaliveSettings onSave={() => void save()} state={keepalive} saving={saving()} /></Show>
              <Show when={props.loadQuotaAutomation}><QuotaAutomationSettings onSave={() => void save()} state={quota} saving={saving()} /></Show>
              <details class="advanced">
                <summary>高级：内部标志名</summary>
                <dl class="facts mono">
                  <For each={FEATURE_FLAGS_META}>{(flag) => <><dt>{flag.key}</dt><dd>{String(Boolean(features()[flag.key]))}</dd></>}</For>
                  <dt>anti_slump_mode</dt><dd>{features().anti_slump_mode ?? "subagent"}</dd>
                  <dt>tool_surface_mode</dt><dd>{features().tool_surface_mode}</dd>
                  <dt>active_preset</dt><dd>{props.activePreset ?? detectPreset(props.features) ?? "—"}</dd>
                </dl>
              </details>
            </Show>

            <Show when={props.section === "tiers"}>
              <Show when={props.listModels && props.setModelEnabled}>
                <h3 class="group-h">模型池</h3>
                <div class="row">
                  <ModelPoolDropdown load={props.listModels!} setEnabled={props.setModelEnabled!} setProviderContextWindow={props.setProviderContextWindow} setModelContextWindow={props.setModelContextWindow} setModelMaxOutput={props.setModelMaxOutput} setGlobalMaxOutput={props.setGlobalMaxOutput} keepalive={keepalive} fields={fields} saving={saving()} bound={new Set(props.tiers.flatMap((t) => [t.primary, t.fallback].filter(Boolean).map((x) => `${x!.provider_id}/${x!.model_id}`)))} />
                </div>
              </Show>

              <h3 class="group-h">档位绑定</h3>
              <p class="row-d">每个档位绑定一个主模型和可选备选模型。会话里的“自动”可以只调思考，也可以切换档位，取决于自动化设置。</p>
              <div class="settings-group">
                <div class="row">
                  <div class="row-l"><div>保存目标</div><div class="row-d">切换不会丢草稿，只改变保存写到哪里</div></div>
                  <Select ariaLabel="作用范围" placement="bottom-end" value={scope()} onChange={(v) => setScope(v as "machine" | "project")}
                    options={[{ value: "machine", label: "本机（所有项目）" }, { value: "project", label: "当前项目", disabled: !props.workspaceId, hint: props.workspaceId ? undefined : "请先打开一个项目会话" }]} />
                </div>
              </div>
              <Show when={tierRpcUnavailable()}><p class="inline-alert">当前服务不支持修改档位（tier.set 不可用）</p></Show>
              <Show when={scope() === "project" && projectTierStatus() === "loading"}><p role="status">正在读取项目档位…</p></Show>
              <Show when={scope() === "project" && projectTierStatus() === "error"}>
                <p class="inline-alert">无法读取项目档位。<button type="button" onClick={() => retryProjectTiers(n => n + 1)}>重试</button></p>
              </Show>
              <div class="tier-grid">
                <For each={TIER_ORDER}>
                  {(tier) => (
                    <section class="tier-card" data-tier={tier}>
                      <div class="tier-head">
                        <h4>{TIER_LABELS[tier].zh}</h4>
                      </div>
                      <div class="tier-row">
                        <span class="tier-k">主模型</span>
                        <div class="tier-v"><ModelChoice target={binding(tier).primary} providers={props.providers} pool={props.pool} disabled={tierUnavailable() || saving()} onChange={(t) => editTier(tier, "primary", t)} onConfigure={() => props.onSection("providers")} onRecheck={props.onRecheck} /></div>
                      </div>
                      <div class="tier-row">
                        <span class="tier-k">备选模型</span>
                        <div class="tier-v">
                          <Show
                            when={binding(tier).fallback}
                            fallback={
                              <button type="button" class="btn-link" disabled={tierUnavailable() || saving() || !props.providers.some((p) => p.available)} onClick={() => { const p = props.providers.find((x) => x.available); if (p) editTier(tier, "fallback", { provider_id: p.provider_id, model_id: (props.pool?.find((m) => m.provider_id === p.provider_id)?.model_id) ?? p.models[0] ?? "", default_thinking: "off" }); }}>
                                <Icon name="plus" size={14} /> 添加备选
                              </button>
                            }
                          >
                            {(fb) => (
                              <>
                                <ModelChoice target={fb()} providers={props.providers} pool={props.pool} disabled={tierUnavailable() || saving()} onChange={(t) => editTier(tier, "fallback", t)} onConfigure={() => props.onSection("providers")} onRecheck={props.onRecheck} />
                                <button type="button" class="btn-ghost btn-sm" disabled={tierUnavailable() || saving()} onClick={() => editTier(tier, "fallback", null)}>清除备选</button>
                              </>
                            )}
                          </Show>
                        </div>
                      </div>
                    </section>
                  )}
                </For>
              </div>
              <Show when={ultraTiers()}>{tiers => <section aria-label="Ultra 角色默认档位">
                <h3 class="group-h">Ultra 角色默认档位</h3>
                <p class="row-d">默认档位保存在本机，下方按上面选定的范围预览模型。未指定或继承档位的新 Ultra 主会话及未指定档位的新成员使用这里的设置；恢复成员沿用上次档位。</p>
                <div class="settings-group">
                  <For each={ULTRA_ROLES}>{([role, label]) => {
                    const target = () => binding(tiers()[role]).primary;
                    return <div class="row" data-ultra-role={role}>
                      <div class="row-l"><div>{label}</div>
                        <div class="row-d">{target().model_id
                          ? `${target().provider_id}/${target().model_id} · 默认思考：${thinkingLabel(target().default_thinking)}`
                          : "该档位未绑定模型"}</div>
                      </div>
                      <Select ariaLabel={`${label}默认档位`} value={tiers()[role]}
                        options={TIER_ORDER.map(t => ({ value: t, label: TIER_LABELS[t].zh }))}
                        disabled={saving() || featuresUnavailable() || !props.onSaveUltraDefaultTiers}
                        onChange={t => setUltraDraft(setUltraRoleTier(tiers(), role, t as Tier))} />
                    </div>;
                  }}</For>
                </div>
              </section>}</Show>
            </Show>

            <Show when={props.section === "decision"}>
              <Show when={props.loadDecision} fallback={<p class="muted">当前连接不提供决策设置。</p>}>
                <DecisionSection
                  settings={decisionDraft()}
                  loadError={decisionError()}
                  keyText={decisionKey()}
                  onKey={setDecisionKey}
                  patch={(v) => setDecisionDraft((s) => (s ? { ...s, ...v } : s))}
                  onRefresh={refreshDecision}
                  busy={decisionBusy() || saving()}
                  onDeleteKey={props.deleteDecisionKey ? async (keyId) => {
                    const next = await props.deleteDecisionKey!(keyId);
                    setDecisionSaved(next);
                    setDecisionDraft((d) => (d ? { ...d, keys: next.keys, saved_keys: next.saved_keys, environment_keys: next.environment_keys, configured: next.configured, reason: next.reason } : { ...next }));
                  } : undefined}
                />
              </Show>
            </Show>

            <Show when={props.section === "providers"}>
              <Show when={props.chatgptAction}>{(action) => <ChatGptLogin fields={fields} saving={saving()} action={action()} canManage={props.devices.canManage} />}</Show>
              <Show when={props.loadClaudeChannel && props.saveClaudeChannel}><ClaudeChannelSettings state={channel} saving={saving()} canManage={props.devices.canManage}/></Show>
              <h3 class="group-h">供应商</h3>
              <ProvidersSection items={props.providers} onRecheck={(id) => void recheck(id)} busyId={checkBusy()} checkError={checkError()} canManage={props.devices.canManage} onDirtyChange={setProvidersDirty} onSave={provider => saveSetting("provider", () => props.onSaveProvider(provider))} onDelete={props.deleteProvider} />
            </Show>

            <Show when={props.section === "mcp"}>
              <Show when={props.devices.canManage} fallback={<p class="muted">查看和编辑 MCP 配置需要管理权限。</p>}>
                <McpSettings model={mcp} onSave={() => void save()} load={props.loadMcp} canManage={props.devices.canManage} />
              </Show>
            </Show>

            <Show when={props.section === "devices"}>
              <h3 class="group-h">当前设备</h3>
              <div class="settings-group">
                <div class="row"><div class="row-l"><div>设备 ID</div></div><span class="mono">{props.devices.deviceId ? props.devices.deviceId.slice(0, 8) : "—"}</span></div>
                <div class="row"><div class="row-l"><div>权限</div></div><span>{describeScopes(props.devices.scopes)}</span></div>
                <div class="row"><div class="row-l"><div>连接</div></div><span>{props.devices.connected ? "已连接" : "未连接"}</span></div>
                <Show when={props.logout}>
                  <div class="row"><div class="row-l"><div>注销</div><div class="row-d">撤销这台设备的登录凭据并断开连接，再次使用需要重新登录或配对。</div></div>{props.logout}</div>
                </Show>
              </div>
              <Show when={props.devices.canManage} fallback={<p class="muted">当前设备没有管理（manage）权限，不能生成配对码或撤销设备。</p>}>
                <Devices {...props.devices} />
              </Show>
            </Show>

            <Show when={props.section === "appearance"}>
              <h3 class="group-h">外观</h3>
              <div class="settings-group">
                <div class="row">
                  <div class="row-l"><div>主题</div><div class="row-d">深色、浅色，或跟随系统设置。</div></div>
                  <div class="segmented" role="radiogroup" aria-label="主题">
                    <For each={[["dark", "曜石暗"], ["light", "纸白亮"], ["charcoal", "暖炭暗"], ["system", "跟随系统"]] as Array<[ThemePref, string]>}>
                      {([id, label]) => <button type="button" role="radio" aria-checked={appearance().theme === id} class={appearance().theme === id ? "on" : ""} onClick={() => editAppearance({ theme: id })}>{label}</button>}
                    </For>
                  </div>
                </div>
                <div class="row">
                  <div class="row-l"><div>强调色</div><div class="row-d">用于主按钮和当前项等界面提示。</div></div>
                  <div class="settings-accents" role="radiogroup" aria-label="强调色">
                    <For each={ACCENTS}>{([id, label]) => (
                      <label data-swatch={id}>
                        <input type="radio" name="settings-accent" value={id} checked={appearance().accent === id} onChange={() => editAppearance({ accent: id })} />
                        <span class="settings-swatch" aria-hidden="true" />
                        <span>{label}</span>
                      </label>
                    )}</For>
                  </div>
                </div>
              </div>
              <h3 class="group-h">消息与通知</h3>
              <div class="settings-group">
                <Show when={props.localDrafts}>
                  <div class="row">
                    <div class="row-l">
                      <div>本机保存文字草稿</div>
                      <div class="row-d">仅在此浏览器明文保存最近 12 个会话的草稿，7 天内可恢复。每条最多 32,000 字符；不存附件、首页或发送待确认的内容。关闭或注销时清除。共用电脑不建议开启。</div>
                    </div>
                    <Toggle label="本机保存文字草稿" checked={appearance().local} onChange={local => editAppearance({ local })} />
                  </div>
                </Show>
                <div class="row">
                  <div class="row-l"><div>消息时间</div><div class="row-d">在每条消息旁显示发送时间，按本机时区</div></div>
                  <Toggle label="消息时间" checked={appearance().time} onChange={time => editAppearance({ time })} />
                </div>
                <div class="row">
                  <div class="row-l">
                    <div>完成通知</div>
                    <div class="row-d">页面隐藏期间，回合完成、出错或需要确认权限时发送浏览器桌面通知</div>
                    <Show when={notifyPerm() === "denied"}>
                      <div class="row-d danger-text">浏览器已拒绝通知权限，请在浏览器网站设置中允许通知后再开启。</div>
                    </Show>
                    <Show when={notifyPerm() === "unsupported"}>
                      <div class="row-d">当前浏览器环境不支持桌面通知。</div>
                    </Show>
                  </div>
                  <Toggle label="完成通知" checked={appearance().notify} onChange={notify => editAppearance({ notify })} />
                </div>
              </div>
            </Show>
          </div>
        </div>

        <Show when={savebarVisible()}>
          <div class={`savebar tone-${saving() ? "saving" : summary().tone}`} role="region" aria-label="保存">
            <div class="savebar-msg" role="status">
              <Show when={!saving()} fallback={<span>正在保存：{savingLabels().join("、")}</span>}>
                <Show when={dirtyLabels().length > 0}>
                  <span>有 {dirtyLabels().length} 项未保存：{dirtyLabels().join("、")}</span>
                </Show>
                <Show when={results().length > 0}>
                  <span class={`save-summary ${summary().tone}`}>{summary().text}</span>
                  <details class="save-details">
                    <summary>逐项结果</summary>
                    <ul>
                      <For each={results()}>{(r) => <li class={r.ok ? "ok" : "fail"}><Icon name={r.ok ? "check" : "alert"} size={13} /> {r.label}：{r.message}</li>}</For>
                    </ul>
                  </details>
                </Show>
              </Show>
            </div>
            <Show when={saving() || dirtyLabels().length > 0} fallback={<button type="button" class="btn-ghost btn-sm" onClick={() => setResults([])}>关闭</button>}>
              <button type="button" class="btn-secondary btn-sm" disabled={saving() || automationBusy()} onClick={discard}>放弃</button>
              <button type="button" class="btn-primary btn-sm" disabled={saving() || automationBusy()} onClick={() => void save()}>保存</button>
            </Show>
          </div>
        </Show>
      </div>
    </div>
  );
}

export { buildTierSetParams };
