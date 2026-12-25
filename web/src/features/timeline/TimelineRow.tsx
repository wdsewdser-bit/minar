import { Show } from "solid-js";
import type { DurableEvent, TimelineMessage } from "../../types.ts";
import type { TimelineCommands } from "./commands.ts";
import type { TimelineRows } from "./createTimelineRows.ts";
import { MessageItem } from "./MessageItem.tsx";
import { isTurnInput } from "./messageOrder.ts";
import { NotificationItem } from "./NotificationItem.tsx";
import { thinkingFoldId } from "./Thinking.tsx";
import { TurnBody } from "./TurnBody.tsx";
import { callInBackground, callRunEnded } from "./turnFlow.ts";

const NO_EVENTS: DurableEvent[] = [];

/** One message of the timeline, and below an input the turn that answers it. */
export function TimelineRow(props: {
  id: string;
  msg: TimelineMessage;
  rows: TimelineRows;
  commands: TimelineCommands;
  thinkingScroll: Map<string, number>;
}) {
  const delivery = () => props.rows.projection().inputDelivery.get(props.id);
  const receipt = (run: string | undefined) => {
    const session = props.rows.sessionId(),
      show = props.commands.onShowReceipt;
    return run && session && show ? () => show(session, run) : undefined;
  };
  // An answer that goes on under a later input keeps its own fold there.
  const thinkingFold = (messageId: string) => {
    const first = props.rows.projection().firstPartAnchor.get(messageId);
    const fold = thinkingFoldId(messageId);
    return first && first !== props.id ? `${fold}:continuation:${props.id}` : fold;
  };
  return (
    <>
      <Show
        when={props.msg.role !== "system_notification"}
        fallback={
          <NotificationItem
            msg={props.msg}
            work={props.rows.projection().jobTitles.get(props.msg.notification?.job_id ?? "")}
            deliveryLabel={delivery()?.label}
            onLoadFull={props.commands.onLoadFull}
          />
        }
      >
        <MessageItem
          msg={props.msg}
          commands={props.commands}
          thinkingScroll={props.thinkingScroll}
          footer={props.rows.footers().has(props.id)}
          turn={props.rows.turnNumbers().get(props.id)}
          deliveryLabel={delivery()?.label}
          cancelInputId={delivery()?.cancelInputId}
          pinned={props.rows.pinned().has(props.id)}
          running={!!props.rows.activeRunId()}
          turnUsage={props.rows.usageOf(props.rows.runEndedBy(props.id))}
          turnQuota={props.rows.quotaOf(props.rows.runEndedBy(props.id))}
          onShowReceipt={receipt(props.rows.runEndedBy(props.id))}
        />
      </Show>
      <Show when={isTurnInput(props.msg)}>
        <TurnBody
          events={props.rows.projection().byAnchor.get(props.id) ?? NO_EVENTS}
          pending={props.rows.pending().get(props.id)}
          thinkingScroll={props.thinkingScroll}
          thinkingFoldId={thinkingFold}
          running={props.rows.isRunning(props.id)}
          model={props.rows.projection().modelByAnchor.get(props.id)}
          idle={!props.rows.activeRunId()}
          runEnded={(callId) => callRunEnded(props.rows.projection().callRuns, callId, props.rows.activeRunId())}
          inBackground={(callId) => callInBackground(props.rows.projection().backgroundCalls, callId)}
          fallbackUsage={props.rows.usageOf(props.rows.runWithoutAnswer(props.id))}
          fallbackQuota={props.rows.quotaOf(props.rows.runWithoutAnswer(props.id))}
          onShowReceipt={receipt(props.rows.runWithoutAnswer(props.id))}
          onSkipPrefetch={(callId) => props.commands.onSkipPrefetch(props.msg.session_id, callId)}
          leadingNotices={props.rows.leadingNotices(props.id)}
          notices={props.rows.tailNotices(props.id)}
          nextTryMs={props.rows.nextTryMs(props.id)}
          truncation={props.rows.truncationOf(props.id)}
          onContinue={
            !props.rows.activeRunId() && props.rows.isLastTurn(props.id) ? props.commands.onContinue : undefined
          }
          continueBusy={props.commands.continueBusy}
        />
      </Show>
    </>
  );
}
