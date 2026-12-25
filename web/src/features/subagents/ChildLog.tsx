import { createMemo, createSignal, For, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { Icon } from "../../components/Icon.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { count, t } from "../../i18n/translate.ts";
import { errorText } from "../../lib/errors.ts";
import { stateLabel, stateMark } from "../../lib/labels.ts";
import { ToolActivity } from "../timeline/ToolActivity.tsx";
import { ChildProcess, childProcessCounts } from "./ChildProcess.tsx";
import { ChildTaskText } from "./ChildTaskText.tsx";
import type { ChildSessionViewData } from "./childView.ts";

type ReadMessage = (messageId: string) => Promise<void>;

/** What the subagent wrote at the end of a round. A long text comes as its beginning, and in full on request. */
function RoundAnswer(props: { round: ChildSessionViewData; readMessage?: ReadMessage }) {
  return (
    <>
      <Markdown text={props.round.assistantText} />
      <Show when={props.round.deferredAssistantId} keyed>
        {(messageId) => <FullTextOffer read={props.readMessage && (() => props.readMessage!(messageId))} />}
      </Show>
    </>
  );
}

function FullTextOffer(props: { read?: () => Promise<void> }) {
  const [loading, setLoading] = createSignal(false);
  const [error, setError] = createSignal("");
  const load = async () => {
    if (!props.read || loading()) return;
    setLoading(true);
    setError("");
    await props.read().catch((e) => setError(errorText(e)));
    setLoading(false);
  };
  return (
    <>
      <span class="muted">{t("The text may be incomplete.")}</span>{" "}
      <Show when={props.read}>
        <button type="button" class="btn-secondary btn-sm" disabled={loading()} onClick={() => void load()}>
          {loading() ? t("Loading…") : error() ? t("Try to load the full text again") : t("Load the full text")}
        </button>
      </Show>
      <Show when={error()}>
        <p class="inline-alert" role="alert">
          {t("The text could not be loaded: {error}", { error: error() })}
        </p>
      </Show>
    </>
  );
}

/** A round before the latest resume, closed. */
function EarlierRound(props: { round: ChildSessionViewData; number: number; readMessage?: ReadMessage }) {
  // A round without an end was cut off.
  const outcome = () => props.round.terminalStatus ?? "failed";
  return (
    <Fold
      class="fold act cs-earlier"
      summary={
        <>
          <span class={"act-dot is-" + stateMark(outcome())} aria-hidden="true" />
          <span class="k">{t("Turn {n}", { n: props.number })}</span>
          <span class="s">
            {count(childProcessCounts(props.round).count, "{state} · {n} tool call", "{state} · {n} tool calls", {
              state: props.round.question ? t("ended with a question") : stateLabel(outcome()),
            })}
          </span>
          <span class="chev" aria-hidden="true" />
        </>
      }
    >
      <Show when={props.round.taskText}>
        <ChildTaskText text={props.round.taskText} earlier />
      </Show>
      <Show when={props.round.toolEvents.length}>
        <ToolActivity events={props.round.toolEvents} />
      </Show>
      <Show when={props.round.assistantText || props.round.deferredAssistantId}>
        <div class="cs-result">
          <RoundAnswer round={props.round} readMessage={props.readMessage} />
        </div>
      </Show>
    </Fold>
  );
}

/** The records of a child session: earlier rounds, then the task, the work and the answer of the latest one. */
export function ChildLog(props: {
  sessionId: string;
  data: ChildSessionViewData;
  running: boolean;
  readMessage?: ReadMessage;
}) {
  // A round keeps its row, and whether that is open, while events rebuild the data.
  const earlierRounds = createMemo(() => new Map(props.data.earlier.map((round) => [round.lastSeq, round])));
  const earlierKeys = createMemo(() => [...earlierRounds().keys()]);
  const number = () => props.data.earlier.length + 1;
  const worked = () => props.data.toolEvents.length || props.data.reasoningText || props.data.reasoningDeferred;
  const answered = () => props.data.assistantText || props.data.deferredAssistantId;
  const empty = () =>
    !props.data.earlier.length && !props.data.taskText && !worked() && !answered() && !props.data.terminalReason;
  return (
    <div class="child-session-view">
      <For each={earlierKeys()}>
        {(key, index) => (
          <EarlierRound round={earlierRounds().get(key)!} number={index() + 1} readMessage={props.readMessage} />
        )}
      </For>
      {/* What was opened in one round is not open in the next. */}
      <Show when={props.data.taskText ? number() : undefined} keyed>
        <section class="cs-task">
          <strong>{t("Task")}</strong>
          <ChildTaskText text={props.data.taskText} />
        </section>
      </Show>
      <Show when={worked() ? number() : undefined} keyed>
        {(round) => (
          <ChildProcess round={props.data} running={props.running} foldId={`child-think:${props.sessionId}:${round}`} />
        )}
      </Show>
      <Show when={answered()}>
        <section class="cs-result">
          <strong class="cs-result-title">{props.running ? t("Writing") : t("Result of the subagent")}</strong>
          <RoundAnswer round={props.data} readMessage={props.readMessage} />
        </section>
      </Show>
      <Show when={props.data.question}>
        {(question) => (
          <section class="cs-result">
            <strong class="cs-result-title">{t("Question of the subagent")}</strong>
            <Markdown text={question()} />
          </section>
        )}
      </Show>
      <Show when={props.data.terminalReason}>
        <div class="inline-alert" role="alert">
          <Icon name="alert" size={15} />
          <div>{serverText(props.data.terminalReason!)}</div>
        </div>
      </Show>
      <Show when={empty()}>
        <p class="muted">{props.running ? t("Waiting for the first output…") : t("Nothing saved yet.")}</p>
      </Show>
    </div>
  );
}
