import { type JSX, Show } from "solid-js";
import { Select } from "../../components/Select.tsx";
import { t } from "../../i18n/translate.ts";
import type { DecisionSettings, ProviderStatus } from "../../rpc/wire.ts";
import type { AutoTierSelection, ModelPoolItem, TierBindingInfo, TierBindingTarget } from "../../types.ts";
import { POLICY_OPTIONS } from "../approvals/approvals.ts";
import { ModelChoice } from "../models/ModelChoice.tsx";
import { thinkingLabel } from "../models/modelLabels.ts";

export interface SessionControlsProps {
  layout: "bar" | "sheet";
  hasSession: boolean;
  tiers: TierBindingInfo[];
  tierReady: (tier: string) => boolean;
  baselineTier?: string;
  autoConfig?: DecisionSettings;
  selection: AutoTierSelection;
  target: TierBindingTarget;
  providers: ProviderStatus[];
  pool?: ModelPoolItem[];
  updating: boolean;
  running: boolean;
  policyId?: string;
  delivery: "queue" | "steer";
  onTier: (value: string) => void;
  onModel: (t: TierBindingTarget) => void;
  onAutoThinking: () => void;
  onBaseline: (value: string) => void;
  onPolicy: (value: string) => void;
  onDelivery: (value: "queue" | "steer") => void;
  onRecheck: (id: string) => Promise<void>;
  onConfigure: () => void;
}

/**
 * All controls of a session in the sheet on the phone: tier, model and thinking, automatic baseline,
 * permissions, sending while a turn runs.
 */
export function SessionControls(props: SessionControlsProps) {
  const tierMode = () => !!props.autoConfig?.auto_tier && props.autoConfig?.auto_tier_mode === "tier";
  const effortMode = () => !!props.autoConfig?.auto_tier && (props.autoConfig?.auto_tier_mode ?? "effort") === "effort";
  const tierValue = () => (tierMode() && props.selection.tier_auto ? "auto" : (props.baselineTier ?? ""));
  const row = (label: string, control: JSX.Element) =>
    props.layout === "sheet" ? (
      <div class="sheet-row">
        <span class="sheet-k">{label}</span>
        <div class="sheet-v">{control}</div>
      </div>
    ) : (
      control
    );
  return (
    <>
      <Show when={props.hasSession}>
        {row(
          t("Tier"),
          <Select
            ariaLabel={t("Tier for this session")}
            placement="bottom-end"
            width={220}
            disabled={props.updating || props.running}
            value={tierValue()}
            onChange={props.onTier}
            options={[
              ...(tierMode()
                ? [{ value: "auto", label: t("Automatic (base {tier})", { tier: props.selection.baseline_tier }) }]
                : []),
              ...props.tiers.map(({ tier, primary }) => ({
                value: tier,
                label: tier,
                hint: props.tierReady(tier) ? primary.model_id : t("Not set up"),
                disabled: !props.tierReady(tier),
              })),
            ]}
          />,
        )}
        <div class="sheet-row stack">
          <span class="sheet-k">{t("Model and effort")}</span>
          <div class="sheet-v wrap-v">
            <ModelChoice
              target={props.target}
              providers={props.providers}
              pool={props.pool}
              disabled={props.updating || props.running}
              autoThinkingEnabled={effortMode()}
              autoThinking={props.selection.effort_auto}
              thinkingBaseline={props.selection.baseline_effort}
              onAutoThinking={props.onAutoThinking}
              onRecheck={props.onRecheck}
              onConfigure={props.onConfigure}
              onChange={props.onModel}
            />
          </div>
        </div>
        <Show when={props.autoConfig?.auto_tier && (props.selection.effort_auto || props.selection.tier_auto)}>
          {row(
            t("Base tier of Automatic"),
            <Select
              ariaLabel={t("Base tier of Automatic")}
              placement="bottom-end"
              width={200}
              value={tierMode() ? props.selection.baseline_tier : props.selection.baseline_effort}
              onChange={props.onBaseline}
              options={(tierMode() ? ["low", "med", "high"] : ["off", "low", "medium", "high", "xhigh", "max"]).map(
                (v) => ({ value: v, label: tierMode() ? v : thinkingLabel(v) }),
              )}
            />,
          )}
        </Show>
        {row(
          t("Permissions"),
          <Select
            ariaLabel={t("Permission mode")}
            placement="bottom-end"
            width={260}
            disabled={props.updating}
            value={props.policyId ?? "default"}
            onChange={props.onPolicy}
            options={POLICY_OPTIONS.map(([id, label, desc]) => ({ value: id, label, hint: desc }))}
          />,
        )}
      </Show>
      {row(
        t("While a turn runs"),
        <Select
          ariaLabel={t("How to send while a turn runs")}
          placement="bottom-end"
          width={240}
          value={props.delivery}
          onChange={(v) => props.onDelivery(v as "queue" | "steer")}
          options={[
            { value: "queue", label: t("Queue"), hint: t("Delivered after the tool that runs now") },
            {
              value: "steer",
              label: t("Message"),
              hint: t("Stops the output and is delivered at once, running tools go on in the background"),
            },
          ]}
        />,
      )}
    </>
  );
}
