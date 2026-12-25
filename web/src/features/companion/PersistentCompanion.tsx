import { createSignal, onCleanup, onMount, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { rich, t } from "../../i18n/translate.ts";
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
  starting: t("Starting"),
  running: t("Reasoning"),
  stopping: t("Asked to stop, waiting for the answer"),
  completed: t("Done"),
  interrupted: t("Has stopped"),
  failed: t("Did not finish"),
  unknown: t("Result unknown, not sent again"),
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
        setFeedback(t("The result of this is unknown. Look at the state first and do not send the prompt again."));
      } else setFeedback(t("The Codex companion was not found. Check Codex on this computer."));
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
        title={t("A separate, read-only Codex companion")}
        onClick={() => {
          setOpen(true);
          void refresh();
        }}
      >
        {selected() || active() ? "∞ 6.3 Astra" : t("Check the Codex companion")}
      </button>
      <Show when={open()}>
        <Dialog
          title={
            selected() || active()
              ? t("∞ GPT-6.3 Astra, long reasoning")
              : t("Look for the Codex companion on this computer")
          }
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
                {t("Check support")}
              </button>
              <Show
                when={active()}
                fallback={
                  <Show when={selected()}>
                    <button type="button" class="btn-primary" disabled={busy() || !validPrompt()} onClick={start}>
                      {t("Start reasoning")}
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
                  {t("Stop")}
                </button>
              </Show>
            </>
          }
        >
          <p>
            {t(
              "It uses the ChatGPT subscription of Codex on this computer. It gets only the prompt: it does not read this session or the workspace, and it does not change the model. Closing this panel does not stop it.",
            )}
          </p>
          <Show when={snapshot()?.check === "checking"}>
            <p role="status">{t("Reading what the companion can do…")}</p>
          </Show>
          <Show when={snapshot()?.check === "unavailable"}>
            <p role="status">{t("Long reasoning with GPT-6.3 Astra was not found here, so nothing is sent.")}</p>
          </Show>
          <Show when={selected() && !active()}>
            <label for="codex-persistent-prompt">{t("New prompt (up to 8 KB)")}</label>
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
            <p role="status">{t("The result of the last run is unknown. It is not sent again by itself.")}</p>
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
                  <p>{t("This panel keeps only the first 64 KiB of the output.")}</p>
                </Show>
                <Show when={run.thread_id}>
                  <p>{rich("Codex thread: {id}", { id: <code>{run.thread_id}</code> })}</p>
                </Show>
              </>
            )}
          </Show>
        </Dialog>
      </Show>
    </Show>
  );
}
