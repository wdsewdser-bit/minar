import { createSignal, onCleanup, onMount, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { visibleTimer } from "../../lib/visibility.ts";
import {
  activeCompanionRun,
  type CompanionRunState,
  type CompanionSnapshot,
  exposesNativePersistent,
  lostCompanionRun,
} from "./companion.ts";

const endpoint = "/api/local/codex-persistent";
type Action =
  | { action: "status" | "check" }
  | { action: "start"; prompt: string; request_id: string }
  | { action: "stop"; run_id: string };
const statusLabel: Record<CompanionRunState, string> = {
  starting: "正在启动",
  running: "持续推理中",
  stopping: "已请求停止，等待确认",
  completed: "已完成",
  interrupted: "已确认停止",
  failed: "未能完成",
  unknown: "结果未确认，未重发",
};

export function PersistentCompanion(props: { csrf: string }) {
  const [snapshot, setSnapshot] = createSignal<CompanionSnapshot>();
  const [open, setOpen] = createSignal(false);
  const [prompt, setPrompt] = createSignal("");
  const [feedback, setFeedback] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [unknown, setUnknown] = createSignal(false);
  let sequence = 0;
  let applied = 0;
  let refreshing = false;
  const lifecycle = new AbortController();
  const selected = () => exposesNativePersistent(snapshot());
  const active = () => activeCompanionRun(snapshot()?.run);
  const validPrompt = () => !!prompt().trim() && new TextEncoder().encode(prompt()).length <= 8000;

  const request = async (body: Action) => {
    const requestNumber = ++sequence;
    const reply = await fetch(endpoint, {
      method: "POST",
      credentials: "same-origin",
      headers: { "content-type": "application/json", "x-harness-csrf": props.csrf },
      body: JSON.stringify(body),
      signal: AbortSignal.any([lifecycle.signal, AbortSignal.timeout(8000)]),
    });
    if (!reply.ok) throw new Error(String(reply.status));
    const next = (await reply.json()) as CompanionSnapshot;
    if (requestNumber >= applied) {
      applied = requestNumber;
      if (lostCompanionRun(snapshot(), next)) setUnknown(true);
      if (body.action === "start" && next.run?.id === body.request_id) setUnknown(false);
      setSnapshot(next);
    }
    return next;
  };

  const refresh = async () => {
    if (refreshing) return;
    refreshing = true;
    try {
      await request({ action: "status" });
    } catch {
      /* optional capability; never replay a mutation */
    } finally {
      refreshing = false;
    }
  };
  onMount(() => {
    void refresh();
    const timer = visibleTimer(() => {
      if (!busy() && (open() || active() || snapshot()?.check === "checking")) void refresh();
    }, 900);
    onCleanup(() => {
      timer();
      lifecycle.abort();
    });
  });
  const act = async (body: Action) => {
    if (busy()) return;
    setBusy(true);
    setFeedback("");
    try {
      await request(body);
    } catch {
      if (body.action === "start" || body.action === "stop") {
        setUnknown(true);
        setFeedback("本次操作结果未确认。先查看运行状态，不要重发原提示。");
      } else setFeedback("无法检测 Codex 伴侣，请检查本机配置。");
    } finally {
      setBusy(false);
    }
  };
  const start = () => {
    if (!selected() || !validPrompt()) return;
    const text = prompt();
    setPrompt("");
    void act({ action: "start", prompt: text, request_id: crypto.randomUUID() });
  };

  return (
    <Show when={snapshot()?.configured || open() || active()}>
      <button
        type="button"
        class="btn-secondary"
        title="独立的只读 Codex 伴侣"
        onClick={() => {
          setOpen(true);
          void refresh();
        }}
      >
        {selected() || active() ? "∞ 6.3 Astra" : "检测 Codex 伴侣"}
      </button>
      <Show when={open()}>
        <Dialog
          title={selected() || active() ? "∞ GPT-6.3 Astra 持续推理" : "检测本机 Codex 伴侣"}
          wide
          onClose={() => setOpen(false)}
          footer={
            <>
              <button
                type="button"
                class="btn-secondary"
                disabled={busy() || active() || snapshot()?.check === "checking"}
                onClick={() => void act({ action: "check" })}
              >
                检测支持
              </button>
              <Show
                when={active()}
                fallback={
                  <Show when={selected()}>
                    <button type="button" class="btn-primary" disabled={busy() || !validPrompt()} onClick={start}>
                      开始持续推理
                    </button>
                  </Show>
                }
              >
                <button
                  type="button"
                  class="btn-danger"
                  disabled={busy() || snapshot()?.run?.status === "stopping"}
                  onClick={() => {
                    const run = snapshot()?.run;
                    if (run) void act({ action: "stop", run_id: run.id });
                  }}
                >
                  停止
                </button>
              </Show>
            </>
          }
        >
          <p>
            使用本机 Codex 的 ChatGPT 订阅。只接收提示，不读取当前会话或工作区，不会切换模型。关闭此面板不会停止运行。
          </p>
          <Show when={snapshot()?.check === "checking"}>
            <p role="status">正在读取本机伴侣的模型能力…</p>
          </Show>
          <Show when={snapshot()?.check === "unavailable"}>
            <p role="status">没有确认到原生 GPT-6.3 Astra 持续推理。本次不会发送提示。</p>
          </Show>
          <Show when={selected() && !active()}>
            <label for="codex-persistent-prompt">新提示（最多 8 KB）</label>
            <textarea
              id="codex-persistent-prompt"
              class="codex-companion-prompt"
              rows={4}
              maxLength={8000}
              value={prompt()}
              onInput={(event) => setPrompt(event.currentTarget.value)}
            />
          </Show>
          <Show when={unknown()}>
            <p role="status">之前的运行结果未确认，不会自动重发。</p>
          </Show>
          <Show when={feedback()}>
            <p role="status">{feedback()}</p>
          </Show>
          <Show when={snapshot()?.run} keyed>
            {(run) => (
              <>
                <p role="status">{statusLabel[run.status]}</p>
                <Show when={run.text}>
                  <pre class="codex-companion-output">{run.text}</pre>
                </Show>
                <Show when={run.truncated}>
                  <p>此面板只保留前 64 KiB 输出。</p>
                </Show>
                <Show when={run.thread_id}>
                  <p>
                    Codex 线程：<code>{run.thread_id}</code>
                  </p>
                </Show>
              </>
            )}
          </Show>
        </Dialog>
      </Show>
    </Show>
  );
}
