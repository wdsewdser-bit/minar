import { createMemo, For, Show } from "solid-js";
import { ErrorNote } from "../../components/ErrorNote.tsx";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";
import { createLogMemo } from "../../state/store.ts";
import type { DurableEvent, TurnUsageSummary } from "../../types.ts";
import { CONTINUE_TEXT, type TruncationInfo, truncationLabel } from "../runs/truncation.ts";
import { ToolActivity } from "./ToolActivity.tsx";
import { settledTool } from "./ToolGroup.tsx";
import { TurnNotes } from "./TurnNotes.tsx";
import { TurnSegments } from "./TurnSegments.tsx";
import { TurnUsageLine } from "./TurnUsageLine.tsx";
import type { TurnFlowOptions } from "./turnFlow.ts";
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
  const events = createLogMemo(() => props.events);
  const turn = createMemo(() => turnParts(events()));
  const preparation = createMemo(() => turn().preparation);
  const hasReply = createMemo(() => turn().hasReply);
  const rest = createMemo(() => events().filter((e) => !isPreparation(e.type)));
  const settled = (callId: string) => !!props.idle || !!props.runEnded?.(callId);
  const inBackground = (callId: string) => !!props.inBackground?.(callId);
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
        <TurnSegments
          events={props.events}
          pending={props.pending}
          running={props.running}
          model={props.model}
          settled={settled}
          inBackground={inBackground}
          thinkingScroll={props.thinkingScroll}
          thinkingFoldId={props.thinkingFoldId}
        />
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
