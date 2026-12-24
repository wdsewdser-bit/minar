import { createEffect, createMemo, createSignal, For, on, Show } from "solid-js";
import type { createKeepaliveDraft } from "./CacheKeepaliveSettings.tsx";
import {
  formatDurationInput,
  formatDurationLabel,
  parseDurationInput,
  parseKeepaliveCountInput,
  thresholdSecs,
} from "./cacheKeepaliveCore.ts";
import { LoadError } from "./components/LoadError.tsx";
import {
  DEFAULT_OUTPUT_TOKENS,
  formatOutputLimit,
  outputSourceLabel,
  parseOutputLimitInput,
} from "./outputLimitCore.ts";
import { modelLabel } from "./providerCore.ts";
import type { FieldDrafts } from "./settingsDraft.ts";
import { fmtTokens, parseContextWindowInput } from "./turnCore.ts";
import type { ModelListResponse, ModelPoolItem, ProviderWindowInfo } from "./types.ts";
import { Icon, Popover, Toggle } from "./ui.tsx";

/** 启用开关的错误码转成可操作的中文 / Actionable Chinese text for model.set_enabled errors. */
export function modelToggleError(err: unknown): string {
  const raw = err instanceof Error ? err.message : String(err);
  const code = (err as { codeName?: string } | null)?.codeName ?? raw;
  if (/MODEL_TIER_BOUND/.test(code) || /MODEL_TIER_BOUND/.test(raw))
    return "这个模型被档位绑定（主模型或备选），请先在下方改绑定再关闭";
  if (/FORBIDDEN/.test(raw)) return "当前设备没有管理权限，不能修改模型启用状态";
  return "修改失败：" + raw.split(/\r?\n/)[0];
}

/**
 * 一个下拉汇总全部模型，每个模型带开关；关闭的模型在聊天栏和档位选择里都隐藏。
 * 状态存服务端（CLI 与网页共用），改完重读 model.list / tier.list /
 * One dropdown listing every model with a switch; disabled models are hidden from chat and tier pickers.
 */
function formatWindowValue(n: number | null | undefined): string {
  if (n == null) return "";
  return n >= 1000 && n % 1000 === 0 ? `${n / 1000}k` : String(n);
}

