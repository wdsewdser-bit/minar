import { createSignal, Show } from "solid-js";
import { render } from "solid-js/web";
import { Settings, type SettingsSection } from "../src/Settings.tsx";
import { buildTierSetParams, normalizeFeatures } from "../src/settingsCore.ts";
import { Dialog, Sheet } from "../src/ui.tsx";
import { Thinking } from "../src/Thinking.tsx";
import { SubagentDetail, SubagentList } from "../src/SubagentPanel.tsx";
import { applyChildMessageContent } from "../src/subagentCore.ts";
import type { DurableEvent } from "../src/types.ts";
import "../src/styles.css";

const decision = {
  api_key_env: "", prefetch_backend: "gemini", prefetch_mode: "local", prefetch_subagent_timeout_ms: 1000,
  prefetch_locate: "local", prefetch_threshold: 1, relevance_threshold: 1, max_files: 1, timeout_ms: 1000,
  configured: false, reason: null,
} as const;
const runtime = { catalog_fingerprint: "mock", tools: [], servers: [] };
const probe = { modelWrites: [] as unknown[], rotationWrites: [] as unknown[], pairRequests: 0, mcpWrites: 0, keyAttempts: 0, dirty: false, saves: [] as number[], release: undefined as (() => void) | undefined,
  tierWrites: [] as Record<string, unknown>[], keep: [] as number[], quota: [] as number[], reads: 0, reasoning: 0, retries: 0 };
Object.assign(window, { probe });
const [mode, setMode] = createSignal("settings");
const [workspaceId, setWorkspaceId] = createSignal<string>();
Object.assign(probe, { setMode, setWorkspaceId });
const [section, setSection] = createSignal<SettingsSection>("features");
const [windowSize, setWindowSize] = createSignal(256_000);
const [sheet, setSheet] = createSignal(false);
const [dialog, setDialog] = createSignal(false);
const [events, setEvents] = createSignal([{ event_id: "e1", stream_id: "child", seq: "1", gseq: "1", type: "message.finalized", event_version: 1, at_ms: 0,
  data: { message_id: "message-1", role: "assistant", text: "REPORT-PREVIEW", content_deferred: true } }] as unknown as DurableEvent[]);

render(() => <>
  <Show when={mode() === "settings"}>
    <div class="app view-settings">
      <fieldset class="auth-controls" data-region="sidebar"><aside class="sidebar">设置测试</aside></fieldset>
      <fieldset class="auth-controls" data-region="main"><header class="topbar">设置</header>
        <fieldset class="auth-controls" data-region="settings">
          <Settings section={section()} onSection={setSection} workspaceId={workspaceId()} providers={[{ provider_id: "mock", kind: "chat_completions", base_url: "http://localhost", api_key_env: "MOCK", models: ["mock-model"], available: true, reason: "", checked_at_ms: null, models_source: "config", key_set: true }]} tiers={[]} availableModels={[]}
            features={normalizeFeatures({})} activePreset={null} unsupportedMethods={{}}
            onRecheck={async () => {}} onSaveProvider={async () => ""} loadProjectTiers={async () => []} onSaveTier={async (scope, binding, id) => { probe.tierWrites.push(buildTierSetParams(scope, binding, id)); }} onSaveFeatures={async () => {}}
            listModels={async () => [{ provider_id: "mock", model_id: "mock-model", alias: "mock", enabled: true,
              default_thinking: "low", context_window: 256000, max_output_tokens: 4096, supports_vision: false }]}
            setModelEnabled={async (...args) => { probe.modelWrites.push(args); }}
            setModelContextWindow={async (...args) => { probe.modelWrites.push(args); }}
            chatgptAction={async (method, params) => {
              if (method === "chatgpt.set_auto_rotate") probe.rotationWrites.push(params);
              return { auto_rotate: true };
            }}
            loadDecision={async () => decision}
            saveDecision={async (_, key) => {
              if (key !== "mock-key") throw new Error("missing key");
              if (++probe.keyAttempts === 1) throw new Error("offline");
              return decision;
            }}
            loadMcp={async () => ({ config: { servers: {} }, runtime })}
            saveMcp={async config => { probe.mcpWrites++; return { config, runtime }; }}
            devices={{ connected: true, canManage: true, scopes: [], createPair: async () => { probe.pairRequests++; throw new Error("mock pairing"); }, listDevices: async () => [], revokeDevice: async () => {}, onNotice: () => {} }}
            globalContextWindow={windowSize()} onDirtyChange={dirty => { probe.dirty = dirty; }}
            onSaveGlobalContextWindow={async n => { probe.saves.push(n!); await new Promise<void>(done => { probe.release = done; }); setWindowSize(n!); }}
            loadCacheKeepalive={async () => ({ enabled: true, max_idle_keepalives: 1, subagent_max_idle_keepalives: 1, min_prefix_tokens: 1,
              max_consecutive_failures: 1, max_rate_limit_percent: 90, providers: {}, models: {}, provider_max_idle_keepalives: {}, model_max_idle_keepalives: {} })}
            saveCacheKeepalive={async config => { probe.keep.push(config.max_idle_keepalives); return config; }}
            loadQuotaAutomation={async () => ({ enabled: true, threshold_percent: 90 })}
            saveQuotaAutomation={async config => { probe.quota.push(config.threshold_percent); return config; }} />
        </fieldset>
      </fieldset>
    </div>
  </Show>
  <Show when={mode() === "modal"}>
    <button id="background" onClick={() => setSheet(true)}>会话列表</button>
    <Show when={sheet()}><Sheet title="会话" onClose={() => setSheet(false)}>
      <button id="logout" onClick={() => setDialog(true)}>注销</button>
    </Sheet></Show>
    <Show when={dialog()}><Dialog title="确认注销" onClose={() => setDialog(false)} footer={<button onClick={() => setDialog(false)}>取消</button>}>
      <button id="confirm">确认</button>
    </Dialog></Show>
  </Show>
  <Show when={mode() === "child"}>
    <SubagentDetail view={{ id: "child", loading: false, events: events() }} tab="log" now={0} onTab={() => {}}
      onScroll={() => {}} showLatest={false} onLatest={() => {}} footer={() => null}
      readMessage={async (session, id) => {
        if (session !== "child" || id !== "message-1") throw new Error("wrong message");
        if (++probe.reads === 1) throw new Error("timeout");
        setEvents(prev => applyChildMessageContent(prev, id, "REPORT-PREVIEW and the full conclusion"));
      }} />
  </Show>
  <Show when={mode() === "list"}>
    <SubagentList sessionId="parent" items={[]} loading={false} error="timeout" serverTotal={2} now={0} doneOpen={null}
      onDoneToggle={() => {}} onOpen={() => {}} onRetry={() => { probe.retries++; }} memory={{ sessionId: "", scrollTop: 0 }} />
  </Show>
  <Show when={mode() === "thinking"}>
    <Thinking reasoning="preview" deferred foldId="review-think" onLoadFull={() => { probe.reasoning++; }} />
  </Show>
</>, document.getElementById("root")!);
