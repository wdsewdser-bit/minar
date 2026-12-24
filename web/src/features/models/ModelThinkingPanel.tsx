import { createMemo, createSelector, createSignal, For, Show } from "solid-js";
import { Choices } from "../../components/Choices.tsx";
import { Icon } from "../../components/Icon.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { listHighlight } from "../../components/listHighlight.ts";
import { zhReason } from "../../lib/text.ts";
import type { ProviderStatus } from "../../rpc/wire.ts";
import type { ModelPoolItem, ThinkingLevel, TierBindingInfo, TierBindingTarget } from "../../types.ts";
import {
  autoThinkingReason,
  displayTarget,
  modelLabel,
  normalizeTarget,
  sessionThinkingChoices,
  unavailableProviderLabel,
} from "../providers/providerStatus.ts";
import { optionKey, providerModels, shortModelLabel, THINKING_LABELS, thinkingLabel } from "./modelLabels.ts";

export interface ModelThinkingProps {
  target: TierBindingTarget;
  providers: ProviderStatus[];
  pool?: ModelPoolItem[];
  tiers: TierBindingInfo[];
  tierReady: (tier: string) => boolean;
  tierValue?: string;
  tierAuto: boolean;
  tierAutoEnabled: boolean;
  thinkingAuto: boolean;
  thinkingAutoEnabled: boolean;
  thinkingBaseline?: string;
  disabled?: boolean;
  invalid?: boolean;
  summary: string;
  onModel: (t: TierBindingTarget) => void;
  onThinking: (level: ThinkingLevel) => void;
  onAutoThinking: () => void;
  onTier: (tier: string) => void;
  onRecheck: (id: string) => Promise<void>;
  onManageModels: () => void;
  onConfigure: () => void;
}

