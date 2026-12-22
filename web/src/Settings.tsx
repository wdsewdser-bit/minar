import { For, Show, createEffect, createMemo, createResource, createSignal, onCleanup, onMount, type JSX } from "solid-js";
import type { AgyAction } from "./AgyLogin.tsx";
import type { ChatGptAction } from "./ChatGptLogin.tsx";
import { createChannelDraft, type ClaudeChannel } from "./ClaudeChannelSettings.tsx";
import { createKeepaliveDraft } from "./CacheKeepaliveSettings.tsx";
import { QuotaAutomationSettings, createQuotaDraft, type QuotaAutomationConfig } from "./QuotaAutomationSettings.tsx";
import { DecisionSection } from "./DecisionSettings.tsx";
import { createMcpDraft } from "./McpSettings.tsx";
import type { McpConfig, McpStateResponse } from "./mcpCore.ts";
import type { CacheKeepaliveConfig } from "./cacheKeepaliveCore.ts";
import { createFieldDrafts } from "./settingsDraft.ts";
import type { DevicesProps } from "./Devices.tsx";
import { decisionPatch, type DecisionSettings as DecisionConfig } from "./decisionCore.ts";
import type { ProviderStatus } from "./providerCore.ts";
import type { ProviderSave } from "./settingsSave.ts";
import { isMethodUnsupported } from "./state.tsx";
import {
  accentPref,
  notifyPref,
  previewAppearance,
  setAccentPref,
  setNotifyPref,
  setShowTimePref,
  setThemePref,
  showTimePref,
  themePref,
} from "./prefs.ts";
import {
  FEATURE_FLAGS_META,
  PRESET_META,
  TIER_LABELS,
  TIER_ORDER,
  ULTRA_ROLES,
  buildTierSetParams,
  detectPreset,
  normalizeFeatures,
  updateTierBinding,
  validateHandoffThresholds,
} from "./settingsCore.ts";
import {
  featureSaveRequest,
  runSaveItems,
  sameBinding,
  saveSetting,
  saveWithSecret,
  summarizeSave,
  type SaveItem,
  type SaveResult,
} from "./settingsSave.ts";
import { parseContextWindowInput } from "./turnCore.ts";
import { parseOutputLimitInput } from "./outputLimitCore.ts";
import type { SystemHealthInfo } from "./systemHealth.ts";
import { fallbackAutomationsFromMakefun } from "./workbenchRpc.ts";
import type { AutomationInput, AutomationRecord } from "./workbenchTypes.ts";
import type {
  AutoMakefunSettings,
  FeaturePreset,
  HarnessFeatures,
  ModelListResponse,
  ModelPoolItem,
  ProviderDeleteResult,
  Tier,
  TierBindingInfo,
  TierBindingTarget,
  UltraDefaultTiers,
} from "./types.ts";
import { Icon } from "./ui.tsx";
import { PresetsSection } from "./settings/PresetsSection.tsx";
import { FeaturesSection, type SessionExperimentFlags } from "./settings/FeaturesSection.tsx";
import { AutomationsSection } from "./settings/AutomationsSection.tsx";
import { ModelsSection } from "./settings/ModelsSection.tsx";
import { AppearanceSection, type AppearanceState } from "./settings/AppearanceSection.tsx";
import { DevicesSection } from "./settings/DevicesSection.tsx";
import { ProvidersSettingsSection } from "./settings/ProvidersSettingsSection.tsx";
import { McpSettingsSection } from "./settings/McpSettingsSection.tsx";

export type SettingsSection = "features" | "tiers" | "decision" | "providers" | "mcp" | "devices" | "appearance" | "advanced";

/**
 * 两层：基础层放预设、模型、供应商、设备和外观；其余进“高级”。分区 id 保持稳定以兼容所有深链 /
 * Two tiers: basic holds presets, models, providers, devices and appearance; advanced holds features, automations and MCP.
 */
