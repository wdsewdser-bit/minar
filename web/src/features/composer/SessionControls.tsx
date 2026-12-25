import { type JSX, Show } from "solid-js";
import { Select } from "../../components/Select.tsx";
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
          "档位",
          <Select
            ariaLabel="会话档位"
            placement="bottom-end"
            width={220}
            disabled={props.updating || props.running}
            value={tierValue()}
            onChange={props.onTier}
            options={[
              ...(tierMode() ? [{ value: "auto", label: `自动（基准 ${props.selection.baseline_tier}）` }] : []),
              ...props.tiers.map((t) => ({
                value: t.tier,
                label: t.tier,
                hint: props.tierReady(t.tier) ? t.primary.model_id : "未配置",
                disabled: !props.tierReady(t.tier),
              })),
            ]}
          />,
        )}
        <div class="sheet-row stack">
          <span class="sheet-k">模型与思考</span>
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
            "自动回退基准",
            <Select
              ariaLabel="自动回退基准"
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
          "权限",
          <Select
            ariaLabel="权限模式"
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
        "运行中发送",
        <Select
          ariaLabel="运行中发送方式"
          placement="bottom-end"
          width={240}
          value={props.delivery}
          onChange={(v) => props.onDelivery(v as "queue" | "steer")}
          options={[
            { value: "queue", label: "排队", hint: "等当前工具结束后送达" },
            { value: "steer", label: "插话", hint: "打断当前输出立即送达，运行中的工具转入后台" },
          ]}
        />,
      )}
    </>
  );
}
