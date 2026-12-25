import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { Popover } from "../../components/Popover.tsx";
import { t } from "../../i18n/translate.ts";
import { ModelThinkingPanel, type ModelThinkingProps } from "./ModelThinkingPanel.tsx";
import { shortModelLabel, thinkingLabel } from "./modelLabels.ts";

/** The pill with the model and the thinking level inside the composer; it opens a popover. */
export function ModelThinkingPill(props: ModelThinkingProps) {
  const label = () => {
    const m = props.target.model_id
      ? shortModelLabel(
          props.target.model_id,
          props.pool,
          props.target.provider_id,
          props.providers.find((p) => p.provider_id === props.target.provider_id),
        )
      : t("no model chosen");
    const level = props.thinkingAuto ? t("Automatic") : thinkingLabel(props.target.default_thinking);
    return `${m} · ${level}`;
  };
  return (
    <Popover
      ariaLabel={t("Model and effort")}
      value={props.invalid ? t("{model}, no longer available", { model: label() }) : label()}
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
            <span class="warn-text">{t("· no longer available")}</span>
          </Show>
          <Icon name="down" size={12} class="select-caret" />
        </>
      }
    >
      {() => <ModelThinkingPanel {...props} />}
    </Popover>
  );
}
