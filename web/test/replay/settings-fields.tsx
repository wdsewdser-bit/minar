import { createSignal } from "solid-js";
import { render } from "solid-js/web";
import { DecisionSection } from "../../src/features/settings/cards/DecisionCard.tsx";
import type { DecisionSettings } from "../../src/features/settings/cards/decision.ts";

const [settings, setSettings] = createSignal<DecisionSettings>({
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
});
const patch = (value: Partial<DecisionSettings>) => setSettings((old) => ({ ...old, ...value }));

render(
  () => (
    <DecisionSection
      settings={settings()}
      loadError=""
      keyText=""
      onKey={() => {}}
      patch={patch}
      onRefresh={() => {}}
      busy={false}
    />
  ),
  document.querySelector("#root")!,
);

Object.assign(window, { settings, patch });
