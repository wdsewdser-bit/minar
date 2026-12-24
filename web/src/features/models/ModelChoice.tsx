import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { Select, type SelectOption } from "../../components/Select.tsx";
import { zhReason } from "../../lib/text.ts";
import type { ProviderStatus } from "../../rpc/wire.ts";
import type { ModelPoolItem, TierBindingTarget } from "../../types.ts";
import {
  autoThinkingReason,
  displayTarget,
  modelOptionLabel,
  normalizeTarget,
  thinkingChoices,
} from "../providers/providerStatus.ts";
import { optionKey, providerModels, SEP, THINKING_LABELS, thinkingLabel } from "./modelLabels.ts";

/**
 * Model picker grouped by provider, with thinking level and provider status.
 * The saved model stays in the list and is marked, even when it is no longer among the usable ones.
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
                ? `${selected()!.provider_id}：${zhReason(selected()!.reason, selected()!.available)}`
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
              title={`重新检测 ${p().provider_id}（当前：${zhReason(p().reason, p().available)}）`}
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
