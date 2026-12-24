import { createEffect, createMemo, createSignal, For, on, Show } from "solid-js";
import { CommitInput } from "../../components/CommitInput.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { LoadError } from "../../components/LoadError.tsx";
import { Icon, Popover, Toggle } from "../../components/ui.tsx";
import { errorText } from "../../lib/errors.ts";
import type { FieldDrafts } from "../../lib/fieldDrafts.ts";
import {
  formatTokens,
  parseContextWindowInput,
  parseOutputLimitInput,
  type TokenInput,
  tokenInput,
} from "../../lib/format/tokens.ts";
import type { CacheKeepaliveConfig } from "../../rpc/wire.ts";
import type { ModelListResponse, ModelPoolItem, ProviderWindowInfo } from "../../types.ts";
import { modelLabel } from "../providers/providerStatus.ts";
import { formatDurationInput } from "../usage/cacheKeepalive.ts";
import type { createKeepaliveDraft } from "./drafts/createKeepaliveDraft.ts";
import {
  editOverride,
  type KeepaliveField,
  type KeepaliveTarget,
  overrideOf,
  overridePlaceholder,
} from "./keepaliveOverrides.ts";
import { DEFAULT_OUTPUT_TOKENS, outputSourceLabel } from "./outputLimit.ts";

/** The error of a change to a model, with what to do about it. */
export function modelToggleError(err: unknown): string {
  const raw = errorText(err);
  const code = (err as { codeName?: string } | null)?.codeName ?? raw;
  if (/MODEL_TIER_BOUND/.test(code) || /MODEL_TIER_BOUND/.test(raw))
    return "这个模型被档位绑定（主模型或备选），请先在下方改绑定再关闭";
  if (/FORBIDDEN/.test(raw)) return "当前设备没有管理权限，不能修改模型启用状态";
  return "修改失败：" + raw.split(/\r?\n/)[0];
}

const KEEPALIVE_INPUTS: ReadonlyArray<{
  field: KeepaliveField;
  name: string;
  hint: Record<"provider" | "model", string>;
}> = [
  {
    field: "ttl",
    name: "缓存时间",
    hint: {
      provider: "供应商缓存时间（支持 5m / 1h / 秒数，0=关闭，留空继承默认）",
      model: "模型缓存时间（支持 5m / 1h / 秒数，0=关闭，留空继承供应商/默认）",
    },
  },
  {
    field: "interval",
    name: "保活间隔",
    hint: {
      provider: "供应商保活间隔（≥30s 且小于缓存时间，留空继承全局/自动）",
      model: "模型保活间隔（≥30s 且小于缓存时间，留空继承供应商/全局/自动）",
    },
  },
  {
    field: "count",
    name: "保活次数",
    hint: {
      provider: "供应商保活次数上限（0~10000，留空继承全局）",
      model: "模型保活次数上限（0~10000，留空继承供应商/全局）",
    },
  },
];

function KeepaliveInputs(props: {
  config: CacheKeepaliveConfig;
  target: KeepaliveTarget;
  disabled: boolean;
  onCommit: (field: KeepaliveField, target: KeepaliveTarget, text: string) => void;
}) {
  const value = (field: KeepaliveField) => {
    const set = overrideOf(props.config, field, props.target);
    return field === "count" ? (set ?? "") : formatDurationInput(set);
  };
  return (
    <span class="pool-ka-group">
      <For each={KEEPALIVE_INPUTS}>
        {({ field, name, hint }) => (
          <CommitInput
            class="pool-ka-input"
            label={`${props.target.model ?? props.target.provider} ${name}`}
            title={hint[props.target.model === undefined ? "provider" : "model"]}
            placeholder={overridePlaceholder(props.config, field, props.target)}
            value={value(field)}
            disabled={props.disabled}
            onCommit={(text) => props.onCommit(field, props.target, text)}
          />
        )}
      </For>
    </span>
  );
}

/**
 * All models in one list, each with a switch and its limits. A model that is switched off is offered neither in the
 * chat nor for a tier. The server keeps the state, so the command line shows the same.
 */
