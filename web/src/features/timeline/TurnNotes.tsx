import { createMemo, For, Show } from "solid-js";
import { ErrorNote } from "../../components/ErrorNote.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { t } from "../../i18n/translate.ts";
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
  const failure = createMemo(() => {
    const end = props.events.find((e) => e.type === "run.finished" && e.data.status === "failed");
    return serverText(String(end?.data.reason ?? ""));
  });
  const safetyRetries = createMemo(() =>
    props.events
      .filter((e) => e.type === "provider.warning" && SAFETY_RETRY_CODES.has(String(e.data.code ?? "")))
      .map((e) => serverText(String(e.data.message ?? ""))),
  );
  const pausedRuns = createMemo(() => {
    const runs = props.events.filter(isQuotaWrapFinish).map((e) => e.run_id ?? String(e.data.run_id ?? ""));
    return [...new Set(runs)].filter(Boolean);
  });
  return (
    <>
      <For each={pausedRuns()}>{() => <InlineNote text={t("The earlier turn wrapped up because of the quota")} />}</For>
      <For each={props.notices ?? []}>{(message) => <ErrorNote message={message} />}</For>
      <Show when={props.nextTryMs}>
        {(at) => <InlineNote text={t("Tries again at {time}", { time: formatTime(at()) })} />}
      </Show>
      <For each={safetyRetries()}>{(note) => <InlineNote text={note} />}</For>
      <Show when={safetyBlockReason(failure())}>
        {(reason) => <InlineNote text={t("Blocked, and the model confirms it: {reason}", { reason: reason() })} />}
      </Show>
      <Show when={blockerSummary(failure())}>
        {(summary) => <InlineNote text={t("Needs your help: {summary}", { summary: summary() })} />}
      </Show>
    </>
  );
}