export const SETTINGS_SECTIONS: Array<[SettingsSection, string]> = [
  ["features", "预设"],
  ["tiers", "模型与档位"],
  ["providers", "供应商与账户"],
  ["devices", "设备与配对"],
  ["appearance", "外观与通用"],
  ["advanced", "功能与上下文"],
  ["decision", "自动化"],
  ["mcp", "MCP 服务器"],
];
export const ADVANCED_SECTIONS: ReadonlySet<SettingsSection> = new Set<SettingsSection>(["advanced", "decision", "mcp"]);
export const isAdvancedSection = (section: SettingsSection) => ADVANCED_SECTIONS.has(section);

const SECTION_DESC: Record<SettingsSection, string> = {
  features: "一键选择工作模式预设，并实时查看磁盘、数据库与热更新健康状态。",
  advanced: "按类别微调上下文上限、换窗阈值、图片留存、安全预检、防滑坡、子代理、缓存保活与实验开关。",
  tiers: "管理共享模型池、四档位主备模型绑定与 Ultra 协作角色默认档位。",
  decision: "统一管理定时自动化任务、订阅额度收尾唤醒、自动选档与提前停止续跑。",
  providers: "连接模型供应商、管理订阅登录与本机凭据。",
  mcp: "连接外部 MCP 服务器并管理可用工具集。",
  devices: "查看本设备授权状态、生成手机配对码或撤销已配对设备。",
  appearance: "实时预览曜石暗 / 暖炭暗 / 纸白亮三套主题、强调色与本机消息偏好。",
};

const QUICK_SEARCH_INDEX: ReadonlyArray<{ section: SettingsSection; label: string; keywords: string }> = [
  { section: "features", label: "工作模式预设（节省上下文 / 均衡 / 原生经典）", keywords: "preset ultra_saver balanced vanilla 预设 磁盘 健康" },
  { section: "tiers", label: "共享模型池与四档位绑定（low / med / high / xhigh）", keywords: "model pool tier ultra 模型 档位 输出上限" },
  { section: "providers", label: "供应商连接、ChatGPT 登录与 Claude 通道", keywords: "provider api key chatgpt claude 供应商 密钥 账户" },
  { section: "devices", label: "设备配对二维码、授权范围与注销", keywords: "device pair qr logout 设备 配对 注销" },
  { section: "appearance", label: "三套主题（曜石暗 / 暖炭暗 / 纸白亮）、强调色与通知", keywords: "theme accent dark light charcoal notify draft 主题 外观 通知 草稿" },
  { section: "advanced", label: "上下文上限、换窗阈值、图片留存与提示缓存保活", keywords: "context window handoff image_ttl_turns cache keepalive 上下文 换窗 缓存 保活 预检" },
  { section: "decision", label: "定时自动化任务、额度收尾唤醒与自动选档", keywords: "automation schedule cron interval quota decision 定时 自动化 额度 续跑 选档" },
  { section: "mcp", label: "外部 MCP 服务器与重连", keywords: "mcp server tools 服务器 工具" },
];

