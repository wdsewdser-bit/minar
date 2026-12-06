import { For, Show, createEffect, createMemo, createSignal, onCleanup, onMount, type JSX } from "solid-js";
import { ChatGptLogin, type ChatGptAction } from "./ChatGptLogin.tsx";
import { ModelChoice, thinkingLabel } from "./ModelChoice.tsx";
import { DecisionSection } from "./DecisionSettings.tsx";
import { ClaudeChannelSettings, type ClaudeChannel } from "./ClaudeChannelSettings.tsx";
import { CacheKeepaliveSettings, createKeepaliveDraft } from "./CacheKeepaliveSettings.tsx";
import { QuotaAutomationSettings, createQuotaDraft, type QuotaAutomationConfig } from "./QuotaAutomationSettings.tsx";
import { McpSettings } from "./McpSettings.tsx";
import type { McpConfig, McpStateResponse } from "./mcpCore.ts";
import type { CacheKeepaliveConfig } from "./cacheKeepaliveCore.ts";
import { ProvidersSection } from "./Providers.tsx";
import { ModelPoolDropdown } from "./ModelPool.tsx";
import { Devices, type DevicesProps } from "./Devices.tsx";
import { decisionPatch, type DecisionSettings as DecisionConfig } from "./decisionCore.ts";
import type { ProviderStatus } from "./providerCore.ts";
import { isMethodUnsupported } from "./state.tsx";
import { describeScopes } from "./pairingCore.ts";
import { langPref, notifyPref, setLangPref, setNotifyPref, setShowTimePref, setThemePref, showTimePref, themePref, type ThemePref } from "./prefs.ts";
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
  runSaveItems,
  sameBinding,
  summarizeSave,
  type SaveItem,
  type SaveResult,
} from "./settingsSave.ts";
import { parseContextWindowInput } from "./turnCore.ts";
import type { FeaturePreset, HarnessFeatures, ModelListResponse, ModelPoolItem, ProviderDeleteResult, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget, UltraDefaultTiers } from "./types.ts";
import { Icon, Select, Toggle } from "./ui.tsx";

export type SettingsSection = "features" | "tiers" | "decision" | "providers" | "mcp" | "devices" | "appearance";
export const SETTINGS_SECTIONS: Array<[SettingsSection, string]> = [
  ["features", "功能与预设"],
  ["tiers", "模型档位"],
  ["decision", "决策 API"],
  ["providers", "供应商与账户"],
  ["mcp", "MCP 服务器"],
  ["devices", "手机与设备"],
  ["appearance", "外观与语言"],
];

/** 各功能开关的中文说明；原始 key 只在“高级”里显示 / Chinese descriptions; raw keys live under Advanced. */
const FLAG_DESC: Record<string, string> = {
  enable_browser: "允许会话使用内置浏览器工具（默认开；在会话创建时固定）",
  enable_chat_image_preview: "工具卡摘要行显示截图缩略图，悬停预览，点击打开会话图片灯箱（默认开）",
  enable_turn_quota: "记录回合前后的账号级订阅额度读数，包含同期其他会话的消耗（默认开）",
  enable_prefetch: "回答前先定位相关源码切片，减少主模型自己读文件",
  enable_rewind_squash: "回退时把检查点之间的微事务折叠成摘要",
  enable_thinking_tail_strip: "回合空闲后剥离末尾的思考块，缩短上下文",
  enable_silent_preflight: "批量操作前做两层静默预检",
  enable_skeletal_handoff: "上下文约 15k 时抽骨换窗，历史进入章节塔",
  enable_claude_in_turn_handoff: "Claude SDK 在工具批次边界记账并换窗；关闭后仅保留原有回合间行为",
  enable_inline_notes: "从回复正文的 <note> 中流式提取账本笔记",
  enable_anti_slump: "low 档模型表现下滑时启用防滑坡保护",
  enable_bash_compress: "bash 退出码为 0 时静默折叠日志",
  soft_gate: "根据任务进展动态触发行为软闸门，减少无效循环（默认开）",
  targeted_verify: "修改文件后启用受控的定向验证工具（默认关）",
  trace_bundling: "报错时自动抽取失败堆栈帧附近的源码上下文（默认关）",
  proof_carrying_patch: "将补丁修改与验证证据进行版本绑定校验（默认关）",
  receipt_facts: "生成基于事实验证的操作回执投影（默认关）",
  compact_edit_ack: "模型只看写入状态、路径、改动行范围和短版本号；不影响回滚（默认关）",
  object_object_hint: "run_code 日志反复出现 [object Object] 时提示模型如何输出对象（默认关）",
  edit_by_string: "h.edit 接受 {old, new} 唯一字符串替换、可省略 rev，宿主自己定位行号（默认关，A/B 实验用）",
  agy_resident: "同会话复用后台常驻 AGY 交互进程，跳过每轮冷启动，异常自动回退单次模式（默认开）",
  agy_gateway: "AGY 请求改走本地 Gemini 原生网关 sidecar（127.0.0.1:8790），完整重放思考签名复用缓存；失败直接报错不回退（默认关）",
};