export function ModelPoolDropdown(props: {
  load: () => Promise<ModelPoolItem[] | ModelListResponse>;
  setEnabled: (providerId: string, modelId: string, enabled: boolean) => Promise<void>;
  setProviderContextWindow?: (providerId: string, contextWindow: number | null) => Promise<void>;
  setModelContextWindow?: (providerId: string, modelId: string, contextWindow: number | null) => Promise<void>;
  /** 保存某模型单独输出上限；null 清除 / Save a per-model output limit; null clears. */
  setModelMaxOutput?: (providerId: string, modelId: string, tokens: number | null) => Promise<void>;
  /** 保存全局默认输出上限；null 恢复默认 128k / Save the global default output limit; null restores 128k. */
  setGlobalMaxOutput?: (tokens: number | null) => Promise<void>;
  fields: FieldDrafts;
  saving: boolean;
  keepalive: ReturnType<typeof createKeepaliveDraft>;
  /** 被档位绑定的模型 provider/model 集合，开关旁标“档位使用中” / Models referenced by tier bindings. */
  bound: Set<string>;
}) {
  const [items, setItems] = createSignal<ModelPoolItem[] | null>(null);
  const [globalWindow, setGlobalWindow] = createSignal<number>(256_000);
  const [globalOutput, setGlobalOutput] = createSignal<number>(DEFAULT_OUTPUT_TOKENS);
  const [providerWindows, setProviderWindows] = createSignal<Record<string, ProviderWindowInfo>>({});
  const keepalive = createMemo(props.keepalive.preview);
  void props.keepalive.load();
  const [query, setQuery] = createSignal("");
  const [error, setError] = createSignal("");
  const [loadError, setLoadError] = createSignal("");
  const reload = async () => {
    try {
      const res = await props.load();
      if (Array.isArray(res)) {
        setItems(res);
      } else {
        setItems(res.items ?? []);
        if (typeof res.global_context_window === "number") setGlobalWindow(res.global_context_window);
        if (typeof res.global_max_output_tokens === "number") setGlobalOutput(res.global_max_output_tokens);
        if (res.provider_windows) setProviderWindows(res.provider_windows);
      }
      setLoadError("");
    } catch (e) {
      setLoadError(e instanceof Error ? e.message : String(e));
    }
  };
  createEffect(
    on(
      () => props.saving,
      (saving) => {
        if (!saving) void reload();
      },
    ),
  );
  const modelKey = (m: ModelPoolItem) => JSON.stringify([m.provider_id, m.model_id]);
  const isEnabled = (m: ModelPoolItem) => props.fields.read("enabled:" + modelKey(m), m.enabled !== false);
  const enabledCount = () => (items() ?? []).filter(isEnabled).length;
  const groups = createMemo(() => {
    const q = query().trim().toLowerCase();
    const map = new Map<string, ModelPoolItem[]>();
    for (const m of items() ?? []) {
      const label = m.display_name || modelLabel(m.model_id);
      if (
        q &&
        !m.model_id.toLowerCase().includes(q) &&
        !m.provider_id.toLowerCase().includes(q) &&
        !label.toLowerCase().includes(q)
      )
        continue;
      (map.get(m.provider_id) ?? map.set(m.provider_id, []).get(m.provider_id)!).push(m);
    }
    return [...map.entries()];
  });
  const toggle = (m: ModelPoolItem, enabled: boolean) => {
    props.fields.edit(
      "enabled:" + modelKey(m),
      m.model_id + " 启用状态",
      m.enabled !== false,
      enabled,
      () => props.setEnabled(m.provider_id, m.model_id, enabled),
      modelToggleError,
    );
  };
  const setGroup = (provider: string, enabled: boolean) => {
    for (const m of items() ?? []) {
      if (m.provider_id !== provider || isEnabled(m) === enabled) continue;
      if (!enabled && props.bound.has(m.provider_id + "/" + m.model_id)) continue;
      toggle(m, enabled);
    }
  };
  const providerWindow = (id: string) =>
    props.fields.read("provider:" + id, providerWindows()[id]?.context_window ?? null);
  const modelWindow = (m: ModelPoolItem) =>
    props.fields.read("window:" + modelKey(m), m.context_window_override ?? null);
  const saveProviderWindow = (provider: string, raw: string) => {
    const parsed = parseContextWindowInput(raw);
    if (!parsed.ok) {
      setError(provider + "：" + parsed.error);
      return;
    }
    setError("");
    props.fields.edit(
      "provider:" + provider,
      provider + " 通用上下文上限",
      providerWindows()[provider]?.context_window ?? null,
      parsed.value,
      () => props.setProviderContextWindow!(provider, parsed.value),
      modelToggleError,
    );
  };
  const modelOutput = (m: ModelPoolItem) => props.fields.read("output:" + modelKey(m), m.max_output_override ?? null);
  const saveModelOutput = (m: ModelPoolItem, raw: string) => {
    const parsed = parseOutputLimitInput(raw);
    if (!parsed.ok) {
      setError(m.model_id + "：" + parsed.error);
      return;
    }
    setError("");
    props.fields.edit(
      "output:" + modelKey(m),
      m.model_id + " 输出上限",
      m.max_output_override ?? null,
      parsed.value,
      () => props.setModelMaxOutput!(m.provider_id, m.model_id, parsed.value),
      modelToggleError,
    );
  };
  const globalOutputValue = () =>
    props.fields.read("output:global", globalOutput() === DEFAULT_OUTPUT_TOKENS ? null : globalOutput());
  const saveGlobalOutput = (raw: string) => {
    const parsed = parseOutputLimitInput(raw);
    if (!parsed.ok) {
      setError("默认输出上限：" + parsed.error);
      return;
    }
    setError("");
    const saved = globalOutput() === DEFAULT_OUTPUT_TOKENS ? null : globalOutput();
    props.fields.edit(
      "output:global",
      "默认输出上限",
      saved,
      parsed.value,
      () => props.setGlobalMaxOutput!(parsed.value),
      modelToggleError,
    );
  };
  const saveModelWindow = (m: ModelPoolItem, raw: string) => {
    const parsed = parseContextWindowInput(raw);
    if (!parsed.ok) {
      setError(m.model_id + "：" + parsed.error);
      return;
    }
    setError("");
    props.fields.edit(
      "window:" + modelKey(m),
      m.model_id + " 上下文上限",
      m.context_window_override ?? null,
      parsed.value,
      () => props.setModelContextWindow!(m.provider_id, m.model_id, parsed.value),
      modelToggleError,
    );
  };
  const providerDefaultTtl = (provider: string, list: ModelPoolItem[]): number =>
    list.find((m) => m.default_cache_ttl_secs != null)?.default_cache_ttl_secs ??
    (/^(claude|chatgpt|codex)/.test(provider) ? 3600 : 300);
  const resolveEffInterval = (
    rawIv: number | null | undefined,
    effTtl: number,
  ): { secs: number; inherited: boolean } =>
    rawIv != null && rawIv >= 30 && effTtl > 0 && rawIv < effTtl
      ? { secs: rawIv, inherited: true }
      : { secs: thresholdSecs(effTtl), inherited: false };
  const saveProviderKeepalive = (
    provider: string,
    list: ModelPoolItem[],
    field: "ttl" | "interval" | "count",
    raw: string,
  ) => {
    const latest = keepalive();
    if (!latest || props.saving) return;
    const parsed =
      field === "ttl"
        ? parseDurationInput(raw, { allowZero: true, min: 31, max: 604800 })
        : field === "interval"
          ? parseDurationInput(raw, { min: 30, max: 604799 })
          : parseKeepaliveCountInput(raw);
    if (!parsed.ok) {
      setError(`${provider}：${parsed.error}`);
      return;
    }
    const nextVal = parsed.value;
    const mapKey =
      field === "ttl"
        ? "providers"
        : field === "interval"
          ? "provider_keepalive_intervals"
          : "provider_max_idle_keepalives";
    if ((latest[mapKey]?.[provider] ?? null) === nextVal) {
      setError("");
      return;
    }
    if (field === "interval" && nextVal !== null) {
      const effTtl = latest.providers[provider] ?? providerDefaultTtl(provider, list);
      if (effTtl > 0 && nextVal >= effTtl) {
        setError(`${provider}：保活间隔必须小于对应缓存时间（${formatDurationLabel(effTtl)}）`);
        return;
      }
    }
    setError("");
    const nextMap = { ...(latest[mapKey] ?? {}) };
    if (nextVal === null) delete nextMap[provider];
    else nextMap[provider] = nextVal;
    props.keepalive.editOverrides({ ...latest, [mapKey]: nextMap });
  };
  const saveModelKeepalive = (
    m: ModelPoolItem,
    list: ModelPoolItem[],
    field: "ttl" | "interval" | "count",
    raw: string,
  ) => {
    const latest = keepalive();
    if (!latest || props.saving) return;
    const parsed =
      field === "ttl"
        ? parseDurationInput(raw, { allowZero: true, min: 31, max: 604800 })
        : field === "interval"
          ? parseDurationInput(raw, { min: 30, max: 604799 })
          : parseKeepaliveCountInput(raw);
    if (!parsed.ok) {
      setError(`${m.model_id}：${parsed.error}`);
      return;
    }
    const nextVal = parsed.value;
    const mapKey =
      field === "ttl" ? "models" : field === "interval" ? "model_keepalive_intervals" : "model_max_idle_keepalives";
    if ((latest[mapKey]?.[m.provider_id]?.[m.model_id] ?? null) === nextVal) {
      setError("");
      return;
    }
    if (field === "interval" && nextVal !== null) {
      const effTtl =
        latest.models[m.provider_id]?.[m.model_id] ??
        latest.providers[m.provider_id] ??
        m.default_cache_ttl_secs ??
        providerDefaultTtl(m.provider_id, list);
      if (effTtl > 0 && nextVal >= effTtl) {
        setError(`${m.model_id}：保活间隔必须小于对应缓存时间（${formatDurationLabel(effTtl)}）`);
        return;
      }
    }
    setError("");
    const outer = { ...(latest[mapKey] ?? {}) };
    const inner = { ...(outer[m.provider_id] ?? {}) };
    if (nextVal === null) {
      delete inner[m.model_id];
      if (Object.keys(inner).length === 0) delete outer[m.provider_id];
      else outer[m.provider_id] = inner;
    } else {
      inner[m.model_id] = nextVal;
      outer[m.provider_id] = inner;
    }
    props.keepalive.editOverrides({ ...latest, [mapKey]: outer });
  };
  return (
    <div class="pool-row">
      <div class="row-l">
        <div>可用模型</div>
        <div class="row-d">
          关闭的模型会从聊天和档位的备选列表隐藏，不会删除历史记录。设置存在服务端，命令行与网页共用。
        </div>
      </div>
      <Popover
        ariaLabel="管理可用模型"
        triggerClass="select-trigger pool-trigger"
        panelClass="pool-popover"
        placement="bottom-end"
        width={760}
        focusSelector="input"
        // 面板含搜索框和上限输入框：手机弹出软键盘会触发 resize/scroll，不能因此关闭
        explicitDismissal
        label={
          <>
            <span class="select-v">
              {items()
                ? `已启用 ${enabledCount()} / ${items()!.length} 个模型`
                : loadError()
                  ? "模型读取失败"
                  : "正在读取模型…"}
            </span>
            <Icon name="down" size={13} class="select-caret" />
          </>
        }
      >
        {() => (
          <div class="pool-panel">
            <input
              class="mt-search"
              type="search"
              aria-label="搜索模型"
              placeholder="搜索模型或供应商"
              value={query()}
              onInput={(e) => setQuery(e.currentTarget.value)}
            />
            <Show when={props.setGlobalMaxOutput}>
              <div class="pool-output-default">
                <label for="pool-default-output">默认输出上限</label>
                <input
                  id="pool-default-output"
                  class="ctx-win-input"
                  type="text"
                  aria-label="默认输出上限"
                  title="仅作用于没有已知输出上限数据的模型；单个模型可在下方单独设置（支持 k 后缀，留空恢复 128k）"
                  placeholder={formatOutputLimit(DEFAULT_OUTPUT_TOKENS)}
                  value={formatOutputLimit(globalOutputValue())}
                  disabled={props.saving}
                  onBlur={(e) => saveGlobalOutput(e.currentTarget.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") {
                      e.preventDefault();
                      saveGlobalOutput(e.currentTarget.value);
                    }
                  }}
                />
                <span class="muted">
                  当前 {fmtTokens(globalOutput())}；优先级：模型单独设置 &gt; 已知能力 &gt; 此默认值
                </span>
              </div>
            </Show>
            <Show when={error()}>
              <p class="inline-alert" role="alert">
                <Icon name="alert" size={14} />
                {error()}
              </p>
            </Show>
            <Show when={loadError()}>
              <LoadError message={"读取失败：" + loadError()} onRetry={() => void reload()} />
            </Show>
            <div class="pool-list">
              <For
                each={groups()}
                fallback={
                  <Show when={items() || !loadError()}>
                    <p class="empty-hint">{items() ? "没有匹配的模型" : "正在读取…"}</p>
                  </Show>
                }
              >
                {([provider, list]) => (
                  <>
                    <div class="select-group">
                      <span>{provider}</span>
                      <span class="muted">
                        {list.filter(isEnabled).length}/{list.length}
                      </span>
                      <span class="spacer" />
                      <Show when={props.setProviderContextWindow}>
                        <input
                          class="ctx-win-input"
                          type="text"
                          aria-label={`${provider} 通用上下文上限`}
                          title="供应商通用上下文上限（支持 k 后缀，留空继承全局）"
                          placeholder={`继承 ${fmtTokens(globalWindow())}`}
                          value={formatWindowValue(providerWindow(provider))}
                          disabled={props.saving}
                          onBlur={(e) => void saveProviderWindow(provider, e.currentTarget.value)}
                          onKeyDown={(e) => {
                            if (e.key === "Enter") {
                              e.preventDefault();
                              void saveProviderWindow(provider, e.currentTarget.value);
                            }
                          }}
                        />
                      </Show>
                      <Show when={props.keepalive.canSave() && Boolean(keepalive())}>
                        <span class="pool-ka-group">
                          <input
                            class="pool-ka-input"
                            type="text"
                            aria-label={`${provider} 缓存时间`}
                            title="供应商缓存时间（支持 5m / 1h / 秒数，0=关闭，留空继承默认）"
                            placeholder={`缓存 ${formatDurationLabel(providerDefaultTtl(provider, list))}`}
                            value={formatDurationInput(keepalive()?.providers[provider])}
                            disabled={props.saving}
                            onBlur={(e) => saveProviderKeepalive(provider, list, "ttl", e.currentTarget.value)}
                            onKeyDown={(e) => {
                              if (e.key === "Enter") {
                                e.preventDefault();
                                saveProviderKeepalive(provider, list, "ttl", e.currentTarget.value);
                              }
                            }}
                          />
                          <input
                            class="pool-ka-input"
                            type="text"
                            aria-label={`${provider} 保活间隔`}
                            title="供应商保活间隔（≥30s 且小于缓存时间，留空继承全局/自动）"
                            placeholder={(() => {
                              const cfg = keepalive();
                              if (!cfg) return "自动";
                              const effTtl = cfg.providers[provider] ?? providerDefaultTtl(provider, list);
                              const effIv = resolveEffInterval(cfg.keepalive_interval_secs, effTtl);
                              return `${effIv.inherited ? "继承" : "自动"} ${formatDurationLabel(effIv.secs)}`;
                            })()}
                            value={formatDurationInput(keepalive()?.provider_keepalive_intervals?.[provider])}
                            disabled={props.saving}
                            onBlur={(e) => saveProviderKeepalive(provider, list, "interval", e.currentTarget.value)}
                            onKeyDown={(e) => {
                              if (e.key === "Enter") {
                                e.preventDefault();
                                saveProviderKeepalive(provider, list, "interval", e.currentTarget.value);
                              }
                            }}
                          />
                          <input
                            class="pool-ka-input"
                            type="text"
                            aria-label={`${provider} 保活次数`}
                            title="供应商保活次数上限（0~10000，留空继承全局）"
                            placeholder={`次数 ${keepalive()?.max_idle_keepalives ?? 1}`}
                            value={keepalive()?.provider_max_idle_keepalives[provider] ?? ""}
                            disabled={props.saving}
                            onBlur={(e) => saveProviderKeepalive(provider, list, "count", e.currentTarget.value)}
                            onKeyDown={(e) => {
                              if (e.key === "Enter") {
                                e.preventDefault();
                                saveProviderKeepalive(provider, list, "count", e.currentTarget.value);
                              }
                            }}
                          />
                        </span>
                      </Show>
                      <button
                        type="button"
                        class="btn-link"
                        disabled={props.saving}
                        onClick={() => setGroup(provider, true)}
                      >
                        全开
                      </button>
                      <button
                        type="button"
                        class="btn-link"
                        disabled={props.saving}
                        onClick={() => setGroup(provider, false)}
                      >
                        全关
                      </button>
                    </div>
                    <For each={list}>
                      {(m) => {
                        const key = `${m.provider_id}/${m.model_id}`;
                        const pEff = providerWindows()[provider]?.effective_window ?? globalWindow();
                        return (
                          <div class={`pool-item${!isEnabled(m) ? " off" : ""}`}>
                            <span class="pool-name">
                              <span class="truncate">{m.display_name || modelLabel(m.model_id)}</span>
                              <Show when={props.bound.has(key)}>
                                <span class="tag">档位使用中</span>
                              </Show>
                              <Show when={m.supports_vision}>
                                <span class="tag">图片</span>
                              </Show>
                            </span>
                            <Show when={props.setModelContextWindow}>
                              <input
                                class="ctx-win-input"
                                type="text"
                                aria-label={`${m.model_id} 上下文上限`}
                                title="模型单独上下文上限（支持 k 后缀，留空继承供应商/全局）"
                                placeholder={`继承 ${fmtTokens(pEff)}`}
                                value={formatWindowValue(modelWindow(m))}
                                disabled={props.saving}
                                onBlur={(e) => void saveModelWindow(m, e.currentTarget.value)}
                                onKeyDown={(e) => {
                                  if (e.key === "Enter") {
                                    e.preventDefault();
                                    void saveModelWindow(m, e.currentTarget.value);
                                  }
                                }}
                              />
                            </Show>
                            <Show when={props.setModelMaxOutput}>
                              <input
                                class="ctx-win-input"
                                type="text"
                                aria-label={`${m.model_id} 输出上限`}
                                title={`模型单独输出上限（支持 k 后缀，留空使用${m.max_output_override == null ? "当前来源" : "已知能力/全局默认"}）。当前生效 ${fmtTokens(m.max_output_tokens)}，来源：${outputSourceLabel(m.max_output_source)}`}
                                placeholder={`输出 ${fmtTokens(m.max_output_tokens)}`}
                                value={formatOutputLimit(modelOutput(m))}
                                disabled={props.saving}
                                onBlur={(e) => saveModelOutput(m, e.currentTarget.value)}
                                onKeyDown={(e) => {
                                  if (e.key === "Enter") {
                                    e.preventDefault();
                                    saveModelOutput(m, e.currentTarget.value);
                                  }
                                }}
                              />
                              <span class="tag" data-testid="output-source">
                                输出 {fmtTokens(m.max_output_tokens)} · {outputSourceLabel(m.max_output_source)}
                              </span>
                            </Show>
                            <Show when={props.keepalive.canSave() && Boolean(keepalive())}>
                              <span class="pool-ka-group">
                                <input
                                  class="pool-ka-input"
                                  type="text"
                                  aria-label={`${m.model_id} 缓存时间`}
                                  title="模型缓存时间（支持 5m / 1h / 秒数，0=关闭，留空继承供应商/默认）"
                                  placeholder={(() => {
                                    const cfg = keepalive();
                                    const pTtl =
                                      cfg?.providers[m.provider_id] ??
                                      m.default_cache_ttl_secs ??
                                      providerDefaultTtl(m.provider_id, list);
                                    return `继承 ${formatDurationLabel(pTtl)}`;
                                  })()}
                                  value={formatDurationInput(keepalive()?.models[m.provider_id]?.[m.model_id])}
                                  disabled={props.saving}
                                  onBlur={(e) => saveModelKeepalive(m, list, "ttl", e.currentTarget.value)}
                                  onKeyDown={(e) => {
                                    if (e.key === "Enter") {
                                      e.preventDefault();
                                      saveModelKeepalive(m, list, "ttl", e.currentTarget.value);
                                    }
                                  }}
                                />
                                <input
                                  class="pool-ka-input"
                                  type="text"
                                  aria-label={`${m.model_id} 保活间隔`}
                                  title="模型保活间隔（≥30s 且小于缓存时间，留空继承供应商/全局/自动）"
                                  placeholder={(() => {
                                    const cfg = keepalive();
                                    if (!cfg) return "自动";
                                    const pTtl =
                                      cfg.providers[m.provider_id] ??
                                      m.default_cache_ttl_secs ??
                                      providerDefaultTtl(m.provider_id, list);
                                    const effTtl = cfg.models[m.provider_id]?.[m.model_id] ?? pTtl;
                                    const pIvRaw =
                                      cfg.provider_keepalive_intervals?.[m.provider_id] ?? cfg.keepalive_interval_secs;
                                    const effIv = resolveEffInterval(pIvRaw, effTtl);
                                    return `${effIv.inherited ? "继承" : "自动"} ${formatDurationLabel(effIv.secs)}`;
                                  })()}
                                  value={formatDurationInput(
                                    keepalive()?.model_keepalive_intervals?.[m.provider_id]?.[m.model_id],
                                  )}
                                  disabled={props.saving}
                                  onBlur={(e) => saveModelKeepalive(m, list, "interval", e.currentTarget.value)}
                                  onKeyDown={(e) => {
                                    if (e.key === "Enter") {
                                      e.preventDefault();
                                      saveModelKeepalive(m, list, "interval", e.currentTarget.value);
                                    }
                                  }}
                                />
                                <input
                                  class="pool-ka-input"
                                  type="text"
                                  aria-label={`${m.model_id} 保活次数`}
                                  title="模型保活次数上限（0~10000，留空继承供应商/全局）"
                                  placeholder={(() => {
                                    const cfg = keepalive();
                                    return `继承 ${cfg?.provider_max_idle_keepalives[m.provider_id] ?? cfg?.max_idle_keepalives ?? 1}`;
                                  })()}
                                  value={keepalive()?.model_max_idle_keepalives[m.provider_id]?.[m.model_id] ?? ""}
                                  disabled={props.saving}
                                  onBlur={(e) => saveModelKeepalive(m, list, "count", e.currentTarget.value)}
                                  onKeyDown={(e) => {
                                    if (e.key === "Enter") {
                                      e.preventDefault();
                                      saveModelKeepalive(m, list, "count", e.currentTarget.value);
                                    }
                                  }}
                                />
                              </span>
                            </Show>
                            <Toggle
                              label={`启用 ${m.model_id}`}
                              checked={isEnabled(m)}
                              disabled={props.saving || (isEnabled(m) && props.bound.has(key))}
                              onChange={(v) => void toggle(m, v)}
                            />
                          </div>
                        );
                      }}
                    </For>
                  </>
                )}
              </For>
            </div>
            <p class="pool-foot muted">
              被档位绑定的模型不能关闭，先在下方改绑定。缓存时间支持 5m / 1h / 秒数（0=关闭），留空=继承；保活间隔需
              ≥30s 且小于缓存时间。注：Claude / Anthropic 通道 wire 上仅支持 5m（300s）和
              1h（3600s），填其它值会阻止保活并回退默认请求 TTL；其它通道仅影响保活计时。
            </p>
          </div>
        )}
      </Popover>
    </div>
  );
}
