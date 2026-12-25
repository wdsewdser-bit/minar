import { createMemo, createSignal, For, Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { Icon } from "../../components/Icon.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { count, t } from "../../i18n/translate.ts";
import { errorText } from "../../lib/errors.ts";
import { stateLabel, stateMark } from "../../lib/labels.ts";
import { thinkingFoldId } from "../timeline/Thinking.tsx";
import { TurnSegments } from "../timeline/TurnSegments.tsx";
import { toolActivity } from "../timeline/toolCalls.ts";
import { ChildTaskText } from "./ChildTaskText.tsx";
import type { ChildSessionViewData } from "./childView.ts";

type ReadMessage = (messageId: string) => Promise<void>;

/** The work of a round as the main session shows its own. When it went well, the text at the end is the result. */
function RoundFlow(props: { round: ChildSessionViewData; live: boolean; readMessage?: ReadMessage }) {
  const thinkingScroll = new Map<string, number>();
  return (
    <>
      <Show when={props.round.events.length}>
        <TurnSegments
          events={props.round.events}
          running={props.live}
          model={props.round.modelLabel?.split(" · ").at(-1)}
          settled={() => !props.live}
          thinkingScroll={thinkingScroll}
          thinkingFoldId={thinkingFoldId}
          resultTitle={
            !props.live && props.round.terminalStatus === "succeeded" ? t("Result of the subagent") : undefined
          }
        />
      </Show>
      <Show when={props.round.deferredAssistantId} keyed>
        {(messageId) => <FullTextOffer read={props.readMessage && (() => props.readMessage!(messageId))} />}
      </Show>
    </>
  );
}

/** A long text that came whole and not in parts: only its beginning is there, the rest comes on request. */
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

/** A message is no tool call. */
const toolCallCount = (round: ChildSessionViewData) =>
  toolActivity(round.events).filter((tool) => tool.name !== "subagent.message").length;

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
            {count(toolCallCount(props.round), "{state} · {n} tool call", "{state} · {n} tool calls", {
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
      <RoundFlow round={props.round} live={false} readMessage={props.readMessage} />
    </Fold>
  );
}

/** The records of a child session: earlier rounds, then the task, the work and the answer of the latest one. */
export function ChildLog(props: { data: ChildSessionViewData; running: boolean; readMessage?: ReadMessage }) {
  // A round keeps its row, and whether that is open, while events rebuild the data.
  const earlierRounds = createMemo(() => new Map(props.data.earlier.map((round) => [round.lastSeq, round])));
  const earlierKeys = createMemo(() => [...earlierRounds().keys()]);
  // The list can say that a subagent works again before the first event of the new round is here.
  const live = () => props.running && !props.data.finished;
  const empty = () =>
    !earlierKeys().length &&
    !props.data.taskText &&
    !props.data.events.length &&
    !props.data.deferredAssistantId &&
    !props.data.terminalReason;
  return (
    <div class="child-session-view">
      <For each={earlierKeys()}>
        {(key, index) => (
          <EarlierRound round={earlierRounds().get(key)!} number={index() + 1} readMessage={props.readMessage} />
        )}
      </For>
      {/* What was opened in one round is not open in the next. */}
      <Show when={props.data.earlier.length + 1} keyed>
        <Show when={props.data.taskText}>
          <section class="cs-task">
            <strong>{t("Task")}</strong>
            <ChildTaskText text={props.data.taskText} />
          </section>
        </Show>
        <RoundFlow round={props.data} live={live()} readMessage={props.readMessage} />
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
