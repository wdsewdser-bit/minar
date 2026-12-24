import { createMemo, createSelector, createSignal, For, Show } from "solid-js";
import { Choices } from "../../components/Choices.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { listHighlight } from "../../components/listHighlight.ts";
import { Icon, Popover, Select, type SelectOption } from "../../components/ui.tsx";
import { zhReason } from "../../lib/text.ts";
import type { ProviderStatus } from "../../rpc/wire.ts";
import type { ModelPoolItem, ThinkingLevel, TierBindingInfo, TierBindingTarget } from "../../types.ts";
import {
  autoThinkingReason,
  displayTarget,
  modelChoices,
  modelLabel,
  modelOptionLabel,
  normalizeTarget,
  sessionThinkingChoices,
  thinkingChoices,
  unavailableProviderLabel,
} from "../providers/providerStatus.ts";

export const THINKING_LABELS: Record<ThinkingLevel, string> = {
  off: "关闭",
  low: "低",
  medium: "中",
  high: "高",
  xhigh: "极高",
  max: "最高",
  persistent: "∞ 持久",
};
export const thinkingLabel = (level: string | undefined) =>
  level && level in THINKING_LABELS ? THINKING_LABELS[level as ThinkingLevel] : (level ?? "");

const SEP = "\u0001";
const optionKey = (provider: string, model: string) => provider + SEP + model;

/** 某供应商在可选池里的模型：有共享启用池就用它，否则用发现列表 / Enabled pool models for a provider. */
export function providerModels(p: ProviderStatus | undefined, pool?: ModelPoolItem[]): string[] {
  if (!p) return [];
  if (pool)
    return [
      ...new Set(pool.filter((m) => m.provider_id === p.provider_id && m.enabled !== false).map((m) => m.model_id)),
    ];
  return modelChoices(p);
}

/** 模型简称：优先查统一能力表显示名，Claude 去掉括号里的 ID / Short model label. */
export const shortModelLabel = (id: string, pool?: ModelPoolItem[], providerId?: string, p?: ProviderStatus) =>
  modelLabel(id, pool, providerId, p).replace(/\s\(.*\)$/, "");

/**
 * 按供应商分组的模型下拉 + 思考强度 + 供应商状态 / Provider-grouped model picker with thinking and status.
 * 当前保存但不在可选池里的模型仍保留并标“当前保存值” / The saved model stays selectable even when hidden.
 */
