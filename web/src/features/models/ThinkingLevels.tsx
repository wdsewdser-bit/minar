import { Show } from "solid-js";
import { Choices } from "../../components/Choices.tsx";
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
        <span>思考强度</span>
        <span class="muted">
          {props.target.model_id
            ? shortModelLabel(props.target.model_id, props.pool, props.target.provider_id, props.selected)
            : "未选模型"}
        </span>
      </div>
      <Choices
        label="思考强度"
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
          title: id === "auto" ? (autoReason() ?? `自动（基准 ${thinkingLabel(props.thinkingBaseline)}）`) : undefined,
        })}
      >
        {(id) => (id === "auto" ? "自动" : THINKING_LABELS[id])}
      </Choices>
      <Show when={levels().length <= 1}>
        <p class="mt-note">
          此模型不支持调节思考强度
          {!levels().includes(saved()) && saved() ? `（已保存“${thinkingLabel(saved())}”，对此模型不生效）` : ""}
        </p>
      </Show>
      <Show when={!levels().includes(saved()) && levels().length > 1}>
        <p class="mt-note">当前保存值“{thinkingLabel(saved())}”不在此模型支持范围内</p>
      </Show>
    </div>
  );
}
