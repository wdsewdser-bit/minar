import { createSignal } from "solid-js";
import { render } from "solid-js/web";
import { Settings } from "../../src/features/settings/Settings.tsx";
import type { SettingsSection } from "../../src/features/settings/settingsIndex.ts";
import { buildTierSetParams, normalizeFeatures } from "../../src/state/features.ts";
import "../../src/styles/index.css";

// The settings page against a server that only records what it is asked to save.
const decision = {
  api_key_env: "",
  prefetch_backend: "gemini",
  prefetch_mode: "local",
  prefetch_subagent_timeout_ms: 1000,
  prefetch_locate: "local",
  prefetch_threshold: 1,
  relevance_threshold: 1,
  max_files: 1,
  timeout_ms: 1000,
  configured: false,
  reason: null,
} as const;
const runtime = { catalog_fingerprint: "mock", tools: [], servers: [] };
const probe = {
  modelWrites: [] as unknown[],
  rotationWrites: [] as unknown[],
  providerWrites: [] as unknown[],
  deviceReads: 0,
  pairRequests: 0,
  mcpWrites: 0,
  keyAttempts: 0,
  dirty: false,
  saves: [] as number[],
  release: undefined as (() => void) | undefined,
  tierWrites: [] as Record<string, unknown>[],
  keep: [] as number[],
  lifetimes: [] as Record<string, Record<string, number>>[],
  quota: [] as number[],
};
const [workspaceId, setWorkspaceId] = createSignal<string>();
const [section, setSection] = createSignal<SettingsSection>("advanced");
const [windowSize, setWindowSize] = createSignal(256_000);
Object.assign(window, { probe, setWorkspaceId });

render(
  () => (
    <div class="app view-settings">
      <fieldset class="auth-controls" data-region="sidebar">
        <aside class="sidebar">Test of the settings</aside>
      </fieldset>
      <fieldset class="auth-controls" data-region="main">
        <header class="topbar">Settings</header>
        <fieldset class="auth-controls" data-region="settings">
          <Settings
            section={section()}
            onSection={setSection}
            workspaceId={workspaceId()}
            canManage
            providers={[
              {
                provider_id: "mock",
                kind: "chat_completions",
                base_url: "http://localhost",
                api_key_env: "MOCK",
                models: ["mock-model"],
                available: true,
                reason: "",
                checked_at_ms: null,
                models_source: "config",
                key_set: true,
              },
            ]}
            tiers={[]}
            availableModels={[]}
            features={normalizeFeatures({})}
            activePreset={null}
            unsupportedMethods={{}}
            onRecheck={async () => {}}
            onSaveProvider={async (provider) => {
              probe.providerWrites.push(provider);
              return "Saved";
            }}
            loadProjectTiers={async () => []}
            onSaveTier={async (scope, binding, id) => {
              probe.tierWrites.push(buildTierSetParams(scope, binding, id));
            }}
            onSaveFeatures={async () => {}}
            listModels={async () => [
              {
                provider_id: "mock",
                model_id: "mock-model",
                alias: "mock",
                enabled: true,
                default_thinking: "low",
                context_window: 256000,
                max_output_tokens: 4096,
                supports_vision: false,
              },
            ]}
            setModelEnabled={async (...args) => {
              probe.modelWrites.push(args);
            }}
            setModelContextWindow={async (...args) => {
              probe.modelWrites.push(args);
            }}
            accountAction={async (method, params) => {
              if (method.endsWith(".set_auto_rotate")) probe.rotationWrites.push({ method, ...params });
              return { auto_rotate: true };
            }}
            loadDecision={async () => decision}
            saveDecision={async (_, key) => {
              if (key !== "mock-key") throw new Error("missing key");
              if (++probe.keyAttempts === 1) throw new Error("offline");
              return decision;
            }}
            loadMcp={async () => ({ config: { servers: {} }, runtime })}
            saveMcp={async (config) => {
              probe.mcpWrites++;
              return { config, runtime };
            }}
            devices={{
              connected: true,
              canManage: true,
              scopes: [],
              createPair: async () => {
                probe.pairRequests++;
                return {
                  code: "ABCD1234",
                  pair_url: null,
                  phone_entry_ready: false,
                  expires_at_ms: Date.now() + 120_000,
                };
              },
              listDevices: async () => {
                probe.deviceReads++;
                return [];
              },
              revokeDevice: async () => {},
              onNotice: () => {},
            }}
            globalContextWindow={windowSize()}
            onDirtyChange={(dirty) => {
              probe.dirty = dirty;
            }}
            onSaveGlobalContextWindow={async (n) => {
              probe.saves.push(n!);
              await new Promise<void>((done) => {
                probe.release = done;
              });
              setWindowSize(n!);
            }}
            loadCacheKeepalive={async () => ({
              enabled: true,
              max_idle_keepalives: 1,
              subagent_max_idle_keepalives: 1,
              min_prefix_tokens: 1,
              max_consecutive_failures: 1,
              max_rate_limit_percent: 90,
              providers: {},
              models: {},
              provider_max_idle_keepalives: {},
              model_max_idle_keepalives: {},
            })}
            saveCacheKeepalive={async (config) => {
              probe.keep.push(config.max_idle_keepalives);
              probe.lifetimes.push(config.models);
              return config;
            }}
            loadQuotaAutomation={async () => ({ enabled: true, threshold_percent: 90, credits_fallback: false })}
            saveQuotaAutomation={async (config) => {
              probe.quota.push(config.threshold_percent);
              return config;
            }}
          />
        </fieldset>
      </fieldset>
    </div>
  ),
  document.getElementById("root")!,
);
