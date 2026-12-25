import { createEffect, createMemo, createSignal, Show, useContext } from "solid-js";
import { t } from "../../i18n/translate.ts";
import type { ToolData } from "./toolCalls.ts";
import { ToolContentReader } from "./toolContext.ts";

type OutputRef = { sessionId: string; seq: string };

/** A replay leaves long output out of its events. An open card reads it, and again on request. */
export function DeferredOutput(props: { tool: ToolData }) {
  const read = useContext(ToolContentReader);
  // Every event of the turn brings an equal copy; only another output is worth a read.
  const missing = createMemo(() => props.tool.replayContent as OutputRef | undefined, undefined, {
    equals: (a, b) => a?.sessionId === b?.sessionId && a?.seq === b?.seq,
  });
  const [loading, setLoading] = createSignal(false);
  const load = async () => {
    const output = missing();
    if (!read || !output) return;
    setLoading(true);
    // Whatever went wrong, the button is there for another try.
    await read(output.sessionId, output.seq).catch(() => {});
    if (missing() === output) setLoading(false);
  };
  createEffect(() => void load());
  return (
    <Show when={missing()}>
      <p class="muted" role="status">
        {loading() ? t("Loading the full output of the tool…") : t("The full output of the tool is not loaded")}
        <Show when={read && !loading()}>
          <button type="button" class="btn-secondary" onClick={() => void load()}>
            {t("Try again")}
          </button>
        </Show>
      </p>
    </Show>
  );
}
