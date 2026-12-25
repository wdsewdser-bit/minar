import { Show } from "solid-js";
import { Choices } from "../../components/Choices.tsx";
import { t } from "../../i18n/translate.ts";
import type { TierBindingInfo } from "../../types.ts";

export interface SessionTiersProps {
  tiers: TierBindingInfo[];
  tierReady: (tier: string) => boolean;
  tierValue?: string;
  tierAuto: boolean;
  tierAutoEnabled: boolean;
  disabled?: boolean;
  onTier: (tier: string) => void;
}

/** The tier of the session: choosing one also changes the model to the one bound to it. */
export function SessionTiers(props: SessionTiersProps) {
  const names = () => props.tiers.map((t) => t.tier);
  return (
    <Show when={props.tiers.length > 0}>
      <div class="mt-sec">
        <div class="mt-h">
          <span>{t("Tier")}</span>
          <span class="muted">{t("Choosing a tier also chooses the model that is set for it")}</span>
        </div>
        <Choices
          label={t("Tier for this session")}
          class="mt-levels"
          manual
          options={props.tierAutoEnabled ? ["auto", ...names()] : names()}
          value={props.tierAuto ? "auto" : props.tierValue}
          onChange={props.onTier}
          disabled={(id) => props.disabled || (id !== "auto" && !props.tierReady(id))}
          attrs={(id) => ({
            title:
              id === "auto"
                ? undefined
                : props.tierReady(id)
                  ? props.tiers.find((x) => x.tier === id)?.primary.model_id
                  : t("Not set up"),
          })}
        >
          {(id) => (id === "auto" ? t("Automatic") : id)}
        </Choices>
      </div>
    </Show>
  );
}
