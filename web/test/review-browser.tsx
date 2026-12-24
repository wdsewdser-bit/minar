import { createSignal, Show } from "solid-js";
import { render } from "solid-js/web";
import { followTimeline } from "../src/followScroll.ts";
import { MessageList, revealMessage } from "../src/Messages.tsx";
import { Settings } from "../src/Settings.tsx";
import { SubagentDetail, SubagentList } from "../src/SubagentPanel.tsx";
import type { SettingsSection } from "../src/settings/SettingsNav.tsx";
import { buildTierSetParams, normalizeFeatures } from "../src/settingsCore.ts";
import { applyChildMessageContent } from "../src/subagentCore.ts";
import { Thinking } from "../src/Thinking.tsx";
import type { DurableEvent } from "../src/types.ts";
import { Dialog, Sheet } from "../src/ui.tsx";
import "../src/styles.css";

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
  deviceReads: 0,
  pairRequests: 0,
  mcpWrites: 0,
  keyAttempts: 0,
  dirty: false,
  saves: [] as number[],
  release: undefined as (() => void) | undefined,
  tierWrites: [] as Record<string, unknown>[],
  keep: [] as number[],
  quota: [] as number[],
  reads: 0,
  reasoning: 0,
  retries: 0,
  continues: 0,
};
Object.assign(window, { probe });
const [mode, setMode] = createSignal("settings");
// 长会话夹具：300 个回合，正文长短不一；最后一回合带一组工具调用并被截断 / Long-session fixture.
const longMessages: unknown[] = [];
for (let i = 0; i < 300; i++) {
  longMessages.push({
    message_id: "u" + i,
    session_id: "long",
    role: "user",
    text: "问题 " + i,
    created_at_ms: i * 10,
  });
  if (i < 299)
    longMessages.push({
      message_id: "a" + i,
      session_id: "long",
      role: "assistant",
      run_id: "r" + i,
      created_at_ms: i * 10 + 1,
      text: "回答 " + i + "\n\n" + "这是一段用来撑开高度的说明文字。".repeat(1 + (i % 7) * 3),
    });
}
const tailEvent = (seq: number, type: string, data: Record<string, unknown>) =>
  ({
    event_id: "t" + seq,
    stream_id: "long",
    seq: String(seq),
    gseq: String(seq),
    type,
    event_version: 1,
    at_ms: seq,
    run_id: "r299",
    data,
  }) as unknown as DurableEvent;
const longSession = {
  id: "long",
  session_id: "long",
  title: "长会话",
  created_at_ms: 1,
  updated_at_ms: 2,
  liveBlocks: {},
  messages: longMessages,
  events: [
    tailEvent(1, "input.enqueued", { message_id: "u299", input_id: "i299" }),
    tailEvent(2, "run.started", { input_ids: ["i299"] }),
    tailEvent(3, "tool.state", {
      call_id: "c1",
      name: "read",
      state: "completed",
      rationale: "读 Messages.tsx",
      duration_ms: 420,
    }),
    tailEvent(4, "tool.state", {
      call_id: "c2",
      name: "grep",
      state: "completed",
      rationale: "查找 WindowSlot",
      duration_ms: 180,
    }),
    tailEvent(5, "tool.state", {
      call_id: "c3",
      name: "bash",
      state: "failed",
      rationale: "跑测试",
      duration_ms: 2600,
      error: "1 failed",
    }),
    tailEvent(6, "tool.state", {
      call_id: "c4",
      name: "edit",
      state: "completed",
      rationale: "修正断言",
      duration_ms: 90,
    }),
    tailEvent(7, "message.part", { message_id: "a299", kind: "text", text: "已经改好大部分，剩下的说明写到一半" }),
    tailEvent(8, "run.finished", { status: "completed", stop_reason: "max_tokens" }),
  ],
} as unknown as import("../src/types.ts").SessionView;
// 中段一个带工具组的回合，用来验证卸载重挂后折叠状态保持 / A mid-session tool group to check fold state across remounts.
const midEvent = (seq: number, type: string, data: Record<string, unknown>) =>
  ({
    event_id: "m" + seq,
    stream_id: "long",
    seq: String(seq),
    gseq: String(seq),
    type,
    event_version: 1,
    at_ms: seq,
    run_id: "r100",
    data,
  }) as unknown as DurableEvent;