export function SettingsNav(props: { section: SettingsSection; onSection: (section: SettingsSection) => void; mobile?: boolean }) {
  return (
    <nav
      class={props.mobile ? "settings-nav settings-nav-mobile" : "settings-nav"}
      aria-label="设置分区"
      ref={(el) => {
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
      <For each={SETTINGS_SECTIONS}>
        {([id, label]) => (
          <>
            <Show when={id === "advanced"}><span class="nav-group-label" role="presentation">高级</span></Show>
            <button
              type="button"
              data-section={id}
              data-nav-tier={isAdvancedSection(id) ? "advanced" : "basic"}
              class={props.section === id ? "nav-item on" : "nav-item"}
              aria-current={props.section === id ? "page" : undefined}
              onClick={() => props.onSection(id)}
            >
              {label}
            </button>
          </>
        )}
      </For>
    </nav>
  );
}

const DECISION_LABELS: Partial<Record<keyof ReturnType<typeof decisionPatch>, string>> = {
  auto_tier: "自动决策",
  auto_tier_mode: "自动模式",
  auto_tier_shadow: "影子模式",
  tier_upgrade_threshold: "升档置信门槛",
  tier_downgrade_threshold: "降档置信门槛",
  tier_slump_protection_turns: "防滑坡保护轮数",
  tier_downgrade_confirmations: "降档保守策略",
  api_key_env: "环境变量名",
  prefetch_backend: "预取分流后端",
  prefetch_mode: "预取方式",
  prefetch_subagent_timeout_ms: "子代理超时",
  prefetch_threshold: "预取阈值",
  relevance_threshold: "文件相关性阈值",
  prefetch_auto_off_window: "净收益自动关统计窗口",
  early_stop: "提前停止时自动续跑一次",
  early_stop_threshold: "续跑阈值",
  early_stop_timeout_ms: "回合末决策超时",
  prefetch_next: "省钱预取第二阶段（开发）",
  prefetch_cost_gate: "净成本门槛（开发）",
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
  agyAction?: AgyAction;
  loadDecision?: () => Promise<DecisionConfig>;
  saveDecision?: (config: Partial<DecisionConfig>, key?: string) => Promise<DecisionConfig>;
  tiers: TierBindingInfo[];
  /** Legacy fallback only when connected to older servers without `automation.list`. */
  autoMakefun?: AutoMakefunSettings;
  onSaveAutoMakefun?: (config: AutoMakefunSettings) => Promise<void>;
  /** Unified workflow automation engine bindings (`automation.*` RPC). */
  automations?: AutomationRecord[];
  automationsLoading?: boolean;
  automationsError?: string;
  canSaveAutomation?: boolean;
  canDeleteAutomation?: boolean;
  canRunAutomation?: boolean;
  automationBusyAction?: string;
  defaultWorkspaceRoot?: string;
  onRefreshAutomations?: () => void;
  onSaveAutomation?: (input: AutomationInput) => Promise<boolean>;
  onDeleteAutomation?: (id: string) => Promise<void> | void;
  onRunAutomation?: (id: string) => Promise<void> | void;
  systemHealth?: SystemHealthInfo | null;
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
  globalMaxOutputTokens?: number | null;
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
  devices?: DevicesProps & { canManage: boolean; deviceId?: string; scopes: string[] };
  localDrafts?: { enabled: boolean; set: (enabled: boolean) => void };
  logout?: JSX.Element;
}

/** Drafts are collected into one explicit sticky savebar, with per-item independent reporting. */
export function Settings(props: SettingsProps) {
  const [searchQuery, setSearchQuery] = createSignal("");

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

  const [ultraDraft, setUltraDraft] = createSignal<UltraDefaultTiers>();
  const ultraTiers = () => ultraDraft() ?? props.ultraDefaultTiers;
  const ultraDirty = () => !!ultraDraft() && ULTRA_ROLES.some(([role]) => ultraDraft()![role] !== props.ultraDefaultTiers?.[role]);

  const [featureDraft, setFeatureDraft] = createSignal<HarnessFeatures | null>(null);
  const [presetDraft, setPresetDraft] = createSignal<FeaturePreset | null>(null);
  const [globalWindowInput, setGlobalWindowInput] = createSignal<string | null>(null);
  const [globalWindowError, setGlobalWindowError] = createSignal("");
  const [globalMaxOutputInput, setGlobalMaxOutputInput] = createSignal<string | null>(null);
  const [globalMaxOutputError, setGlobalMaxOutputError] = createSignal("");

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
    void load(workspaceId).then((tiers) => {
      if (stale) return;
      setSavedProjectTiers((saved) => ({ ...saved, [workspaceId]: Object.fromEntries(tiers.map((t) => [t.tier, t])) }));
      setProjectTierStatus("ready");
    }).catch(() => { if (!stale) setProjectTierStatus("error"); });
  });

  createEffect(() => {
    if (props.section === "decision") props.onRefreshAutomations?.();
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
      setDecisionError("当前服务暂不支持智能选档决策设置");
    } finally {
      setDecisionBusy(false);
    }
  };
  onMount(() => void loadDecision());

  const savedBindingFor = (s: "machine" | "project", tier: Tier): TierBindingInfo =>
    (s === "project" ? savedProjectTiers()[props.workspaceId ?? ""]?.[tier] : undefined) ??
    props.tiers.find((t) => t.tier === tier) ?? {
      tier,
      primary: { provider_id: "", model_id: "", default_thinking: "off" },
      fallback: null,
    };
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

  const savedGlobalMaxOutputText = () => {
    const v = props.globalMaxOutputTokens;
    if (typeof v !== "number" || !Number.isFinite(v) || v <= 0) return "";
    return v >= 1000 && v % 1000 === 0 ? `${v / 1000}k` : String(v);
  };
  const globalMaxOutputParsed = createMemo(() => {
    const raw = globalMaxOutputInput();
    if (raw === null) return null;
    const parsed = parseOutputLimitInput(raw);
    if (!parsed.ok) return parsed;
    const saved = props.globalMaxOutputTokens ?? null;
    if (parsed.value === saved) return null;
    return parsed;
  });
  const globalMaxOutputDirty = createMemo(() => globalMaxOutputParsed() !== null);

  const fields = createFieldDrafts();
  const keepalive = createKeepaliveDraft(() => props.loadCacheKeepalive, () => props.saveCacheKeepalive);
  const quota = createQuotaDraft(() => props.loadQuotaAutomation, () => props.saveQuotaAutomation);
  const channel = createChannelDraft(() => props.loadClaudeChannel?.(), (value) => props.saveClaudeChannel!(value));
  const mcp = createMcpDraft({
    get load() { return props.loadMcp; },
    get save() { return props.saveMcp; },
    get reconnect() { return props.reconnectMcp; },
    get canManage() { return props.devices?.canManage ?? false; },
    get saving() { return saving(); },
  });
  const automationBusy = () => keepalive.busy() || quota.busy() || (mcp.dirty() && mcp.pending());

  const decisionLabels = createMemo(() => {
    const d = decisionDraft(), s = decisionSaved();
    if (!d || !s) return [];
    const draft = decisionPatch(d), saved = decisionPatch(s);
    const names = (Object.keys({ ...saved, ...draft }) as Array<keyof typeof draft>)
      .filter((key) => JSON.stringify(draft[key]) !== JSON.stringify(saved[key]))
      .map((key) => DECISION_LABELS[key] ?? "自动化");
    if (decisionKey().trim()) names.push("决策 API 密钥");
    return [...new Set(names)];
  });

  const featureLabels = createMemo(() => {
    const req = featureReq();
    if (!req) return [];
    if (req.kind === "preset") return [`预设：${PRESET_META.find((p) => p.id === req.preset)?.zh ?? "工作模式预设"}`];
    return [
      ...FEATURE_FLAGS_META.filter((f) => f.key in req.patch).map((f) => f.zh),
      ...("anti_slump_mode" in req.patch ? ["防滑坡接手方式"] : []),
      ...("tool_surface_mode" in req.patch ? ["工具面模式"] : []),
      ...("image_ttl_turns" in req.patch ? ["历史图片跨窗留存轮数"] : []),
      ...("handoff_soft_remind_percent" in req.patch ? ["换窗软提醒阈值"] : []),
      ...("handoff_force_percent" in req.patch ? ["自动换窗阈值"] : []),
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

  const savedAppearance = (): AppearanceState => ({
    theme: themePref(),
    accent: accentPref(),
    time: showTimePref(),
    notify: notifyPref(),
    local: props.localDrafts?.enabled ?? false,
  });
  const [appearanceDraft, setAppearanceDraft] = createSignal<AppearanceState>();
  createEffect(() => previewAppearance(appearanceDraft()));
  onCleanup(() => previewAppearance());
  const appearance = () => appearanceDraft() ?? savedAppearance();
  const editAppearance = (patch: Partial<AppearanceState>) => setAppearanceDraft({ ...appearance(), ...patch });
  const appearanceDirty = () => JSON.stringify(appearance()) !== JSON.stringify(savedAppearance());

  const dirtyLabels = createMemo(() => [
    ...(appearanceDirty() ? ["外观与通知"] : []),
    ...fields.items().map((item) => item.label),
    ...decisionLabels(),
    ...(ultraDirty() ? ultraLabels() : []),
    ...dirtyTierEntries().flatMap(({ scope: s, tier }) => {
      const where = s === "machine" ? "本机" : "项目";
      const names = tierLabels(s, tier, where);
      return names.length ? names : [`${TIER_LABELS[tier].zh}（${where}）`];
    }),
    ...featureLabels(),
    ...(globalWindowDirty() ? ["全局默认上下文上限"] : []),
    ...(globalMaxOutputDirty() ? ["全局默认最大输出上限"] : []),
    ...(channel.dirty() ? ["Claude 通道"] : []),
    ...(mcp.dirty() ? ["MCP 服务器"] : []),
    ...(providersDirty() ? ["供应商编辑表单"] : []),
    ...(Object.keys(experiment()).length ? ["当前会话覆盖"] : []),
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
    setUltraDraft(undefined);
    setFeatureDraft(null);
    setPresetDraft(null);
    setGlobalWindowInput(null);
    setGlobalWindowError("");
    setGlobalMaxOutputInput(null);
    setGlobalMaxOutputError("");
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

    const req = featureReq();
    if (req && featureDraft()) {
      const next = featureDraft()!;
      const threshErr = validateHandoffThresholds(next.handoff_soft_remind_percent, next.handoff_force_percent);
      if (threshErr) {
        setResults([{ key: "features", label: "换窗阈值", ok: false, message: threshErr }]);
        return;
      }
    }

    const prefs = appearanceDraft();
    if (prefs && appearanceDirty()) {
      items.push({
        key: "appearance",
        label: "外观与通知",
        run: async () => {
          if (prefs.theme !== themePref()) setThemePref(prefs.theme);
          if (prefs.accent !== accentPref()) setAccentPref(prefs.accent);
          if (prefs.time !== showTimePref()) setShowTimePref(prefs.time);
          if (props.localDrafts && prefs.local !== props.localDrafts.enabled) props.localDrafts.set(prefs.local);
          if (prefs.notify !== notifyPref()) await onToggleNotify(prefs.notify);
          setAppearanceDraft((current) => (current === prefs ? undefined : current));
        },
      });
    }

    if (decisionDirty() && props.saveDecision) {
      const draft = decisionDraft()!;
      const secret = decisionKey();
      items.push({
        key: "decision",
        label: decisionLabels().join("、"),
        run: async () => {
          const s = await saveWithSecret(secret, (key) => props.saveDecision!(decisionPatch(draft), key), setDecisionKey);
          setDecisionSaved(s);
          setDecisionDraft((current) => (current === draft ? { ...s } : current));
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
            setSavedProjectTiers((saved) => ({ ...saved, [workspaceId]: { ...saved[workspaceId], [entry.tier]: entry.next } }));
          }
          setTierDrafts((d) => {
            if (d[entry.key] !== entry.next) return d;
            const n = { ...d };
            delete n[entry.key];
            return n;
          });
        },
      });
    }

    if (ultraDirty() && props.onSaveUltraDefaultTiers) {
      const tiers = ultraDraft()!;
      items.push({
        key: "ultra_default_tiers",
        label: ultraLabels().join("、"),
        run: async () => {
          await props.onSaveUltraDefaultTiers!(tiers);
          setUltraDraft((current) => (current === tiers ? undefined : current));
        },
      });
    }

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
          setGlobalWindowInput((current) => (current === submittedWindowInput ? null : current));
        },
      });
    }

    const outParsed = globalMaxOutputParsed();
    const submittedOutInput = globalMaxOutputInput();
    if (outParsed) {
      if (!outParsed.ok) {
        setGlobalMaxOutputError(outParsed.error);
        setResults([{ key: "default_max_output_tokens", label: "全局默认最大输出上限", ok: false, message: outParsed.error }]);
        return;
      }
      setGlobalMaxOutputError("");
      items.push({
        key: "default_max_output_tokens",
        label: "全局默认最大输出上限",
        run: async () => {
          if (!props.setGlobalMaxOutput) throw new Error("当前连接无法保存最大输出上限");
          await props.setGlobalMaxOutput(outParsed.value);
          setGlobalMaxOutputInput((current) => (current === submittedOutInput ? null : current));
        },
      });
    }

    const patch = experiment();
    const session = props.sessionExperiment;
    if (session && Object.keys(patch).length) {
      items.push({
        key: "session",
        label: "当前会话覆盖",
        run: async () => {
          if (!session.editable || !props.saveSessionExperiment) throw new Error("当前会话无法保存设置");
          await props.saveSessionExperiment(session.id, patch);
          if (session.id !== props.sessionExperiment?.id) return;
          setSessionFlags((value) => (value?.id === session.id ? { ...value, flags: { ...value.flags, ...patch } } : value));
          setExperiment({});
        },
      });
    }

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
    if (decisionDirty() && !window.confirm("智能决策设置有未保存的改动，刷新会用服务端配置覆盖草稿。继续？")) return;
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

  const effectiveAutomations = createMemo<AutomationRecord[]>(() =>
    props.automations ?? fallbackAutomationsFromMakefun(props.autoMakefun),
  );

  const quickSearchHits = createMemo(() => {
    const q = searchQuery().trim().toLowerCase();
    if (!q) return [];
    const hits: Array<{ section: SettingsSection; label: string; sub: string }> = [];
    for (const item of QUICK_SEARCH_INDEX) {
      if (`${item.label} ${item.keywords}`.toLowerCase().includes(q)) {
        hits.push({
          section: item.section,
          label: item.label,
          sub: SETTINGS_SECTIONS.find(([id]) => id === item.section)?.[1] ?? item.section,
        });
      }
    }
    for (const flag of FEATURE_FLAGS_META) {
      if (`${flag.zh} ${flag.en} ${flag.descZh} ${flag.key}`.toLowerCase().includes(q)) {
        hits.push({ section: "advanced", label: flag.zh, sub: "功能与上下文" });
      }
    }
    return hits.slice(0, 8);
  });

  return (
    <div class="settings settings-v2">
      <SettingsNav section={props.section} onSection={props.onSection} mobile />
      <div class="settings-body">
        <div class="settings-scroll" ref={(el) => createEffect(() => { if (props.section) el.scrollTop = 0; })}>
          <div class="settings-inner sv2-inner">
            <header class="settings-heading sv2-heading">
              <div class="sv2-heading-main">
                <div class="sv2-heading-title-row">
                  <h2>{sectionTitle()}</h2>
                  <Show when={isAdvancedSection(props.section)}>
                    <span class="micro-badge">高级</span>
                  </Show>
                </div>
                <p class="lead">{SECTION_DESC[props.section]}</p>
              </div>
              <label class="sv2-search" aria-label="筛选设置项">
                <Icon name="search" size={14} />
                <input
                  type="search"
                  placeholder="快速搜索设置项、开关或键名…"
                  value={searchQuery()}
                  onInput={(e) => setSearchQuery(e.currentTarget.value)}
                />
                <Show when={searchQuery()}>
                  <button
                    type="button"
                    class="icon-btn sv2-search-clear"
                    aria-label="清空搜索"
                    onClick={() => setSearchQuery("")}
                  >
                    <Icon name="close" size={13} />
                  </button>
                </Show>
              </label>
            </header>

            <Show when={searchQuery().trim() && props.section !== "advanced"}>
              <div class="sv2-search-results" role="region" aria-label="设置搜索结果">
                <Show
                  when={quickSearchHits().length > 0}
                  fallback={<div class="muted" style={{ "font-size": "12.5px" }}>未找到与「{searchQuery().trim()}」相关的设置项。</div>}
                >
                  <For each={quickSearchHits()}>
                    {(hit) => (
                      <button
                        type="button"
                        class="sv2-search-hit"
                        onClick={() => {
                          props.onSection(hit.section);
                          if (hit.section !== "advanced") setSearchQuery("");
                        }}
                      >
                        <span>{hit.label}</span>
                        <span class="micro-badge">{hit.sub}</span>
                      </button>
                    )}
                  </For>
                </Show>
              </div>
            </Show>

            <Show when={props.section === "features"}>
              <PresetsSection
                featuresUnavailable={featuresUnavailable()}
                currentPreset={currentPreset()}
                presetDraft={presetDraft()}
                isPresetRequest={featureReq()?.kind === "preset"}
                systemHealth={props.systemHealth}
                onSelectPreset={(preset, next) => {
                  setFeatureDraft(next);
                  setPresetDraft(preset);
                }}
                onOpenAdvanced={() => props.onSection("advanced")}
              />
            </Show>

            <Show when={props.section === "advanced"}>
              <FeaturesSection
                query={searchQuery()}
                features={features()}
                savedFeatures={props.features}
                activePreset={props.activePreset}
                featuresUnavailable={featuresUnavailable()}
                saving={saving()}
                onPatchFeatures={(patch) => {
                  setFeatureDraft({ ...features(), ...patch });
                  setPresetDraft(null);
                }}
                globalWindowValue={globalWindowInput() ?? savedGlobalWindowText()}
                globalWindowError={globalWindowError()}
                onGlobalWindowInput={(raw, err) => {
                  setGlobalWindowInput(raw);
                  setGlobalWindowError(err);
                }}
                globalMaxOutputValue={globalMaxOutputInput() ?? savedGlobalMaxOutputText()}
                globalMaxOutputError={globalMaxOutputError()}
                hasGlobalMaxOutput={Boolean(props.setGlobalMaxOutput)}
                onGlobalMaxOutputInput={(raw, err) => {
                  setGlobalMaxOutputInput(raw);
                  setGlobalMaxOutputError(err);
                }}
                sessionExperiment={props.sessionExperiment}
                sessionFlagsLoading={sessionFlags.loading}
                sessionFlagsError={Boolean(sessionFlags()?.error)}
                currentSessionFlags={currentSessionFlags()}
                onChangeSessionExperiment={changeSessionExperiment}
                onRetrySessionFlags={() => void refreshSessionFlags()}
                keepalive={keepalive}
                hasCacheKeepalive={Boolean(props.loadCacheKeepalive)}
                onSave={() => void save()}
              />
            </Show>

            <Show when={props.section === "tiers"}>
              <ModelsSection
                tiers={props.tiers}
                providers={props.providers}
                pool={props.pool}
                availableModels={props.availableModels}
                scope={scope()}
                workspaceId={props.workspaceId}
                onScope={setScope}
                projectTierStatus={projectTierStatus()}
                onRetryProjectTiers={() => retryProjectTiers((n) => n + 1)}
                tierRpcUnavailable={tierRpcUnavailable()}
                tierUnavailable={tierUnavailable()}
                featuresUnavailable={featuresUnavailable()}
                saving={saving()}
                binding={binding}
                onEditTier={editTier}
                onConfigureProviders={() => props.onSection("providers")}
                onRecheckProvider={props.onRecheck}
                listModels={props.listModels}
                setModelEnabled={props.setModelEnabled}
                setProviderContextWindow={props.setProviderContextWindow}
                setModelContextWindow={props.setModelContextWindow}
                setModelMaxOutput={props.setModelMaxOutput}
                setGlobalMaxOutput={props.setGlobalMaxOutput}
                keepalive={keepalive}
                fields={fields}
                ultraTiers={ultraTiers()}
                hasSaveUltra={Boolean(props.onSaveUltraDefaultTiers)}
                onEditUltra={setUltraDraft}
              />
            </Show>

            <Show when={props.section === "decision"}>
              <div class="settings-v2-stack">
                <AutomationsSection
                  automations={effectiveAutomations()}
                  loading={Boolean(props.automationsLoading)}
                  loadError={props.automationsError}
                  canSave={Boolean(props.canSaveAutomation && props.onSaveAutomation)}
                  canDelete={Boolean(props.canDeleteAutomation && props.onDeleteAutomation)}
                  canRun={Boolean(props.canRunAutomation && props.onRunAutomation)}
                  busyAction={props.automationBusyAction ?? ""}
                  providers={props.providers}
                  pool={props.pool ?? props.availableModels}
                  defaultWorkspaceRoot={props.defaultWorkspaceRoot}
                  onRefresh={() => props.onRefreshAutomations?.()}
                  onSave={async (input) => (props.onSaveAutomation ? await props.onSaveAutomation(input) : false)}
                  onDelete={(id) => props.onDeleteAutomation?.(id)}
                  onRun={(id) => props.onRunAutomation?.(id)}
                  onConfigureProviders={() => props.onSection("providers")}
                  onRecheckProvider={props.onRecheck}
                />

                <Show when={props.loadQuotaAutomation}>
                  <section class="sv2-card sv2-card-embed">
                    <QuotaAutomationSettings onSave={() => void save()} state={quota} saving={saving()} />
                  </section>
                </Show>

                <section class="sv2-card sv2-card-embed">
                  <div class="sv2-card-head">
                    <div>
                      <h3 class="sv2-card-title">智能选档、自动续跑与预取决策</h3>
                      <p class="sv2-card-sub">按请求自动调整思考强度或模型档位，并在提前停止时按阈值自动续跑。</p>
                    </div>
                  </div>
                  <Show when={props.loadDecision} fallback={<p class="muted">当前连接不提供智能决策设置。</p>}>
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
                        setDecisionDraft((d) =>
                          d
                            ? { ...d, keys: next.keys, saved_keys: next.saved_keys, environment_keys: next.environment_keys, configured: next.configured, reason: next.reason }
                            : { ...next },
                        );
                      } : undefined}
                    />
                  </Show>
                </section>
              </div>
            </Show>

            <Show when={props.section === "providers"}>
              <ProvidersSettingsSection
                providers={props.providers}
                chatgptAction={props.chatgptAction}
                agyAction={props.agyAction}
                fields={fields}
                channel={channel}
                hasClaudeChannel={Boolean(props.loadClaudeChannel && props.saveClaudeChannel)}
                canManage={props.devices?.canManage ?? false}
                saving={saving()}
                checkBusy={checkBusy()}
                checkError={checkError()}
                onRecheck={(id) => void recheck(id)}
                onDirtyChange={setProvidersDirty}
                onSaveProvider={(provider) => saveSetting("provider", () => props.onSaveProvider(provider))}
                onDeleteProvider={props.deleteProvider}
              />
            </Show>

            <Show when={props.section === "mcp"}>
              <McpSettingsSection
                canManage={props.devices?.canManage ?? false}
                model={mcp}
                load={props.loadMcp}
                onSave={() => void save()}
              />
            </Show>

            <Show when={props.section === "devices" && props.devices}>
              <DevicesSection
                devices={props.devices!}
                logoutSlot={
                  <Show when={props.logout}>
                    <div class="row">
                      <div class="row-l">
                        <div>注销</div>
                        <div class="row-d">撤销这台设备的登录凭据并断开连接，再次使用需要重新登录或配对。</div>
                      </div>
                      {props.logout}
                    </div>
                  </Show>
                }
              />
            </Show>

            <Show when={props.section === "appearance"}>
              <AppearanceSection
                appearance={appearance()}
                hasLocalDrafts={Boolean(props.localDrafts)}
                notifyPerm={notifyPerm()}
                onEdit={editAppearance}
              />
            </Show>
          </div>
        </div>

        <Show when={savebarVisible()}>
          <div class={`savebar sv2-savebar tone-${saving() ? "saving" : summary().tone}`} role="region" aria-label="保存">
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
