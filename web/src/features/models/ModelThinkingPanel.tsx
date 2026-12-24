import { createMemo } from "solid-js";
import { EnabledModels, type EnabledModelsProps } from "./EnabledModels.tsx";
import { SessionTiers, type SessionTiersProps } from "./SessionTiers.tsx";
import { ThinkingLevels, type ThinkingLevelsProps } from "./ThinkingLevels.tsx";

export type ModelThinkingProps = Omit<EnabledModelsProps & ThinkingLevelsProps & SessionTiersProps, "selected"> & {
  /** One line about model, thinking and tier, for the tooltip of the pill. */
  summary: string;
};

/** Inside of the layer: enabled models by provider, thinking for the current model, tier. */
export function ModelThinkingPanel(props: ModelThinkingProps) {
  const selected = createMemo(() => props.providers.find((p) => p.provider_id === props.target.provider_id));
  return (
    <div class="mt-panel">
      <EnabledModels {...props} selected={selected()} />
      <ThinkingLevels {...props} selected={selected()} />
      <SessionTiers {...props} />
    </div>
  );
}
