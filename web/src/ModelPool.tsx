import { For, Show, createMemo, createSignal } from "solid-js";
import type { ModelListResponse, ModelPoolItem, ProviderWindowInfo } from "./types.ts";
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
  /** 被档位绑定的模型 provider/model 集合，开关旁标“档位使用中” / Models referenced by tier bindings. */
  bound: Set<string>;
}) {
  const [items, setItems] = createSignal<ModelPoolItem[] | null>(null);
  const [globalWindow, setGlobalWindow] = createSignal<number>(256_000);
  const [providerWindows, setProviderWindows] = createSignal<Record<string, ProviderWindowInfo>>({});
  const [query, setQuery] = createSignal("");
  const [busy, setBusy] = createSignal("");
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
        if (res.provider_windows) setProviderWindows(res.provider_windows);
      }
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
        width={420}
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
                            <Toggle label={`启用 ${m.model_id}`} checked={m.enabled !== false} disabled={busy() === key || (m.enabled !== false && props.bound.has(key))} onChange={(v) => void toggle(m, v)} />
                          </div>
                        );
                      }}
                    </For>
                  </>
                )}
              </For>
            </div>
            <p class="pool-foot muted">被档位绑定的模型不能关闭，先在下方改绑定。</p>
          </div>
        )}
      </Popover>
    </div>
  );
}
