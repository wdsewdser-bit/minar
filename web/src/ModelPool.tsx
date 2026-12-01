import { For, Show, createMemo, createSignal } from "solid-js";
import type { ModelListResponse, ModelPoolItem, ProviderWindowInfo } from "./types.ts";
import {
  formatDurationInput,
  formatDurationLabel,
  parseDurationInput,
  parseKeepaliveCountInput,
  thresholdSecs,
  type CacheKeepaliveConfig,
} from "./cacheKeepaliveCore.ts";
import { modelLabel } from "./providerCore.ts";
import { fmtTokens, parseContextWindowInput } from "./turnCore.ts";
import { Icon, Popover, Toggle } from "./ui.tsx";

/** 启用开关的错误码转成可操作的中文 / Actionable Chinese text for model.set_enabled errors. */
export function modelToggleError(err: unknown): string {
  const raw = err instanceof Error ? err.message : String(err);
  const code = (err as { codeName?: string } | null)?.codeName ?? raw;
  if (/MODEL_TIER_BOUND/.test(code) || /MODEL_TIER_BOUND/.test(raw)) return "这个模型被档位绑定（主模型或备选），请先在下方改绑定再关闭";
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
  loadCacheKeepalive?: () => Promise<CacheKeepaliveConfig>;
  saveCacheKeepalive?: (config: CacheKeepaliveConfig) => Promise<CacheKeepaliveConfig>;
  /** 被档位绑定的模型 provider/model 集合，开关旁标“档位使用中” / Models referenced by tier bindings. */
  bound: Set<string>;
}) {
  const [items, setItems] = createSignal<ModelPoolItem[] | null>(null);
  const [globalWindow, setGlobalWindow] = createSignal<number>(256_000);
  const [providerWindows, setProviderWindows] = createSignal<Record<string, ProviderWindowInfo>>({});
  const [keepalive, setKeepalive] = createSignal<CacheKeepaliveConfig | null>(null);
  const [query, setQuery] = createSignal("");
  const [busy, setBusy] = createSignal("");
  const [error, setError] = createSignal("");
  // 串行化保活配置保存，避免并发先读后写互相覆盖 / Serialize keepalive saves to prevent read-modify-write races.
  let keepaliveQueue: Promise<void> = Promise.resolve();
  const enqueueKeepaliveSave = (task: () => Promise<void>) => {
    const next = keepaliveQueue.then(task, task);
    keepaliveQueue = next.catch(() => {});
    return next;
  };
  const [loadError, setLoadError] = createSignal("");
  const reload = async () => {
    try {
      const [res, ka] = await Promise.all([
        props.load(),
        props.loadCacheKeepalive ? props.loadCacheKeepalive() : Promise.resolve(null),
      ]);
      if (Array.isArray(res)) {
        setItems(res);
      } else {
        setItems(res.items ?? []);
        if (typeof res.global_context_window === "number") setGlobalWindow(res.global_context_window);
        if (res.provider_windows) setProviderWindows(res.provider_windows);
      }
      if (ka) setKeepalive(ka);
      setLoadError("");
    } catch (e) {
      setLoadError(e instanceof Error ? e.message : String(e));
    }
  };
  void reload();
  const enabledCount = () => (items() ?? []).filter((m) => m.enabled !== false).length;
  const groups = createMemo(() => {
    const q = query().trim().toLowerCase();
    const map = new Map<string, ModelPoolItem[]>();
    for (const m of items() ?? []) {
      const label = m.display_name || modelLabel(m.model_id);
      if (q && !m.model_id.toLowerCase().includes(q) && !m.provider_id.toLowerCase().includes(q) && !label.toLowerCase().includes(q)) continue;
      (map.get(m.provider_id) ?? map.set(m.provider_id, []).get(m.provider_id)!).push(m);
    }
    return [...map.entries()];
  });
  const toggle = async (m: ModelPoolItem, enabled: boolean) => {
    const key = `${m.provider_id}/${m.model_id}`;
    setBusy(key); setError("");
    try {
      await props.setEnabled(m.provider_id, m.model_id, enabled);
      await reload();
    } catch (e) {
      setError(`${m.model_id}：${modelToggleError(e)}`);
      await reload();
    } finally { setBusy(""); }
  };
  const setGroup = async (provider: string, enabled: boolean) => {
    for (const m of (items() ?? []).filter((x) => x.provider_id === provider && (x.enabled !== false) !== enabled && !(enabled === false && props.bound.has(`${x.provider_id}/${x.model_id}`)))) await toggle(m, enabled);
  };
  const saveProviderWindow = async (provider: string, raw: string) => {
    if (!props.setProviderContextWindow) return;
    const parsed = parseContextWindowInput(raw);
    if (!parsed.ok) { setError(`${provider}：${parsed.error}`); return; }
    const cur = providerWindows()[provider]?.context_window ?? null;
    if (parsed.value === cur) { setError(""); return; }
    setBusy(`provider:${provider}`); setError("");
    try {
      await props.setProviderContextWindow(provider, parsed.value);
      await reload();
    } catch (e) {
      setError(`${provider}：${modelToggleError(e)}`);
    } finally { setBusy(""); }
  };
  const saveModelWindow = async (m: ModelPoolItem, raw: string) => {
    if (!props.setModelContextWindow) return;
    const parsed = parseContextWindowInput(raw);
    if (!parsed.ok) { setError(`${m.model_id}：${parsed.error}`); return; }
    const cur = m.context_window_override ?? null;
    if (parsed.value === cur) { setError(""); return; }
    const key = `${m.provider_id}/${m.model_id}`;
    setBusy(key); setError("");
    try {
      await props.setModelContextWindow(m.provider_id, m.model_id, parsed.value);
      await reload();
    } catch (e) {
      setError(`${m.model_id}：${modelToggleError(e)}`);
    } finally { setBusy(""); }
  };
  const providerDefaultTtl = (provider: string, list: ModelPoolItem[]): number =>
    list.find((m) => m.default_cache_ttl_secs != null)?.default_cache_ttl_secs
    ?? (/^(claude|chatgpt|codex)/.test(provider) ? 3600 : 300);
  const resolveEffInterval = (rawIv: number | null | undefined, effTtl: number): { secs: number; inherited: boolean } =>
    rawIv != null && rawIv >= 30 && effTtl > 0 && rawIv < effTtl
      ? { secs: rawIv, inherited: true }
      : { secs: thresholdSecs(effTtl), inherited: false };
  const saveProviderKeepalive = (provider: string, list: ModelPoolItem[], field: "ttl" | "interval" | "count", raw: string) => {
    if (!props.loadCacheKeepalive || !props.saveCacheKeepalive || !keepalive()) return;
    const parsed = field === "ttl"
      ? parseDurationInput(raw, { allowZero: true, min: 31, max: 604800 })
      : field === "interval"
        ? parseDurationInput(raw, { min: 30, max: 604799 })
        : parseKeepaliveCountInput(raw);
    if (!parsed.ok) { setError(`${provider}：${parsed.error}`); return; }
    const nextVal = parsed.value;
    void enqueueKeepaliveSave(async () => {
      try {
        const latest = await props.loadCacheKeepalive!();
        const mapKey = field === "ttl" ? "providers" : field === "interval" ? "provider_keepalive_intervals" : "provider_max_idle_keepalives";
        if ((latest[mapKey]?.[provider] ?? null) === nextVal) { setKeepalive(latest); setError(""); return; }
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
        setKeepalive(await props.saveCacheKeepalive!({ ...latest, [mapKey]: nextMap }));
      } catch (e) {
        setError(`${provider}：${modelToggleError(e)}`);
      }
    });
  };
  const saveModelKeepalive = (m: ModelPoolItem, list: ModelPoolItem[], field: "ttl" | "interval" | "count", raw: string) => {
    if (!props.loadCacheKeepalive || !props.saveCacheKeepalive || !keepalive()) return;
    const parsed = field === "ttl"
      ? parseDurationInput(raw, { allowZero: true, min: 31, max: 604800 })
      : field === "interval"
        ? parseDurationInput(raw, { min: 30, max: 604799 })
        : parseKeepaliveCountInput(raw);
    if (!parsed.ok) { setError(`${m.model_id}：${parsed.error}`); return; }
    const nextVal = parsed.value;
    void enqueueKeepaliveSave(async () => {
      try {
        const latest = await props.loadCacheKeepalive!();
        const mapKey = field === "ttl" ? "models" : field === "interval" ? "model_keepalive_intervals" : "model_max_idle_keepalives";
        if ((latest[mapKey]?.[m.provider_id]?.[m.model_id] ?? null) === nextVal) { setKeepalive(latest); setError(""); return; }
        if (field === "interval" && nextVal !== null) {
          const effTtl = latest.models[m.provider_id]?.[m.model_id] ?? latest.providers[m.provider_id] ?? m.default_cache_ttl_secs ?? providerDefaultTtl(m.provider_id, list);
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
        setKeepalive(await props.saveCacheKeepalive!({ ...latest, [mapKey]: outer }));
      } catch (e) {
        setError(`${m.model_id}：${modelToggleError(e)}`);
      }
    });
  };
  return (
    <div class="pool-row">
      <div class="row-l">
        <div>可用模型</div>
        <div class="row-d">关闭的模型在聊天栏“模型 · 思考”和档位选择里都会隐藏；历史会话不受影响。设置存在服务端，命令行与网页共用。</div>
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
        label={<><span class="select-v">{items() ? `已启用 ${enabledCount()} / ${items()!.length} 个模型` : "正在读取模型…"}</span><Icon name="down" size={13} class="select-caret" /></>}
      >
        {() => (
          <div class="pool-panel">
            <input class="mt-search" type="search" aria-label="搜索模型" placeholder="搜索模型或供应商" value={query()} onInput={(e) => setQuery(e.currentTarget.value)} />
            <Show when={error()}><p class="inline-alert" role="alert"><Icon name="alert" size={14} />{error()}</p></Show>
            <Show when={loadError()}><p class="inline-alert" role="alert">读取失败：{loadError()}</p></Show>
            <div class="pool-list">
              <For each={groups()} fallback={<p class="empty-hint">{items() ? "没有匹配的模型" : "正在读取…"}</p>}>
                {([provider, list]) => (
                  <>
                    <div class="select-group">
                      <span>{provider}</span>
                      <span class="muted">{list.filter((m) => m.enabled !== false).length}/{list.length}</span>
                      <span class="spacer" />
                      <Show when={props.setProviderContextWindow}>
                        <input
                          class="ctx-win-input"
                          type="text"
                          aria-label={`${provider} 通用上下文上限`}
                          title="供应商通用上下文上限（支持 k 后缀，留空继承全局）"
                          placeholder={`继承 ${fmtTokens(globalWindow())}`}
                          value={formatWindowValue(providerWindows()[provider]?.context_window)}
                          disabled={busy() === `provider:${provider}`}
                          onBlur={(e) => void saveProviderWindow(provider, e.currentTarget.value)}
                          onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); void saveProviderWindow(provider, e.currentTarget.value); } }}
                        />
                      </Show>
                      <Show when={props.loadCacheKeepalive && props.saveCacheKeepalive && Boolean(keepalive())}>
                        <span class="pool-ka-group">
                          <input
                            class="pool-ka-input"
                            type="text"
                            aria-label={`${provider} 缓存时间`}
                            title="供应商缓存时间（支持 5m / 1h / 秒数，0=关闭，留空继承默认）"
                            placeholder={`缓存 ${formatDurationLabel(providerDefaultTtl(provider, list))}`}
                            value={formatDurationInput(keepalive()?.providers[provider])}
                            onBlur={(e) => saveProviderKeepalive(provider, list, "ttl", e.currentTarget.value)}
                            onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); saveProviderKeepalive(provider, list, "ttl", e.currentTarget.value); } }}
                          />
                          <input
                            class="pool-ka-input"
                            type="text"
                            aria-label={`${provider} 保活间隔`}
                            title="供应商保活间隔（≥30s 且小于缓存时间，留空继承全局/自动）"
                            placeholder={(() => { const cfg = keepalive(); if (!cfg) return "自动"; const effTtl = cfg.providers[provider] ?? providerDefaultTtl(provider, list); const effIv = resolveEffInterval(cfg.keepalive_interval_secs, effTtl); return `${effIv.inherited ? "继承" : "自动"} ${formatDurationLabel(effIv.secs)}`; })()}
                            value={formatDurationInput(keepalive()?.provider_keepalive_intervals?.[provider])}
                            onBlur={(e) => saveProviderKeepalive(provider, list, "interval", e.currentTarget.value)}
                            onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); saveProviderKeepalive(provider, list, "interval", e.currentTarget.value); } }}
                          />
                          <input
                            class="pool-ka-input"
                            type="text"
                            aria-label={`${provider} 保活次数`}
                            title="供应商保活次数上限（0~10000，留空继承全局）"
                            placeholder={`次数 ${keepalive()?.max_idle_keepalives ?? 1}`}
                            value={keepalive()?.provider_max_idle_keepalives[provider] ?? ""}
                            onBlur={(e) => saveProviderKeepalive(provider, list, "count", e.currentTarget.value)}
                            onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); saveProviderKeepalive(provider, list, "count", e.currentTarget.value); } }}
                          />
                        </span>
                      </Show>
                      <button type="button" class="btn-link" onClick={() => void setGroup(provider, true)}>全开</button>
                      <button type="button" class="btn-link" onClick={() => void setGroup(provider, false)}>全关</button>
                    </div>
                    <For each={list}>
                      {(m) => {
                        const key = `${m.provider_id}/${m.model_id}`;
                        const pEff = providerWindows()[provider]?.effective_window ?? globalWindow();
                        return (
                          <div class={`pool-item${m.enabled === false ? " off" : ""}`}>
                            <span class="pool-name"><span class="truncate">{m.display_name || modelLabel(m.model_id)}</span>
                              <Show when={props.bound.has(key)}><span class="tag">档位使用中</span></Show>
                              <Show when={m.supports_vision}><span class="tag">图片</span></Show>
                            </span>
                            <Show when={props.setModelContextWindow}>
                              <input
                                class="ctx-win-input"
                                type="text"
                                aria-label={`${m.model_id} 上下文上限`}
                                title="模型单独上下文上限（支持 k 后缀，留空继承供应商/全局）"
                                placeholder={`继承 ${fmtTokens(pEff)}`}
                                value={formatWindowValue(m.context_window_override)}
                                disabled={busy() === key}
                                onBlur={(e) => void saveModelWindow(m, e.currentTarget.value)}
                                onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); void saveModelWindow(m, e.currentTarget.value); } }}
                              />
                            </Show>
                            <Show when={props.loadCacheKeepalive && props.saveCacheKeepalive && Boolean(keepalive())}>
                              <span class="pool-ka-group">
                                <input
                                  class="pool-ka-input"
                                  type="text"
                                  aria-label={`${m.model_id} 缓存时间`}
                                  title="模型缓存时间（支持 5m / 1h / 秒数，0=关闭，留空继承供应商/默认）"
                                  placeholder={(() => { const cfg = keepalive(); const pTtl = cfg?.providers[m.provider_id] ?? m.default_cache_ttl_secs ?? providerDefaultTtl(m.provider_id, list); return `继承 ${formatDurationLabel(pTtl)}`; })()}
                                  value={formatDurationInput(keepalive()?.models[m.provider_id]?.[m.model_id])}
                                  onBlur={(e) => saveModelKeepalive(m, list, "ttl", e.currentTarget.value)}
                                  onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); saveModelKeepalive(m, list, "ttl", e.currentTarget.value); } }}
                                />
                                <input
                                  class="pool-ka-input"
                                  type="text"
                                  aria-label={`${m.model_id} 保活间隔`}
                                  title="模型保活间隔（≥30s 且小于缓存时间，留空继承供应商/全局/自动）"
                                  placeholder={(() => { const cfg = keepalive(); if (!cfg) return "自动"; const pTtl = cfg.providers[m.provider_id] ?? m.default_cache_ttl_secs ?? providerDefaultTtl(m.provider_id, list); const effTtl = cfg.models[m.provider_id]?.[m.model_id] ?? pTtl; const pIvRaw = cfg.provider_keepalive_intervals?.[m.provider_id] ?? cfg.keepalive_interval_secs; const effIv = resolveEffInterval(pIvRaw, effTtl); return `${effIv.inherited ? "继承" : "自动"} ${formatDurationLabel(effIv.secs)}`; })()}
                                  value={formatDurationInput(keepalive()?.model_keepalive_intervals?.[m.provider_id]?.[m.model_id])}
                                  onBlur={(e) => saveModelKeepalive(m, list, "interval", e.currentTarget.value)}
                                  onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); saveModelKeepalive(m, list, "interval", e.currentTarget.value); } }}
                                />
                                <input
                                  class="pool-ka-input"
                                  type="text"
                                  aria-label={`${m.model_id} 保活次数`}
                                  title="模型保活次数上限（0~10000，留空继承供应商/全局）"
                                  placeholder={(() => { const cfg = keepalive(); return `继承 ${cfg?.provider_max_idle_keepalives[m.provider_id] ?? cfg?.max_idle_keepalives ?? 1}`; })()}
                                  value={keepalive()?.model_max_idle_keepalives[m.provider_id]?.[m.model_id] ?? ""}
                                  onBlur={(e) => saveModelKeepalive(m, list, "count", e.currentTarget.value)}
                                  onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); saveModelKeepalive(m, list, "count", e.currentTarget.value); } }}
                                />
                              </span>
                            </Show>
                            <Toggle label={`启用 ${m.model_id}`} checked={m.enabled !== false} disabled={busy() === key || (m.enabled !== false && props.bound.has(key))} onChange={(v) => void toggle(m, v)} />
                          </div>
                        );
                      }}
                    </For>
                  </>
                )}
              </For>
            </div>
            <p class="pool-foot muted">被档位绑定的模型不能关闭，先在下方改绑定。缓存时间支持 5m / 1h / 秒数（0=关闭），留空=继承；保活间隔需 ≥30s 且小于缓存时间。注：Claude / Anthropic 通道 wire 上仅支持 5m（300s）和 1h（3600s），填其它值会阻止保活并回退默认请求 TTL；其它通道仅影响保活计时。</p>
          </div>
        )}
      </Popover>
    </div>
  );
}
