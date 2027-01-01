import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { Select, type SelectOption } from "../../components/Select.tsx";
import { rich, t } from "../../i18n/translate.ts";
import { providerReason } from "../../lib/text.ts";
import type { ProviderStatus } from "../../rpc/wire.ts";
import type { ModelPoolItem, TierBindingTarget } from "../../types.ts";
import {
  autoThinkingReason,
  displayTarget,
  modelOptionLabel,
  normalizeTarget,
  thinkingChoices,
  tierThinkingChoices,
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
  /** Only the primary of an explicitly configured tier can opt into Persistent. */
  allowPersistentTier?: boolean;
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
  const levels = () =>
    (props.allowPersistentTier ? tierThinkingChoices : thinkingChoices)(selected(), target().model_id, props.pool);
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
          props.allowPersistentTier,
        ),
      );
      return;
    }
    props.onChange(normalizeTarget({ ...props.target, model_id: modelId }, p, props.pool, props.allowPersistentTier));
  };
  const autoReason = () =>
    props.autoThinkingEnabled ? autoThinkingReason(selected(), props.target.model_id, props.pool) : null;
  const modelOptions = (): SelectOption[] =>
    props.providers.flatMap((p) => {
      const group = p.available ? p.provider_id : t("{provider} · not available", { provider: p.provider_id });
      const list: SelectOption[] = [];
      if (p.provider_id === target().provider_id && unverified())
        list.push({
          value: optionKey(p.provider_id, target().model_id),
          label: t("{model} · the saved choice", { model: modelOptionLabel(target().model_id, p, props.pool) }),
          group,
        });
      for (const m of providerModels(p, props.pool))
        list.push({
          value: optionKey(p.provider_id, m),
          label: modelOptionLabel(m, p, props.pool),
          disabled: !p.available,
          group,
          hint: p.available ? undefined : providerReason(p.reason),
        });
      return list;
    });
  const thinkingOptions = (): SelectOption[] => [
    ...(props.autoThinkingEnabled
      ? [
          {
            value: "auto",
            label: t("Automatic (normally {level})", {
              level: thinkingLabel(props.thinkingBaseline ?? props.target.default_thinking),
            }),
            disabled: !!autoReason(),
            hint: autoReason() ?? undefined,
          },
        ]
      : []),
    ...(!levels().includes(props.target.default_thinking)
      ? [
          {
            value: props.target.default_thinking,
            label: t("{level} (now)", { level: thinkingLabel(props.target.default_thinking) }),
            hint: t("The saved choice; the model does not say that it supports this effort"),
            disabled: props.target.default_thinking === "persistent",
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
          {t("No provider can be used yet. ")}
          <button type="button" class="btn-link" onClick={props.onConfigure}>
            {t("Set up a provider")}
          </button>
        </span>
      }
    >
      <span class={props.compact ? "mc mc-compact" : "mc"}>
        <Select
          class="mc-model"
          ariaLabel={t("Model")}
          prefix={props.compact ? undefined : t("Model")}
          placeholder={t("Choose a model")}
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
                ? t("{provider}: {state}", {
                    provider: selected()!.provider_id,
                    state: providerReason(selected()!.reason, selected()!.available),
                  })
                : t("The provider is not set up")
          }
        />
        <Show when={!inherited()}>
          <Select
            class="mc-thinking"
            ariaLabel={t("Thinking effort")}
            prefix={t("Effort")}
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
              aria-label={t("Check {provider} again", { provider: p().provider_id })}
              title={t("Check {provider} again (now: {state})", {
                provider: p().provider_id,
                state: providerReason(p().reason, p().available),
              })}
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
            <span class="warn-text">{providerReason(selected()?.reason ?? t("The provider is not set up"))}</span>
            <button type="button" class="btn-link" onClick={props.onConfigure}>
              {t("Providers and accounts")}
            </button>
          </Show>
          <Show when={unverified()}>
            <span class="warn-text">{t("This model is not in the list (hidden or not confirmed)")}</span>
          </Show>
          <Show when={selected()?.models_source === "fallback"}>
            <span class="tag">{t("fallback list")}</span>
          </Show>
          <Show when={selected()?.models_error}>
            <label class="inline-field">
              <span>{t("Type a model ID (the list could not be fetched, not confirmed)")}</span>
              <input
                aria-label={t("Unconfirmed model")}
                value={props.target.model_id}
                disabled={props.disabled}
                onChange={(e) =>
                  props.onChange(
                    normalizeTarget(
                      { ...props.target, model_id: e.currentTarget.value },
                      selected(),
                      props.pool,
                      props.allowPersistentTier,
                    ),
                  )
                }
              />
            </label>
          </Show>
          <Show when={autoReason()}>
            <span class="muted">{rich("Automatic is not available: {reason}", { reason: autoReason() })}</span>
          </Show>
        </span>
      </Show>
    </Show>
  );
}
