import { createMemo, For, Show } from "solid-js";
import { ErrorNote } from "../../components/ErrorNote.tsx";
import { formatTime } from "../../lib/format/time.ts";
import { blockerSummary, SAFETY_RETRY_CODES, safetyBlockReason } from "../../state/selectors.ts";
import type { DurableEvent } from "../../types.ts";
import { isQuotaWrapFinish } from "./turnFlow.ts";

function InlineNote(props: { text: string }) {
  return (
    <div class="inline-note" role="status">
      {props.text}
    </div>
  );
}

/** What stands below a turn when something held it up: the quota, the safety check of the model, or a person. */
export function TurnNotes(props: {
  events: DurableEvent[];
  notices?: string[];
  /** When the session tries again what failed in this turn. */
  nextTryMs?: number;
}) {
  const failure = createMemo(
    () => props.events.find((e) => e.type === "run.finished" && e.data.status === "failed")?.data.reason,
  );
  const safetyRetries = createMemo(() =>
    props.events
      .filter((e) => e.type === "provider.warning" && SAFETY_RETRY_CODES.has(String(e.data.code ?? "")))
      .map((e) => String(e.data.message ?? "").split(" / ")[0]),
  );
  const pausedRuns = createMemo(() => {
    const runs = props.events.filter(isQuotaWrapFinish).map((e) => e.run_id ?? String(e.data.run_id ?? ""));
    return [...new Set(runs)].filter(Boolean);
  });
  return (
    <>
      <For each={pausedRuns()}>{() => <InlineNote text="旧回合已因额度收尾" />}</For>
      <For each={props.notices ?? []}>{(message) => <ErrorNote message={message} />}</For>
      <Show when={props.nextTryMs}>{(at) => <InlineNote text={`${formatTime(at())} 自动重试`} />}</Show>
      <For each={safetyRetries()}>{(note) => <InlineNote text={note} />}</For>
      <Show when={safetyBlockReason(failure())}>{(reason) => <InlineNote text={`模型确认拦截：${reason()}`} />}</Show>
      <Show when={blockerSummary(failure())}>{(summary) => <InlineNote text={`需要人工介入：${summary()}`} />}</Show>
    </>
  );
}