export function ModelChoice(props: {
  target: TierBindingTarget;
  providers: ProviderStatus[];
  pool?: ModelPoolItem[];
  disabled?: boolean;
  compact?: boolean;
  autoThinkingEnabled?: boolean;
  autoThinking?: boolean;
  thinkingBaseline?: TierBindingTarget["default_thinking"];
  inherit?: { label: string; onSelect: () => void };
  onAutoThinking?: () => void;
  onChange: (t: TierBindingTarget) => void;
  onConfigure: () => void;
  onRecheck: (id: string) => Promise<void>;
}) {
  const selected = () => props.providers.find((p) => p.provider_id === props.target.provider_id);
  const models = () => providerModels(selected(), props.pool);
  const target = () => displayTarget(props.target, selected());
  const levels = () => thinkingChoices(selected(), target().model_id, props.pool);
  const unverified = () => !!target().model_id && !models().includes(target().model_id);
  const remembered = new Map<string, TierBindingTarget>();
  const inherited = () => !!props.inherit && !props.target.model_id;
  const choose = (value: string) => {
    if (value === "inherit" && props.inherit) return props.inherit.onSelect();
    const at = value.indexOf(SEP);
    if (at < 0) return;
    const providerId = value.slice(0, at);
    const modelId = value.slice(at + 1);
    const p = props.providers.find((x) => x.provider_id === providerId);
    if (providerId !== props.target.provider_id) {
      remembered.set(props.target.provider_id, { ...props.target });
      const back = remembered.get(providerId);
      props.onChange(
        normalizeTarget(
          back && back.model_id === modelId ? back : { ...props.target, provider_id: providerId, model_id: modelId },
          p,
          props.pool,
        ),
      );
      return;
    }
    props.onChange(normalizeTarget({ ...props.target, model_id: modelId }, p, props.pool));
  };
  const autoReason = () =>
    props.autoThinkingEnabled ? autoThinkingReason(selected(), props.target.model_id, props.pool) : null;
  const modelOptions = (): SelectOption[] =>
    props.providers.flatMap((p) => {
      const group = p.available ? p.provider_id : `${p.provider_id} · 不可用`;
      const list: SelectOption[] = [];
      if (p.provider_id === target().provider_id && unverified())
        list.push({
          value: optionKey(p.provider_id, target().model_id),
          label: `${modelOptionLabel(target().model_id, p, props.pool)} · 当前保存值`,
          group,
        });
      for (const m of providerModels(p, props.pool))
        list.push({
          value: optionKey(p.provider_id, m),
          label: modelOptionLabel(m, p, props.pool),
          disabled: !p.available,
          group,
          hint: p.available ? undefined : zhReason(p.reason),
        });
      return list;
    });
  const thinkingOptions = (): SelectOption[] => [
    ...(props.autoThinkingEnabled
      ? [
          {
            value: "auto",
            label: `自动（基准 ${thinkingLabel(props.thinkingBaseline ?? props.target.default_thinking)}）`,
            disabled: !!autoReason(),
            hint: autoReason() ?? undefined,
          },
        ]
      : []),
    ...(!levels().includes(props.target.default_thinking)
      ? [
          {
            value: props.target.default_thinking,
            label: `${thinkingLabel(props.target.default_thinking)}（当前）`,
            hint: "当前保存值；此模型未声明支持该强度",
          },
        ]
      : []),
    ...levels().map((t) => ({ value: t, label: THINKING_LABELS[t] })),
  ];

  return (
    <Show
      when={props.providers.some((p) => p.available)}
      fallback={
        <span class="mc-warn warn-text">
          未配置可用供应商
          <button type="button" class="btn-link" onClick={props.onConfigure}>
            去配置供应商
          </button>
        </span>
      }
    >
      <span class={props.compact ? "mc mc-compact" : "mc"}>
        <Select
          class="mc-model"
          ariaLabel="模型"
          prefix={props.compact ? undefined : "模型"}
          placeholder="选择模型"
          width={320}
          disabled={props.disabled}
          value={inherited() ? "inherit" : optionKey(target().provider_id, target().model_id)}
          options={
            props.inherit ? [{ value: "inherit", label: props.inherit.label }, ...modelOptions()] : modelOptions()
          }
          onChange={choose}
          title={
            inherited()
              ? props.inherit?.label
              : selected()
                ? `${selected()!.provider_id}：${zhReason(selected()!.reason)}`
                : "供应商未配置"
          }
        />
        <Show when={!inherited()}>
          <Select
            class="mc-thinking"
            ariaLabel="思考强度"
            prefix="思考"
            width={220}
            disabled={props.disabled || !selected()?.available}
            value={props.autoThinkingEnabled && props.autoThinking ? "auto" : target().default_thinking}
            options={thinkingOptions()}
            onChange={(v) =>
              v === "auto"
                ? props.onAutoThinking?.()
                : props.onChange({ ...target(), default_thinking: v as TierBindingTarget["default_thinking"] })
            }
          />
        </Show>
        <Show when={selected()}>
          {(p) => (
            <button
              type="button"
              class="icon-btn mc-recheck"
              disabled={props.disabled}
              aria-label={`重新检测 ${p().provider_id}`}
              title={`重新检测 ${p().provider_id}（当前：${zhReason(p().reason)}）`}
              onClick={() => void props.onRecheck(p().provider_id)}
            >
              <Icon name="refresh" size={14} />
            </button>
          )}
        </Show>
      </span>
      <Show
        when={
          !inherited() &&
          (unverified() ||
            selected()?.models_source === "fallback" ||
            selected()?.models_error ||
            !selected()?.available ||
            autoReason())
        }
      >
        <span class="mc-warn">
          <Show when={!selected()?.available}>
            <span class="warn-text">{zhReason(selected()?.reason ?? "供应商未配置")}</span>
            <button type="button" class="btn-link" onClick={props.onConfigure}>
              供应商与账户
            </button>
          </Show>
          <Show when={unverified()}>
            <span class="warn-text">当前模型不在可选列表（已隐藏或未验证）</span>
          </Show>
          <Show when={selected()?.models_source === "fallback"}>
            <span class="tag">回退列表</span>
          </Show>
          <Show when={selected()?.models_error}>
            <label class="inline-field">
              <span>手动输入模型 ID（拉取失败，未验证）</span>
              <input
                aria-label="未验证模型"
                value={props.target.model_id}
                disabled={props.disabled}
                onChange={(e) =>
                  props.onChange(
                    normalizeTarget({ ...props.target, model_id: e.currentTarget.value }, selected(), props.pool),
                  )
                }
              />
            </label>
          </Show>
          <Show when={autoReason()}>
            <span class="muted">自动不可用：{autoReason()}</span>
          </Show>
        </span>
      </Show>
    </Show>
  );
}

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

/** 输入框里的“模型 · 思考”胶囊，点开是弹层 / The “model · thinking” pill inside the composer. */
export function ModelThinkingPill(props: ModelThinkingProps) {
  const label = () => {
    const m = props.target.model_id
      ? shortModelLabel(
          props.target.model_id,
          props.pool,
          props.target.provider_id,
          props.providers.find((p) => p.provider_id === props.target.provider_id),
        )
      : "未选模型";
    const t = props.thinkingAuto ? "自动" : thinkingLabel(props.target.default_thinking);
    return `${m} · ${t}`;
  };
  return (
    <Popover
      ariaLabel="模型与思考"
      value={props.invalid ? `${label()}，已失效` : label()}
      title={props.summary}
      triggerClass={`mt-pill${props.invalid ? " invalid" : ""}`}
      panelClass="mt-popover"
      placement="top-end"
      explicitDismissal
      width={340}
      disabled={!props.providers.length}
      label={
        <>
          <Icon name="cpu" size={14} />
          <span class="truncate">{label()}</span>
          <Show when={props.invalid}>
            <span class="warn-text">· 已失效</span>
          </Show>
          <Icon name="down" size={12} class="select-caret" />
        </>
      }
    >
      {() => <ModelThinkingPanel {...props} />}
    </Popover>
  );
}