/** Inside of the layer: enabled models by provider, thinking for the current model, tier. */
export function ModelThinkingPanel(props: ModelThinkingProps) {
  const [query, setQuery] = createSignal("");
  const highlight = listHighlight();
  const optionRefs = new Map<string, HTMLButtonElement>();
  // The list can hold hundreds of models, and every row asks for these values.
  const selected = createMemo(() => props.providers.find((p) => p.provider_id === props.target.provider_id));
  const target = createMemo(() => displayTarget(props.target, selected()));
  const levels = () => sessionThinkingChoices(selected(), target().model_id, props.pool);
  const autoReason = () =>
    props.thinkingAutoEnabled ? autoThinkingReason(selected(), props.target.model_id, props.pool) : null;
  const groups = createMemo(() => {
    const q = query().trim().toLowerCase();
    return props.providers
      .map((p) => {
        let list = providerModels(p, props.pool);
        if (p.provider_id === target().provider_id && target().model_id && !list.includes(target().model_id))
          list = [target().model_id, ...list];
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
  });
  const total = () => props.providers.reduce((n, p) => n + providerModels(p, props.pool).length, 0);
  const pick = (p: ProviderStatus, m: string) => {
    props.onModel(normalizeTarget({ ...props.target, provider_id: p.provider_id, model_id: m }, p, props.pool));
  };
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
  const tierList = () => props.tiers.map((t) => t.tier);
  const thinkingChoices = () => (props.thinkingAutoEnabled ? (["auto", ...levels()] as const) : levels());
  return (
    <div class="mt-panel">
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
                <div class="select-group">
                  <span>{g().p.provider_id}</span>
                  <Show when={!g().p.available}>
                    <span class="warn-text" title={zhReason(g().p.reason)}>
                      {unavailableProviderLabel(g().p)}
                    </span>
                  </Show>
                  <button
                    type="button"
                    class="icon-btn mt-recheck"
                    aria-label={`重新检测 ${g().p.provider_id}`}
                    title={`重新检测（当前：${zhReason(g().p.reason)}）`}
                    onClick={() => void props.onRecheck(g().p.provider_id)}
                  >
                    <Icon name="refresh" size={12} />
                  </button>
                </div>
                <For each={g().list}>
                  {(m) => {
                    const key = optionKey(g().p.provider_id, m);
                    const on = () => g().p.provider_id === props.target.provider_id && m === target().model_id;
                    const isDisabled = () => props.disabled || !g().p.available;
                    return (
                      <button
                        ref={(el) => {
                          optionRefs.set(key, el);
                        }}
                        type="button"
                        role="option"
                        aria-selected={on()}
                        class={`menu-item select-option${on() ? " on" : ""}${isActive(key) ? " active" : ""}`}
                        disabled={isDisabled()}
                        onMouseEnter={() => {
                          if (!isDisabled()) highlight.hover(key);
                        }}
                        onMouseMove={() => {
                          if (!isDisabled()) highlight.hover(key);
                        }}
                        onClick={() => pick(g().p, m)}
                      >
                        <span class="select-label">{shortModelLabel(m, props.pool, g().p.provider_id, g().p)}</span>
                        <Show when={on() && props.invalid}>
                          <small class="warn-text">已失效</small>
                        </Show>
                        <Show when={g().p.models_supplemental?.includes(m)}>
                          <small class="menu-hint">列表未收录</small>
                        </Show>
                        <Show when={g().p.custom_models?.includes(m)}>
                          <small class="menu-hint">自定义</small>
                        </Show>
                        <Show when={on()}>
                          <Icon name="check" size={14} class="select-check" />
                        </Show>
                      </button>
                    );
                  }}
                </For>
              </>
            )}
          </KeyedFor>
        </div>
      </div>
      <div class="mt-sec">
        <div class="mt-h">
          <span>思考强度</span>
          <span class="muted">
            {props.target.model_id
              ? shortModelLabel(props.target.model_id, props.pool, props.target.provider_id, selected())
              : "未选模型"}
          </span>
        </div>
        <Choices
          label="思考强度"
          class="mt-levels"
          manual
          options={thinkingChoices()}
          value={props.thinkingAuto ? "auto" : target().default_thinking}
          onChange={(id) => (id === "auto" ? props.onAutoThinking() : props.onThinking(id))}
          disabled={(id) =>
            props.disabled ||
            (id === "auto" ? !!autoReason() || target().default_thinking === "persistent" : !selected()?.available)
          }
          attrs={(id) => ({
            title:
              id === "auto" ? (autoReason() ?? `自动（基准 ${thinkingLabel(props.thinkingBaseline)}）`) : undefined,
          })}
        >
          {(id) => (id === "auto" ? "自动" : THINKING_LABELS[id])}
        </Choices>
        <Show when={levels().length <= 1}>
          <p class="mt-note">
            此模型不支持调节思考强度
            {!levels().includes(props.target.default_thinking) && props.target.default_thinking
              ? `（已保存“${thinkingLabel(props.target.default_thinking)}”，对此模型不生效）`
              : ""}
          </p>
        </Show>
        <Show when={!levels().includes(props.target.default_thinking) && levels().length > 1}>
          <p class="mt-note">当前保存值“{thinkingLabel(props.target.default_thinking)}”不在此模型支持范围内</p>
        </Show>
      </div>
      <Show when={tierList().length > 0}>
        <div class="mt-sec">
          <div class="mt-h">
            <span>档位</span>
            <span class="muted">换档会改用该档绑定的模型</span>
          </div>
          <Choices
            label="会话档位"
            class="mt-levels"
            manual
            options={props.tierAutoEnabled ? ["auto", ...tierList()] : tierList()}
            value={props.tierAuto ? "auto" : props.tierValue}
            onChange={props.onTier}
            disabled={(id) => props.disabled || (id !== "auto" && !props.tierReady(id))}
            attrs={(id) => ({
              title:
                id === "auto"
                  ? undefined
                  : props.tierReady(id)
                    ? props.tiers.find((x) => x.tier === id)?.primary.model_id
                    : "未配置",
            })}
          >
            {(id) => (id === "auto" ? "自动" : id)}
          </Choices>
        </div>
      </Show>
    </div>
  );
}
