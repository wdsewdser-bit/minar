import { createMemo, createSelector, createSignal, For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { listHighlight } from "../../components/listHighlight.ts";
import { zhReason } from "../../lib/text.ts";
import type { ProviderStatus } from "../../rpc/wire.ts";
import type { ModelPoolItem, TierBindingTarget } from "../../types.ts";
import { displayTarget, modelLabel, normalizeTarget, unavailableProviderLabel } from "../providers/providerStatus.ts";
import { optionKey, providerModels, shortModelLabel } from "./modelLabels.ts";

export interface EnabledModelsProps {
  target: TierBindingTarget;
  /** The provider of the target, as long as it is configured. */
  selected?: ProviderStatus;
  providers: ProviderStatus[];
  pool?: ModelPoolItem[];
  disabled?: boolean;
  /** The chosen model can no longer be used. */
  invalid?: boolean;
  onModel: (target: TierBindingTarget) => void;
  onRecheck: (id: string) => Promise<void>;
  onManageModels: () => void;
  onConfigure: () => void;
}

/** The models that match the search, by provider. The current one is listed even when it is not enabled. */
function modelGroups(props: EnabledModelsProps, current: TierBindingTarget, query: string) {
  const q = query.trim().toLowerCase();
  return props.providers
    .map((p) => {
      let list = providerModels(p, props.pool);
      if (p.provider_id === current.provider_id && current.model_id && !list.includes(current.model_id))
        list = [current.model_id, ...list];
      if (q)
        list = list.filter(
          (m) =>
            m.toLowerCase().includes(q) ||
            modelLabel(m, props.pool, p.provider_id, p).toLowerCase().includes(q) ||
            p.provider_id.toLowerCase().includes(q),
        );
      return { p, list };
    })
    .filter((g) => g.list.length > 0);
}

/** The list of models to choose from, with a search once it is long. */
export function EnabledModels(props: EnabledModelsProps) {
  const [query, setQuery] = createSignal("");
  const highlight = listHighlight();
  const optionRefs = new Map<string, HTMLButtonElement>();
  // The list can hold hundreds of models, and every row asks for these values.
  const target = createMemo(() => displayTarget(props.target, props.selected));
  const groups = createMemo(() => modelGroups(props, target(), query()));
  const total = () => props.providers.reduce((n, p) => n + providerModels(p, props.pool).length, 0);
  const pick = (p: ProviderStatus, m: string) =>
    props.onModel(normalizeTarget({ ...props.target, provider_id: p.provider_id, model_id: m }, p, props.pool));
  const enabledOptions = createMemo(
    () =>
      new Map(
        props.disabled
          ? []
          : groups()
              .filter((g) => g.p.available)
              .flatMap((g) => g.list.map((m) => [optionKey(g.p.provider_id, m), { p: g.p, m }])),
      ),
  );
  const enabledKeys = createMemo(() => [...enabledOptions().keys()]);
  const activeKey = createMemo(() => highlight.active(enabledKeys()));
  const isActive = createSelector(activeKey);
  const onListKeyDown = (e: KeyboardEvent) => {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      const keys = enabledKeys();
      if (keys.length === 0) return;
      e.preventDefault();
      const nextKey = highlight.move(keys, e.key === "ArrowDown" ? 1 : -1);
      if (nextKey) optionRefs.get(nextKey)?.scrollIntoView?.({ block: "nearest" });
      return;
    }
    if (e.key === "Enter") {
      const hit = enabledOptions().get(activeKey() ?? "");
      if (hit) {
        e.preventDefault();
        pick(hit.p, hit.m);
      }
    }
  };
  return (
    <div class="mt-sec">
      <div class="mt-h">
        <span>模型</span>
        <button type="button" class="btn-link" onClick={props.onManageModels}>
          管理模型
        </button>
      </div>
      <Show when={total() > 8}>
        <input
          class="mt-search"
          type="search"
          aria-label="搜索模型"
          placeholder="搜索模型"
          value={query()}
          onInput={(e) => setQuery(e.currentTarget.value)}
          onKeyDown={onListKeyDown}
        />
      </Show>
      <div
        class="mt-models"
        role="listbox"
        aria-label="已启用模型"
        onMouseLeave={() => highlight.leave()}
        onKeyDown={onListKeyDown}
      >
        <KeyedFor
          each={groups()}
          by={(g) => g.p.provider_id}
          fallback={
            <p class="empty-hint">
              没有可用模型。
              <button type="button" class="btn-link" onClick={props.onConfigure}>
                去配置供应商
              </button>
            </p>
          }
        >
          {(g) => (
            <>
              <ProviderHead provider={g().p} onRecheck={props.onRecheck} />
              <For each={g().list}>
                {(m) => {
                  const key = optionKey(g().p.provider_id, m);
                  const isDisabled = () => props.disabled || !g().p.available;
                  return (
                    <ModelRow
                      ref={(el) => {
                        optionRefs.set(key, el);
                      }}
                      model={m}
                      provider={g().p}
                      pool={props.pool}
                      on={g().p.provider_id === props.target.provider_id && m === target().model_id}
                      active={isActive(key)}
                      invalid={props.invalid}
                      disabled={isDisabled()}
                      onHover={() => {
                        if (!isDisabled()) highlight.hover(key);
                      }}
                      onPick={() => pick(g().p, m)}
                    />
                  );
                }}
              </For>
            </>
          )}
        </KeyedFor>
      </div>
    </div>
  );
}

/** The provider above its models: whether it can be used, and a button that checks it again. */
function ProviderHead(props: { provider: ProviderStatus; onRecheck: (id: string) => Promise<void> }) {
  return (
    <div class="select-group">
      <span>{props.provider.provider_id}</span>
      <Show when={!props.provider.available}>
        <span class="warn-text" title={zhReason(props.provider.reason)}>
          {unavailableProviderLabel(props.provider)}
        </span>
      </Show>
      <button
        type="button"
        class="icon-btn mt-recheck"
        aria-label={`重新检测 ${props.provider.provider_id}`}
        title={`重新检测（当前：${zhReason(props.provider.reason, props.provider.available)}）`}
        onClick={() => void props.onRecheck(props.provider.provider_id)}
      >
        <Icon name="refresh" size={12} />
      </button>
    </div>
  );
}

function ModelRow(props: {
  ref: (el: HTMLButtonElement) => void;
  model: string;
  provider: ProviderStatus;
  pool?: ModelPoolItem[];
  /** This is the chosen model. */
  on: boolean;
  active: boolean;
  invalid?: boolean;
  disabled?: boolean;
  onHover: () => void;
  onPick: () => void;
}) {
  return (
    <button
      ref={props.ref}
      type="button"
      role="option"
      aria-selected={props.on}
      class={`menu-item select-option${props.on ? " on" : ""}${props.active ? " active" : ""}`}
      disabled={props.disabled}
      onMouseEnter={props.onHover}
      onMouseMove={props.onHover}
      onClick={props.onPick}
    >
      <span class="select-label">
        {shortModelLabel(props.model, props.pool, props.provider.provider_id, props.provider)}
      </span>
      <Show when={props.on && props.invalid}>
        <small class="warn-text">已失效</small>
      </Show>
      <Show when={props.provider.models_supplemental?.includes(props.model)}>
        <small class="menu-hint">列表未收录</small>
      </Show>
      <Show when={props.provider.custom_models?.includes(props.model)}>
        <small class="menu-hint">自定义</small>
      </Show>
      <Show when={props.on}>
        <Icon name="check" size={14} class="select-check" />
      </Show>
    </button>
  );
}