export function ModelPoolDropdown(props: {
  load: () => Promise<ModelPoolItem[] | ModelListResponse>;
  setEnabled: (providerId: string, modelId: string, enabled: boolean) => Promise<void>;
  setProviderContextWindow?: (providerId: string, contextWindow: number | null) => Promise<void>;
  setModelContextWindow?: (providerId: string, modelId: string, contextWindow: number | null) => Promise<void>;
  /** `null` takes the limit of the model back. */
  setModelMaxOutput?: (providerId: string, modelId: string, tokens: number | null) => Promise<void>;
  fields: FieldDrafts;
  saving: boolean;
  keepalive: ReturnType<typeof createKeepaliveDraft>;
  /** `provider/model` of the models that a tier uses. They cannot be switched off. */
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
      setLoadError(errorText(e));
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
  const modelOutput = (m: ModelPoolItem) => props.fields.read("output:" + modelKey(m), m.max_output_override ?? null);
  /** A limit becomes a draft of the page; a text that is none is explained and stays in its field. */
  const editLimit = (
    owner: string,
    field: { key: string; name: string; saved: number | null | undefined },
    parsed: TokenInput,
    save: (tokens: number | null) => Promise<void>,
  ) => {
    if (!parsed.ok) {
      setError(owner + "：" + parsed.error);
      return;
    }
    setError("");
    const { value } = parsed;
    props.fields.edit(
      field.key,
      `${owner} ${field.name}`,
      field.saved ?? null,
      value,
      () => save(value),
      modelToggleError,
    );
  };
  const defaultTtl = (provider: string, list: ModelPoolItem[]): number =>
    list.find((m) => m.default_cache_ttl_secs != null)?.default_cache_ttl_secs ??
    (/^(claude|chatgpt|codex)/.test(provider) ? 3600 : 300);
  const editKeepalive = (field: KeepaliveField, target: KeepaliveTarget, text: string) => {
    const config = keepalive();
    if (!config || props.saving) return;
    const edited = editOverride(config, field, target, text);
    setError(edited.ok ? "" : `${target.model ?? target.provider}：${edited.error}`);
    if (edited.ok && edited.config !== config) props.keepalive.editOverrides(edited.config);
  };
  const Keepalive = (row: { target: KeepaliveTarget }) => (
    <Show when={props.keepalive.canSave() && keepalive()}>
      {(config) => (
        <KeepaliveInputs config={config()} target={row.target} disabled={props.saving} onCommit={editKeepalive} />
      )}
    </Show>
  );
  const shown = () =>
    items() ? `已启用 ${enabledCount()} / ${items()!.length} 个模型` : loadError() ? "模型读取失败" : "正在读取模型…";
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
        value={shown()}
        triggerClass="select-trigger pool-trigger"
        panelClass="pool-popover"
        placement="bottom-end"
        width={760}
        focusSelector="input"
        // The keyboard of a phone resizes and scrolls the page; typing into a field must not close the list.
        explicitDismissal
        label={
          <>
            <span class="select-v">{shown()}</span>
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
            <p class="pool-foot muted">
              没有已知输出上限的模型使用全局默认 {formatTokens(globalOutput())}
              ，在「功能与上下文」中修改。优先级：模型单独设置 &gt; 已知能力 &gt; 全局默认
            </p>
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
              <KeyedFor
                each={groups()}
                by={([provider]) => provider}
                fallback={
                  <Show when={items() || !loadError()}>
                    <p class="empty-hint">{items() ? "没有匹配的模型" : "正在读取…"}</p>
                  </Show>
                }
              >
                {(group) => {
                  const [provider] = group();
                  const list = () => group()[1];
                  return (
                    <>
                      <div class="select-group">
                        <span>{provider}</span>
                        <span class="muted">
                          {list().filter(isEnabled).length}/{list().length}
                        </span>
                        <span class="spacer" />
                        <Show when={props.setProviderContextWindow}>
                          <CommitInput
                            class="ctx-win-input"
                            label={`${provider} 通用上下文上限`}
                            title="供应商通用上下文上限（支持 k 后缀，留空继承全局）"
                            placeholder={`继承 ${formatTokens(globalWindow())}`}
                            value={tokenInput(providerWindow(provider))}
                            disabled={props.saving}
                            onCommit={(text) =>
                              editLimit(
                                provider,
                                {
                                  key: "provider:" + provider,
                                  name: "通用上下文上限",
                                  saved: providerWindows()[provider]?.context_window,
                                },
                                parseContextWindowInput(text),
                                (tokens) => props.setProviderContextWindow!(provider, tokens),
                              )
                            }
                          />
                        </Show>
                        <Keepalive target={{ provider, defaultTtl: defaultTtl(provider, list()) }} />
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
                      <KeyedFor each={list()} by={(m) => m.model_id}>
                        {(m) => {
                          // A draft is saved later, when a search may have taken the row away.
                          const { model_id } = m();
                          const key = `${provider}/${model_id}`;
                          const inheritedWindow = () => providerWindows()[provider]?.effective_window ?? globalWindow();
                          return (
                            <div class={`pool-item${!isEnabled(m()) ? " off" : ""}`}>
                              <span class="pool-name">
                                <span class="truncate">{m().display_name || modelLabel(model_id)}</span>
                                <Show when={props.bound.has(key)}>
                                  <span class="tag">档位使用中</span>
                                </Show>
                                <Show when={m().supports_vision}>
                                  <span class="tag">图片</span>
                                </Show>
                              </span>
                              <Show when={props.setModelContextWindow}>
                                <CommitInput
                                  class="ctx-win-input"
                                  label={`${model_id} 上下文上限`}
                                  title="模型单独上下文上限（支持 k 后缀，留空继承供应商/全局）"
                                  placeholder={`继承 ${formatTokens(inheritedWindow())}`}
                                  value={tokenInput(modelWindow(m()))}
                                  disabled={props.saving}
                                  onCommit={(text) =>
                                    editLimit(
                                      model_id,
                                      {
                                        key: "window:" + modelKey(m()),
                                        name: "上下文上限",
                                        saved: m().context_window_override,
                                      },
                                      parseContextWindowInput(text),
                                      (tokens) => props.setModelContextWindow!(provider, model_id, tokens),
                                    )
                                  }
                                />
                              </Show>
                              <Show when={props.setModelMaxOutput}>
                                <CommitInput
                                  class="ctx-win-input"
                                  label={`${model_id} 输出上限`}
                                  title={`模型单独输出上限（支持 k 后缀，留空使用${m().max_output_override == null ? "当前来源" : "已知能力/全局默认"}）。当前生效 ${formatTokens(m().max_output_tokens)}，来源：${outputSourceLabel(m().max_output_source)}`}
                                  placeholder={`输出 ${formatTokens(m().max_output_tokens)}`}
                                  value={tokenInput(modelOutput(m()))}
                                  disabled={props.saving}
                                  onCommit={(text) =>
                                    editLimit(
                                      model_id,
                                      {
                                        key: "output:" + modelKey(m()),
                                        name: "输出上限",
                                        saved: m().max_output_override,
                                      },
                                      parseOutputLimitInput(text),
                                      (tokens) => props.setModelMaxOutput!(provider, model_id, tokens),
                                    )
                                  }
                                />
                                <span class="tag" data-testid="output-source">
                                  输出 {formatTokens(m().max_output_tokens)} ·{" "}
                                  {outputSourceLabel(m().max_output_source)}
                                </span>
                              </Show>
                              <Keepalive
                                target={{
                                  provider,
                                  model: model_id,
                                  defaultTtl: m().default_cache_ttl_secs ?? defaultTtl(provider, list()),
                                }}
                              />
                              <Toggle
                                label={`启用 ${model_id}`}
                                checked={isEnabled(m())}
                                disabled={props.saving || (isEnabled(m()) && props.bound.has(key))}
                                onChange={(v) => void toggle(m(), v)}
                              />
                            </div>
                          );
                        }}
                      </KeyedFor>
                    </>
                  );
                }}
              </KeyedFor>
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
