import { createEffect, createMemo, createSignal, For, Match, onCleanup, Show, Switch } from "solid-js";
import { Markdown } from "../../components/Markdown.tsx";
import { t } from "../../i18n/translate.ts";
import { turnClock } from "../../lib/visibility.ts";
import { createLogMemo, createQuiet } from "../../state/store.ts";
import type { DurableEvent } from "../../types.ts";
import { createTurnSegments } from "./createTurnSegments.ts";
import { ReportLine } from "./ReportLine.tsx";
import { Thinking } from "./Thinking.tsx";
import { ToolGroup, ToolStep } from "./ToolGroup.tsx";
import { ofKind, type TurnFlowOptions } from "./turnFlow.ts";
import { turnParts } from "./turnParts.ts";
import { WindowSwitchCard } from "./WindowSwitchCard.tsx";

/** What the model thought, wrote and did in a turn, in the order in which it came. */
export function TurnSegments(props: {
  events: DurableEvent[];
  /** Text that streams in and is not in the events yet. */
  pending?: TurnFlowOptions["pending"];
  running: boolean;
  /** The model that answers. */
  model?: string;
  /** The run of this call is over. */
  settled: (callId: string) => boolean;
  inBackground?: (callId: string) => boolean;
  thinkingScroll: Map<string, number>;
  thinkingFoldId: (messageId: string) => string;
  /** The text at the end is the result of the work and stands under this title. A message can still come after it. */
  resultTitle?: string;
}) {
  const [now, setNow] = createSignal(Date.now());
  // Settled history needs no clock: it only ticks while something can still run.
  createEffect(() => {
    const stop = turnClock(props.running, setNow);
    if (stop) onCleanup(stop);
  });
  const events = createLogMemo(() => props.events);
  const running = createQuiet(() => props.running);
  const model = createQuiet(() => props.model);
  // The map grows in place, so a memo of its own would keep quiet when a call changes.
  const turn = createMemo(() => turnParts(events()));
  const byCall = () => turn().byCall;
  const { keys, reasoningKey, segments } = createTurnSegments({
    events,
    running,
    pending: createMemo(() => props.pending),
    thinkingFoldId: (messageId) => props.thinkingFoldId(messageId),
  });
  const inBackground = (callId: string) => !!props.inBackground?.(callId);
  const streaming = (id: string) => running() && id === keys().at(-1);
  const lastStep = createMemo(() => keys().findLast((id) => segments().get(id)?.kind !== "message"));
  const resultTitle = (id: string) => (id === lastStep() ? props.resultTitle : undefined);
  /** What the model counts while it thinks. It belongs to the last thought, or to a line of its own until a text comes. */
  const thinkingTokens = () => (running() ? props.pending?.thinkingTokens : undefined);
  const thoughtIsLast = () => segments().get(keys().at(-1) ?? "")?.kind === "reasoning";
  return (
    <article class="msg msg-assistant turn-flow">
      <span class="sr-only">{t("Assistant:")}</span>
      <For each={keys()}>
        {(id) => (
          <Show when={segments().get(id)}>
            {(segment) => (
              <Switch>
                <Match when={ofKind(segment(), "text")}>
                  {(text) => (
                    <div class={resultTitle(id) ? "msg-body cs-result" : "msg-body"} data-flow-part={text().key}>
                      <Show when={resultTitle(id)}>
                        {(title) => <strong class="cs-result-title">{title()}</strong>}
                      </Show>
                      <Markdown text={text().text} streaming={streaming(id)} />
                    </div>
                  )}
                </Match>
                <Match when={ofKind(segment(), "tool") ?? ofKind(segment(), "message")}>
                  {(step) => (
                    <ToolStep
                      events={byCall().get(step().callId)}
                      settled={props.settled(step().callId)}
                      inBackground={inBackground(step().callId)}
                      now={now()}
                    />
                  )}
                </Match>
                <Match when={ofKind(segment(), "report")}>
                  {(report) => <ReportLine text={report().text} images={report().images} />}
                </Match>
                <Match when={ofKind(segment(), "group")}>
                  {(group) => (
                    <ToolGroup
                      foldId={id}
                      items={group().items}
                      callData={byCall()}
                      settled={props.settled}
                      inBackground={inBackground}
                      now={now()}
                      streaming={streaming(id)}
                      model={model()}
                      thinkingScroll={props.thinkingScroll}
                      layoutOrder={keys()}
                      reasoningFoldId={(item) => reasoningKey(item.messageId, item.key)}
                    />
                  )}
                </Match>
                <Match when={ofKind(segment(), "window")}>
                  {(window) => <WindowSwitchCard detail={window().detail} />}
                </Match>
                <Match when={ofKind(segment(), "reasoning")}>
                  {(thought) => (
                    <Thinking
                      reasoning={thought().text}
                      model={model()}
                      status="unknown"
                      live={streaming(id)}
                      tokens={streaming(id) ? thinkingTokens() : undefined}
                      foldId={id}
                      scrollPositions={props.thinkingScroll}
                      layoutOrder={keys()}
                    />
                  )}
                </Match>
              </Switch>
            )}
          </Show>
        )}
      </For>
      <Show when={!thoughtIsLast()}>
        <Thinking live tokens={thinkingTokens()} />
      </Show>
    </article>
  );
}