(longSession.events as DurableEvent[]).unshift(
  midEvent(-9, "input.enqueued", { message_id: "u100", input_id: "i100" }),
  midEvent(-8, "run.started", { input_ids: ["i100"] }),
  midEvent(-7, "tool.state", {
    call_id: "m1",
    name: "read",
    state: "completed",
    rationale: "中段读取",
    duration_ms: 50,
  }),
  midEvent(-6, "tool.state", {
    call_id: "m2",
    name: "grep",
    state: "completed",
    rationale: "中段搜索",
    duration_ms: 70,
  }),
  midEvent(-5, "message.part", { message_id: "a100", kind: "text", text: "中段回答" }),
  midEvent(-4, "run.finished", { status: "completed" }),
);
const [longView, setLongView] = createSignal(longSession);
const [finding, setFinding] = createSignal(false);
Object.assign(probe, { setFinding });
let appended = 0;
Object.assign(probe, {
  resetLong() {
    appended = 0;
    setLongView(longSession);
  },
  appendTurn() {
    const n = ++appended;
    setLongView(
      (prev) =>
        ({
          ...prev,
          messages: [
            ...prev.messages,
            { message_id: "nu" + n, session_id: "long", role: "user", text: "追加 " + n, created_at_ms: 100000 + n },
            {
              message_id: "na" + n,
              session_id: "long",
              role: "assistant",
              run_id: "nr" + n,
              text: "追加回答 " + n + "\n\n" + "新内容。".repeat(80),
              created_at_ms: 100000 + n,
            },
          ],
        }) as typeof prev,
    );
  },
  reveal: (id: string) => {
    const el = revealMessage(document.querySelector("#long-scroll")!, id);
    return el ? el.tagName + (el.classList.contains("msg-slot-idle") ? ":idle" : "") : null;
  },
});
const [workspaceId, setWorkspaceId] = createSignal<string>();
Object.assign(probe, { setMode, setWorkspaceId });
const [section, setSection] = createSignal<SettingsSection>("advanced");
const [windowSize, setWindowSize] = createSignal(256_000);
const [sheet, setSheet] = createSignal(false);
const [dialog, setDialog] = createSignal(false);
const [events, setEvents] = createSignal([
  {
    event_id: "e1",
    stream_id: "child",
    seq: "1",
    gseq: "1",
    type: "message.finalized",
    event_version: 1,
    at_ms: 0,
    data: { message_id: "message-1", role: "assistant", text: "REPORT-PREVIEW", content_deferred: true },
  },
] as unknown as DurableEvent[]);

render(
  () => (
    <>
      <Show when={mode() === "settings"}>
        <div class="app view-settings">
          <fieldset class="auth-controls" data-region="sidebar">
            <aside class="sidebar">设置测试</aside>
          </fieldset>
          <fieldset class="auth-controls" data-region="main">
            <header class="topbar">设置</header>
            <fieldset class="auth-controls" data-region="settings">
              <Settings
                section={section()}
                onSection={setSection}
                workspaceId={workspaceId()}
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
                onSaveProvider={async () => ""}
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
                    throw new Error("mock pairing");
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
      </Show>
      <Show when={mode() === "modal"}>
        <button type="button" id="background" onClick={() => setSheet(true)}>
          会话列表
        </button>
        <Show when={sheet()}>
          <Sheet title="会话" onClose={() => setSheet(false)}>
            <button type="button" id="logout" onClick={() => setDialog(true)}>
              注销
            </button>
          </Sheet>
        </Show>
        <Show when={dialog()}>
          <Dialog
            title="确认注销"
            onClose={() => setDialog(false)}
            footer={
              <button type="button" onClick={() => setDialog(false)}>
                取消
              </button>
            }
          >
            <button type="button" id="confirm">
              确认
            </button>
          </Dialog>
        </Show>
      </Show>
      <Show when={mode() === "child"}>
        <SubagentDetail
          view={{ id: "child", loading: false, events: events() }}
          tab="log"
          now={0}
          onTab={() => {}}
          onScroll={() => {}}
          showLatest={false}
          onLatest={() => {}}
          footer={() => null}
          readMessage={async (session, id) => {
            if (session !== "child" || id !== "message-1") throw new Error("wrong message");
            if (++probe.reads === 1) throw new Error("timeout");
            setEvents((prev) => applyChildMessageContent(prev, id, "REPORT-PREVIEW and the full conclusion"));
          }}
        />
      </Show>
      <Show when={mode() === "list"}>
        <SubagentList
          sessionId="parent"
          items={[]}
          loading={false}
          error="timeout"
          serverTotal={2}
          now={0}
          doneOpen={null}
          onDoneToggle={() => {}}
          onOpen={() => {}}
          onRetry={() => {
            probe.retries++;
          }}
          memory={{ sessionId: "", scrollTop: 0 }}
        />
      </Show>
      <Show when={mode() === "long"}>
        <div class="chat-col" style={{ height: "100vh", display: "flex", "flex-direction": "column" }}>
          <div
            class="messages-scroll"
            id="long-scroll"
            ref={(el) =>
              queueMicrotask(() => {
                const content = el.firstElementChild as HTMLElement | null;
                if (content) followTimeline(el, content);
              })
            }
          >
            <div class="timeline-content col">
              <MessageList
                finding={finding()}
                onCloseFind={() => setFinding(false)}
                session={longView()}
                live={[]}
                waiting={null}
                noProvider={false}
                unsupported={() => true}
                onConfigure={() => {}}
                onPin={() => {}}
                onRevert={() => {}}
                onLoadFull={() => {}}
                onSkipPrefetch={async () => undefined}
                onFeedback={() => {}}
                onContinue={() => {
                  probe.continues++;
                }}
              />
            </div>
          </div>
        </div>
      </Show>
      <Show when={mode() === "thinking"}>
        <Thinking
          reasoning="preview"
          deferred
          foldId="review-think"
          onLoadFull={async () => {
            probe.reasoning++;
            return { ok: true };
          }}
        />
      </Show>
    </>
  ),
  document.getElementById("root")!,
);
