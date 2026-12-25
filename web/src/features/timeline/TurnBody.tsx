import { createEffect, createMemo, createSignal, For, Match, onCleanup, Show, Switch } from "solid-js";
import { ErrorNote } from "../../components/ErrorNote.tsx";
import { Icon } from "../../components/Icon.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { t } from "../../i18n/translate.ts";
import { turnClock } from "../../lib/visibility.ts";
import { createLogMemo, createQuiet } from "../../state/store.ts";
import type { DurableEvent, TurnUsageSummary } from "../../types.ts";
import { CONTINUE_TEXT, type TruncationInfo, truncationLabel } from "../runs/truncation.ts";
import { createTurnSegments } from "./createTurnSegments.ts";
import { ReportLine } from "./ReportLine.tsx";
import { Thinking } from "./Thinking.tsx";
import { ToolActivity } from "./ToolActivity.tsx";
import { settledTool, ToolGroup, ToolStep } from "./ToolGroup.tsx";
import { TurnNotes } from "./TurnNotes.tsx";
import { TurnUsageLine } from "./TurnUsageLine.tsx";
import { ofKind, type TurnFlowOptions } from "./turnFlow.ts";
import { isPreparation, turnParts } from "./turnParts.ts";
import { WindowSwitchCard } from "./WindowSwitchCard.tsx";
import { isWindowSwitch, windowSwitchDetail } from "./windowSwitch.ts";

/** The last answer was cut off; the reader can have it go on. */
function TruncatedNotice(props: { reason: string; onContinue?: () => void; busy?: boolean }) {
  return (
    <div class="turn-truncated" role="status">
      <Icon name="alert" size={14} />
      <span>{truncationLabel(props.reason)}</span>
      <Show when={props.onContinue}>
        {(go) => (
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={props.busy}
            title={t("Sends “{text}” so that the assistant writes on. The draft in the message box stays", {
              text: CONTINUE_TEXT,
            })}
            onClick={() => go()()}
          >
            {CONTINUE_TEXT}
          </button>
        )}
      </Show>
    </div>
  );
}

/** The answer to an input: the preparation, then thinking, text and tools in the order in which they came. Old history
 *  has no durable parts: there only the tool rows stand here, and the text in messages of its own. */
export function TurnBody(props: {
  events: DurableEvent[];
  /** Text that streams in and is not in the events yet. */
  pending?: TurnFlowOptions["pending"];
  running: boolean;
  /** The model that answers. */
  model?: string;
  /** No turn of the session runs. */
  idle?: boolean;
  runEnded?: (callId: string) => boolean;
  inBackground?: (callId: string) => boolean;
  leadingNotices?: string[];
  notices?: string[];
  nextTryMs?: number;
  truncation?: TruncationInfo | null;
  onContinue?: () => void;
  continueBusy?: boolean;
  thinkingScroll: Map<string, number>;
  thinkingFoldId: (messageId: string) => string;
  fallbackUsage?: TurnUsageSummary;
  fallbackQuota?: string[];
  onShowReceipt?: () => void;
  onSkipPrefetch: (callId: string) => Promise<unknown>;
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
  const turn = createMemo(() => turnParts(events()));
  const preparation = createMemo(() => turn().preparation);
  const hasReply = createMemo(() => turn().hasReply);
  const rest = createMemo(() => events().filter((e) => !isPreparation(e.type)));
  const { keys, reasoningKey, segments } = createTurnSegments({
    events,
    running,
    pending: createMemo(() => props.pending),
    hasReply,
    thinkingFoldId: (messageId) => props.thinkingFoldId(messageId),
  });
  const settled = (callId: string) => !!props.idle || !!props.runEnded?.(callId);
  const inBackground = (callId: string) => !!props.inBackground?.(callId);
  const streaming = (id: string) => running() && id === keys().at(-1);
  /** What the model counts while it thinks. It belongs to the last thought, or to a line of its own until a text comes. */
  const thinkingTokens = () => (running() ? props.pending?.thinkingTokens : undefined);
  const thoughtIsLast = () => segments().get(keys().at(-1) ?? "")?.kind === "reasoning";
  return (
    <>
      <ToolActivity events={preparation()} onSkipPrefetch={props.onSkipPrefetch} />
      <For each={props.leadingNotices ?? []}>{(message) => <ErrorNote message={message} />}</For>
      <Show
        when={hasReply()}
        fallback={
          <>
            <For each={events().filter(isWindowSwitch)}>
              {(e) => <WindowSwitchCard detail={windowSwitchDetail(e, events())} />}
            </For>
            <ToolActivity
              events={rest()}
              onSkipPrefetch={props.onSkipPrefetch}
              settle={(tool) => {
                const callId = String(tool.call_id ?? "");
                return settledTool(tool, settled(callId), inBackground(callId));
              }}
            />
          </>
        }
      >
        <article class="msg msg-assistant turn-flow">
          <span class="sr-only">{t("Assistant:")}</span>
          <For each={keys()}>
            {(id) => (
              <Show when={segments().get(id)}>
                {(segment) => (
                  <Switch>
                    <Match when={ofKind(segment(), "text")}>
                      {(text) => (
                        <div class="msg-body" data-flow-part={text().key}>
                          <Markdown text={text().text} streaming={streaming(id)} />
                        </div>
                      )}
                    </Match>
                    <Match when={ofKind(segment(), "tool")}>
                      {(step) => (
                        <ToolStep
                          events={turn().byCall.get(step().callId)}
                          settled={settled(step().callId)}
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
                          callData={turn().byCall}
                          settled={settled}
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
      </Show>
      <TurnNotes events={events()} notices={props.notices} nextTryMs={props.nextTryMs} />
      <Show when={!props.running && props.truncation}>
        {(info) => <TruncatedNotice reason={info().reason} onContinue={props.onContinue} busy={props.continueBusy} />}
      </Show>
      <Show when={!props.running && (props.fallbackUsage || props.fallbackQuota?.length)}>
        <TurnUsageLine usage={props.fallbackUsage} quota={props.fallbackQuota} onShowReceipt={props.onShowReceipt} />
      </Show>
    </>
  );
}
