import { For, Show, createMemo, createSignal } from "solid-js";
import type { ModelPoolItem } from "./types.ts";
import { modelLabel } from "./providerCore.ts";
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
export function ModelPoolDropdown(props: {
  load: () => Promise<ModelPoolItem[]>;
  setEnabled: (providerId: string, modelId: string, enabled: boolean) => Promise<void>;
  /** 被档位绑定的模型 provider/model 集合，开关旁标“档位使用中” / Models referenced by tier bindings. */
  bound: Set<string>;
}) {
  const [items, setItems] = createSignal<ModelPoolItem[] | null>(null);
  const [query, setQuery] = createSignal("");
  const [busy, setBusy] = createSignal("");
  const [error, setError] = createSignal("");
  const [loadError, setLoadError] = createSignal("");
  const reload = async () => {
    try { setItems(await props.load()); setLoadError(""); } catch (e) { setLoadError(e instanceof Error ? e.message : String(e)); }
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
                      <button type="button" class="btn-link" onClick={() => void setGroup(provider, true)}>全开</button>
                      <button type="button" class="btn-link" onClick={() => void setGroup(provider, false)}>全关</button>
                    </div>
                    <For each={list}>
                      {(m) => {
                        const key = `${m.provider_id}/${m.model_id}`;
                        return (
                          <div class={`pool-item${m.enabled === false ? " off" : ""}`}>
                            <span class="pool-name"><span class="truncate">{m.display_name || modelLabel(m.model_id)}</span>
                              <Show when={props.bound.has(key)}><span class="tag">档位使用中</span></Show>
                              <Show when={m.supports_vision}><span class="tag">图片</span></Show>
                            </span>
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
