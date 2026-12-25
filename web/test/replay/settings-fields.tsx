import { render } from "solid-js/web";
import { DecisionCard } from "../../src/features/settings/cards/DecisionCard.tsx";
import { createDecisionDraft } from "../../src/features/settings/drafts/createDecisionDraft.ts";

function Page() {
  const decision = createDecisionDraft({
    loadDecision: async () => ({
      api_key_env: "GEMINI_API_KEY",
      prefetch_backend: "low",
      prefetch_mode: "agent",
      prefetch_subagent_timeout_ms: 30000,
      prefetch_locate: "local",
      prefetch_threshold: 0.6,
      relevance_threshold: 0.5,
      max_files: 5,
      timeout_ms: 2000,
      early_stop: true,
      early_stop_threshold: 0.9,
      early_stop_timeout_ms: 6000,
      configured: true,
      reason: null,
    }),
    unsupportedMethods: {},
  });
  Object.assign(window, { settings: decision.settings, patch: decision.edit });
  return <DecisionCard decision={decision} saving={false} />;
}

render(() => <Page />, document.querySelector("#root")!);