export interface SettingsProps {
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
  ultraDefaultTiers?: UltraDefaultTiers;
  onSaveUltraDefaultTiers?: (tiers: UltraDefaultTiers) => Promise<void>;
  providers: ProviderStatus[];
  onRecheck: (id: string) => Promise<void>;
  onSaveProvider: (provider: Record<string, unknown>) => Promise<string>;
  availableModels: ModelPoolItem[];
  /** 已启用的共享模型池（聊天栏与档位选择共用）/ Enabled shared model pool. */
  pool?: ModelPoolItem[];
  listModels?: () => Promise<ModelPoolItem[] | ModelListResponse>;
  setModelEnabled?: (providerId: string, modelId: string, enabled: boolean) => Promise<void>;
  setProviderContextWindow?: (providerId: string, contextWindow: number | null) => Promise<void>;
  setModelContextWindow?: (providerId: string, modelId: string, contextWindow: number | null) => Promise<void>;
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
  runStrip?: JSX.Element;
}

/**
 * 设置外壳：左侧分区导航 + 底部吸附保存条 / Settings shell with section nav and a sticky save bar.
 * 所有配置先改草稿；切分区不丢草稿；保存逐接口执行并逐项报告 / Drafts survive section switches.
 */
export function Settings(props: SettingsProps) {
  const [selectedScope, setScope] = createSignal<"machine" | "project">("machine");
  const scope = () => props.workspaceId ? selectedScope() : "machine";
  const [savedProjectTiers, setSavedProjectTiers] = createSignal<Record<string, Partial<Record<Tier, TierBindingInfo>>>>({});
  const [tierDrafts, setTierDrafts] = createSignal<Partial<Record<Tier, TierBindingInfo>>>({});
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
  const savedBinding = (tier: Tier): TierBindingInfo =>
    (scope() === "project" ? savedProjectTiers()[props.workspaceId ?? ""]?.[tier] : undefined) ??
    props.tiers.find((t) => t.tier === tier) ?? {
      tier,
      primary: { provider_id: "", model_id: "", default_thinking: "off" },
      fallback: null,
    };
  const binding = (tier: Tier) => tierDrafts()[tier] ?? savedBinding(tier);
  const editTier = (tier: Tier, role: "primary" | "fallback", target: TierBindingTarget | null) => {
    const base = TIER_ORDER.map((t) => binding(t));
    const next = updateTierBinding(base, tier, role, target).find((t) => t.tier === tier)!;
    setTierDrafts((d) => ({ ...d, [tier]: next }));
  };
  const dirtyTiers = createMemo(() => TIER_ORDER.filter((t) => tierDrafts()[t] && !sameBinding(tierDrafts()[t], savedBinding(t))));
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
  const keepalive = createKeepaliveDraft(() => props.loadCacheKeepalive, () => props.saveCacheKeepalive);
  const quota = createQuotaDraft(() => props.loadQuotaAutomation, () => props.saveQuotaAutomation);
  const automationBusy = () => keepalive.busy() || quota.busy();
  const [mcpDirty, setMcpDirty] = createSignal(false);
  const dirtyLabels = createMemo(() => [
    ...(decisionDirty() ? ["决策 API"] : []),
    ...(ultraDirty() ? ["Ultra 角色档位（本机）"] : []),
    ...dirtyTiers().map((t) => `档位 ${t}（${scopeLabel()}）`),
    ...(featureReq() ? [presetDraft() && featureReq()?.kind === "preset" ? "功能预设" : "功能开关"] : []),
    ...(globalWindowDirty() ? ["全局上下文上限"] : []),
    ...(keepalive.dirty() ? ["提示缓存保活"] : []),
    ...(quota.dirty() ? ["额度自动化"] : []),
  ]);
  createEffect(() => props.onDirtyChange?.(dirtyLabels().length > 0 || mcpDirty()));
  const selectSection = (id: SettingsSection) => {
    if (props.section === "mcp" && id !== "mcp" && mcpDirty() && !window.confirm("MCP 设置里有未保存的改动，切换标签会丢弃这些草稿。确定切换？")) return;
    props.onSection(id);
  };

  const discard = () => {
    keepalive.discard();
    quota.discard();
    setTierDrafts({});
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
    if (decisionDirty() && props.saveDecision) {
      const draft = decisionDraft()!;
      const secret = decisionKey();
      items.push({
        key: "decision",
        label: "决策 API",
        run: async () => {
          setDecisionKey(current => current === secret ? "" : current);
          const s = await props.saveDecision!(decisionPatch(draft), secret.trim() ? secret : undefined);
          setDecisionSaved(s);
          setDecisionDraft(current => current === draft ? { ...s } : current);
        },
        describeError: () => "保存失败，请检查连接或改用环境变量引用（已清空输入的密钥，需重新填写）",
      });
    }
    const targetScope = scope();
    const workspaceId = props.workspaceId;
    for (const tier of (tierUnavailable() ? [] : dirtyTiers())) {
      const next = tierDrafts()[tier]!;
      items.push({
        key: `tier:${tier}`,
        label: `档位 ${tier}（${targetScope === "machine" ? "本机" : "项目"}）`,
        run: async () => {
          await props.onSaveTier(targetScope, next, workspaceId);
          if (targetScope === "project" && workspaceId) {
            setSavedProjectTiers(saved => ({ ...saved, [workspaceId]: { ...saved[workspaceId], [tier]: next } }));
          }
          setTierDrafts((d) => { if (d[tier] !== next) return d; const n = { ...d }; delete n[tier]; return n; });
        },
      });
    }
    if (ultraDirty() && props.onSaveUltraDefaultTiers) {
      const tiers = ultraDraft()!;
      items.push({
        key: "ultra_default_tiers", label: "Ultra 角色档位（本机）",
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
        label: req.kind === "preset" ? "功能预设" : "功能开关",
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
    if (gwParsed && props.onSaveGlobalContextWindow) {
      if (!gwParsed.ok) {
        setGlobalWindowError(gwParsed.error);
        return;
      }
      setGlobalWindowError("");
      items.push({
        key: "global_context_window",
        label: "全局上下文上限",
        run: async () => {
          await props.onSaveGlobalContextWindow!(gwParsed.value);
          setGlobalWindowInput(current => current === submittedWindowInput ? null : current);
        },
      });
    }
    for (const item of [keepalive.saveItem(), quota.saveItem()]) if (item) items.push(item);
    if (items.length === 0) return;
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

  const summary = () => summarizeSave(results());
  const currentPreset = () => presetDraft() ?? (featureDraft() ? detectPreset(featureDraft()!) : props.activePreset ?? detectPreset(props.features));
  const sectionTitle = () => SETTINGS_SECTIONS.find(([id]) => id === props.section)?.[1] ?? "";

  return (
    <div class="settings">
      <nav class="settings-nav" aria-label="设置分区">
        <For each={SETTINGS_SECTIONS}>
          {([id, label]) => (
            <button type="button" class={props.section === id ? "nav-item on" : "nav-item"} aria-current={props.section === id ? "page" : undefined} onClick={() => selectSection(id)}>
              <span>{label}</span>
              <Show when={(id === "tiers" && (dirtyTiers().length > 0 || ultraDirty())) || (id === "features" && (!!featureReq() || globalWindowDirty() || keepalive.dirty() || quota.dirty())) || (id === "decision" && decisionDirty()) || (id === "mcp" && mcpDirty())}>
                <span class="dirty-dot" aria-label="有未保存改动" />
              </Show>
            </button>
          )}
        </For>
      </nav>
      <div class="settings-body">
        <div class="settings-scroll">
          <div class="settings-inner">
            {props.runStrip}
            <h2>{sectionTitle()}</h2>

            <Show when={props.section === "features"}>
              <p class="lead">先选预设，再按需微调。改动先进入草稿，点底部“保存”才生效。</p>
              <Show when={featuresUnavailable()}><p class="inline-alert">当前服务不支持修改功能开关（features.set 不可用）</p></Show>
              <div class="presets">
                <For each={PRESET_META}>
                  {(preset) => (
                    <button
                      type="button"
                      class={currentPreset() === preset.id ? "preset on" : "preset"}
                      aria-pressed={currentPreset() === preset.id}
                      disabled={featuresUnavailable()}
                      onClick={() => { setFeatureDraft(applyPreset(preset.id)); setPresetDraft(preset.id); }}
                    >
                      <b>{preset.zh}</b>
                      <span>{preset.descZh}</span>
                    </button>
                  )}
                </For>
              </div>
              <Show when={presetDraft() && featureReq()?.kind === "preset"}><p class="muted">已在草稿里应用预设“{PRESET_META.find((p) => p.id === presetDraft())?.zh}”，保存后生效。</p></Show>
              <div class="card">
                <For each={FEATURE_FLAGS_META.filter((f) => f.group === "core")}>
                  {(flag) => (
                    <div class="row">
                      <div class="row-l"><div>{flag.zh}</div><div class="row-d">{flag.descZh ?? FLAG_DESC[flag.key] ?? ""}</div></div>
                      <Toggle label={flag.zh} disabled={featuresUnavailable()} checked={Boolean(features()[flag.key])} onChange={(v) => { setFeatureDraft({ ...features(), [flag.key]: v }); setPresetDraft(null); }} />
                    </div>
                  )}
                </For>
                <div class="row">
                  <div class="row-l"><div>防滑坡模式</div><div class="row-d">low 档表现下滑时如何接手</div></div>
                  <Select ariaLabel="防滑坡模式" placement="bottom-end" width={280} disabled={featuresUnavailable()} value={features().anti_slump_mode ?? "subagent"} onChange={(v) => { setFeatureDraft({ ...features(), anti_slump_mode: v as HarnessFeatures["anti_slump_mode"] }); setPresetDraft(null); }}
                    options={[{ value: "subagent", label: "派 med 子代理接手，不换主模型" }, { value: "borrow", label: "旧版：下一回合临时升到 med 档" }]} />
                </div>
                <div class="row">
                  <div class="row-l"><div>工具面模式</div><div class="row-d">提供给模型的工具集合</div></div>
                  <Select ariaLabel="工具面模式" placement="bottom-end" disabled={featuresUnavailable()} value={features().tool_surface_mode} onChange={(v) => { setFeatureDraft({ ...features(), tool_surface_mode: v as HarnessFeatures["tool_surface_mode"] }); setPresetDraft(null); }}
                    options={[{ value: "compact_2", label: "极限双工具" }, { value: "classic_tools", label: "经典 8 工具" }]} />
                </div>
                <div class="row">
                  <div class="row-l"><div>全局默认上下文上限</div><div class="row-d">未配置供应商或模型单独上限时的兜底上限（支持 k 后缀，留空恢复默认 256k）</div></div>
                  <div>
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
                    <Show when={globalWindowError()}><div class="inline-alert">{globalWindowError()}</div></Show>
                  </div>
                </div>
              </div>
              <h3 class="group-h">实验功能</h3>
              <div class="card">
                <For each={FEATURE_FLAGS_META.filter((f) => f.group === "experimental")}>
                  {(flag) => (
                    <div class="row">
                      <div class="row-l"><div>{flag.zh}</div><div class="row-d">{flag.descZh ?? FLAG_DESC[flag.key] ?? ""}</div></div>
                      <Toggle label={flag.zh} disabled={featuresUnavailable()} checked={Boolean(features()[flag.key])} onChange={(v) => { setFeatureDraft({ ...features(), [flag.key]: v }); setPresetDraft(null); }} />
                    </div>
                  )}
                </For>
              </div>
              <Show when={props.loadCacheKeepalive}><CacheKeepaliveSettings state={keepalive} saving={saving()} /></Show>
              <Show when={props.loadQuotaAutomation}><QuotaAutomationSettings state={quota} saving={saving()} /></Show>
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
              <p class="lead">四个档位各绑定一个主模型和可选备选模型。会话里选“自动”时，按任务难度在档位之间切换。</p>
              <div class="card">
                <div class="row">
                  <div class="row-l"><div>保存目标</div><div class="row-d">切换不会丢草稿，只改变保存写到哪里</div></div>
                  <Select ariaLabel="作用范围" placement="bottom-end" value={scope()} onChange={(v) => setScope(v as "machine" | "project")}
                    options={[{ value: "machine", label: "本机（所有项目）" }, { value: "project", label: "当前项目", disabled: !props.workspaceId, hint: props.workspaceId ? undefined : "请先打开一个项目会话" }]} />
                </div>
                <Show when={props.listModels && props.setModelEnabled}>
                  <div class="row">
                    <ModelPoolDropdown load={props.listModels!} setEnabled={props.setModelEnabled!} setProviderContextWindow={props.setProviderContextWindow} setModelContextWindow={props.setModelContextWindow} loadCacheKeepalive={props.loadCacheKeepalive} saveCacheKeepalive={props.saveCacheKeepalive} bound={new Set(props.tiers.flatMap((t) => [t.primary, t.fallback].filter(Boolean).map((x) => `${x!.provider_id}/${x!.model_id}`)))} />
                  </div>
                </Show>
              </div>
              <Show when={tierRpcUnavailable()}><p class="inline-alert">当前服务不支持修改档位（tier.set 不可用）</p></Show>
              <Show when={scope() === "project" && projectTierStatus() === "loading"}><p role="status">正在读取项目档位…</p></Show>
              <Show when={scope() === "project" && projectTierStatus() === "error"}>
                <p class="inline-alert">无法读取项目档位。<button type="button" onClick={() => retryProjectTiers(n => n + 1)}>重试</button></p>
              </Show>
              <div class="tier-grid">
                <For each={TIER_ORDER}>
                  {(tier) => (
                    <div class="card tier-card" data-tier={tier}>
                      <div class="tier-head">
                        <strong>{TIER_LABELS[tier].zh}</strong>
                        <Show when={dirtyTiers().includes(tier)}><span class="tag ac">未保存</span></Show>
                      </div>
                      <div class="tier-row">
                        <span class="tier-k">主模型</span>
                        <div class="tier-v"><ModelChoice target={binding(tier).primary} providers={props.providers} pool={props.pool} disabled={tierUnavailable() || saving()} onChange={(t) => editTier(tier, "primary", t)} onConfigure={() => props.onSection("providers")} onRecheck={props.onRecheck} /></div>
                      </div>
                      <div class="tier-row">
                        <span class="tier-k">备选</span>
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
                    </div>
                  )}
                </For>
              </div>
              <Show when={ultraTiers()}>{tiers => <section aria-label="Ultra 角色档位">
                <h3>Ultra 角色档位</h3>
                <p class="lead">默认档位保存在本机；下方按上面选定的范围预览模型。只影响新建 Ultra 主会话和新成员；恢复成员沿用上次档位，派发时可指定其他档位。</p>
                <div class="card">
                  <For each={ULTRA_ROLES}>{([role, label]) => {
                    const target = () => binding(tiers()[role]).primary;
                    return <div class="row" data-ultra-role={role}>
                      <div class="row-l"><div>{label}</div>
                        <div class="row-d">{target().model_id
                          ? `${target().provider_id}/${target().model_id} · 默认思考：${thinkingLabel(target().default_thinking)}`
                          : "该档位未绑定模型"}</div>
                      </div>
                      <Select ariaLabel={`${label}默认档位`} value={tiers()[role]}
                        options={TIER_ORDER.map(t => ({ value: t, label: t }))}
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
              <Show when={props.chatgptAction}>{(action) => <ChatGptLogin action={action()} canManage={props.devices.canManage} />}</Show>
              <Show when={props.loadClaudeChannel && props.saveClaudeChannel}><ClaudeChannelSettings load={props.loadClaudeChannel!} save={props.saveClaudeChannel!} canManage={props.devices.canManage}/></Show>
            <ProvidersSection items={props.providers} onRecheck={(id) => void recheck(id)} busyId={checkBusy()} checkError={checkError()} canManage={props.devices.canManage} onSave={props.onSaveProvider} onDelete={props.deleteProvider} />
            </Show>

            <Show when={props.section === "mcp"}>
              <McpSettings load={props.loadMcp} save={props.saveMcp} reconnect={props.reconnectMcp} canManage={props.devices.canManage} onDirtyChange={setMcpDirty} />
            </Show>

            <Show when={props.section === "devices"}>
              <h3 class="group-h">当前设备</h3>
              <div class="card">
                <div class="row"><div class="row-l"><div>设备 ID</div></div><span class="mono">{props.devices.deviceId ? props.devices.deviceId.slice(0, 8) : "—"}</span></div>
                <div class="row"><div class="row-l"><div>权限</div></div><span>{describeScopes(props.devices.scopes)}</span></div>
                <div class="row"><div class="row-l"><div>连接</div></div><span>{props.devices.connected ? "已连接" : "未连接"}</span></div>
              </div>
              <Show when={props.devices.canManage} fallback={<p class="muted">当前设备没有管理（manage）权限，不能生成配对码或撤销设备。</p>}>
                <Devices {...props.devices} />
              </Show>
            </Show>

            <Show when={props.section === "appearance"}>
              <p class="lead">外观偏好只保存在这台设备的浏览器里，立即生效，不需要保存。</p>
              <div class="card">
                <div class="row">
                  <div class="row-l"><div>主题</div></div>
                  <div class="segmented" role="radiogroup" aria-label="主题">
                    <For each={[["dark", "深色"], ["light", "浅色"], ["system", "跟随系统"]] as Array<[ThemePref, string]>}>
                      {([id, label]) => <button type="button" role="radio" aria-checked={themePref() === id} class={themePref() === id ? "on" : ""} onClick={() => setThemePref(id)}>{label}</button>}
                    </For>
                  </div>
                </div>
                <div class="row">
                  <div class="row-l"><div>语言</div><div class="row-d">界面只用中文；英文界面将在这里切换，目前尚未提供</div></div>
                  <Select ariaLabel="界面语言" placement="bottom-end" value={langPref()} onChange={(v) => setLangPref(v as "zh" | "en")}
                    options={[{ value: "zh", label: "中文" }, { value: "en", label: "English", hint: "暂未提供", disabled: true }]} />
                </div>
                <div class="row">
                  <div class="row-l"><div>消息时间</div><div class="row-d">在每条消息旁显示发送时间，按本机时区</div></div>
                  <Toggle label="消息时间" checked={showTimePref()} onChange={setShowTimePref} />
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
                  <Toggle label="完成通知" checked={notifyPref()} onChange={(v) => void onToggleNotify(v)} />
                </div>
              </div>
            </Show>
          </div>
        </div>

        <div class={`savebar tone-${saving() ? "saving" : summary().tone}`} role="region" aria-label="保存">
          <div class="savebar-msg" role="status">
            <Show when={!saving()} fallback={<span>正在保存…</span>}>
              <Show when={dirtyLabels().length > 0} fallback={<span class="muted">{results().length > 0 ? "" : "没有未保存的改动"}</span>}>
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
          <button type="button" class="btn-secondary btn-sm" disabled={saving() || automationBusy() || dirtyLabels().length === 0} onClick={discard}>放弃</button>
          <button type="button" class="btn-primary btn-sm" disabled={saving() || automationBusy() || dirtyLabels().length === 0} onClick={() => void save()}>保存</button>
        </div>
      </div>
    </div>
  );
}

export { buildTierSetParams };
