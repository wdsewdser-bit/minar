import { Show } from "solid-js";
import { Choices } from "../../components/Choices.tsx";
import { t } from "../../i18n/translate.ts";
import type { ProviderStatus } from "../../rpc/wire.ts";
import type { ModelPoolItem, ThinkingLevel, TierBindingTarget } from "../../types.ts";
import { autoThinkingReason, displayTarget, sessionThinkingChoices } from "../providers/providerStatus.ts";
import { shortModelLabel, THINKING_LABELS, thinkingLabel } from "./modelLabels.ts";

export interface ThinkingLevelsProps {
  target: TierBindingTarget;
  /** The provider of the target, as long as it is configured. */
  selected?: ProviderStatus;
  pool?: ModelPoolItem[];
  disabled?: boolean;
  thinkingAuto: boolean;
  thinkingAutoEnabled: boolean;
  thinkingBaseline?: string;
  onThinking: (level: ThinkingLevel) => void;
  onAutoThinking: () => void;
}

/** How hard the current model thinks, with a note when it cannot do what is saved. */
export function ThinkingLevels(props: ThinkingLevelsProps) {
  const target = () => displayTarget(props.target, props.selected);
  const levels = () => sessionThinkingChoices(props.selected, target().model_id, props.pool);
  const choices = () => (props.thinkingAutoEnabled ? (["auto", ...levels()] as const) : levels());
  const autoReason = () =>
    props.thinkingAutoEnabled ? autoThinkingReason(props.selected, props.target.model_id, props.pool) : null;
  const saved = () => props.target.default_thinking;
  return (
    <div class="mt-sec">
      <div class="mt-h">
        <span>{t("Thinking effort")}</span>
        <span class="muted">
          {props.target.model_id
            ? shortModelLabel(props.target.model_id, props.pool, props.target.provider_id, props.selected)
            : t("no model chosen")}
        </span>
      </div>
      <Choices
        label={t("Thinking effort")}
        class="mt-levels"
        manual
        options={choices()}
        value={props.thinkingAuto ? "auto" : target().default_thinking}
        onChange={(id) => (id === "auto" ? props.onAutoThinking() : props.onThinking(id))}
        disabled={(id) =>
          props.disabled ||
          (id === "auto" ? !!autoReason() || target().default_thinking === "persistent" : !props.selected?.available)
        }
        attrs={(id) => ({
          title:
            id === "auto"
              ? (autoReason() ?? t("Automatic (normally {level})", { level: thinkingLabel(props.thinkingBaseline) }))
              : undefined,
        })}
      >
        {(id) => (id === "auto" ? t("Automatic") : THINKING_LABELS[id])}
      </Choices>
      <Show when={levels().length <= 1}>
        <p class="mt-note">
          {t("The effort of this model cannot be changed")}
          {!levels().includes(saved()) && saved()
            ? t(" (saved: “{level}”, it has no effect here)", { level: thinkingLabel(saved()) })
            : ""}
        </p>
      </Show>
      <Show when={!levels().includes(saved()) && levels().length > 1}>
        <p class="mt-note">
          {t("This model does not support the saved effort “{level}”", { level: thinkingLabel(saved()) })}
        </p>
      </Show>
    </div>
  );
}
