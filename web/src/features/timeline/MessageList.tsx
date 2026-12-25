import { createMemo, For, type JSX, Show } from "solid-js";
import { ErrorNote } from "../../components/ErrorNote.tsx";
import type { TimelineCommands } from "./commands.ts";
import { createTimelineRows, type TimelineSource } from "./createTimelineRows.ts";
import { EmptyTimeline, NoProviderHint } from "./EmptyTimeline.tsx";
import { LiveMessage } from "./LiveMessage.tsx";
import { RunStatus, type RunWait } from "./RunStatus.tsx";
import { SlotWindow, slotInitiallyMounted, slotPinned } from "./renderWindow.ts";
import { loadedMessageRows, SessionFind } from "./SessionFind.tsx";
import { TimelineRow } from "./TimelineRow.tsx";
import { WindowSlot } from "./WindowSlot.tsx";

export interface MessageListProps extends TimelineSource, TimelineCommands {
  finding?: boolean;
  onCloseFind?: () => void;
  /** Offline, the history that was loaded stays, and a session that was never opened says why it is empty. */
  offline?: boolean;
  loading?: boolean;
  noProvider: boolean;
  onConfigure: () => void;
  /** Shown while no session is selected. */
  home?: JSX.Element;
  waiting: RunWait | null;
  idleNote?: string | null;
}

/** The timeline of a session. Its rows are keyed by message, so streaming never rebuilds the rows that are there. */
export function MessageList(props: MessageListProps) {
  const rows = createTimelineRows(props);
  // A live card, its durable parts and the finished message differ in layout but scroll as one.
  const thinkingScroll = new Map<string, number>();
  // Heights are kept per session.
  const slotWindow = createMemo(() => {
    void rows.sessionId();
    return new SlotWindow();
  });
  return (
    <>
      <Show when={props.finding}>
        <SessionFind
          rows={loadedMessageRows(rows.ids(), rows.byId(), rows.footers(), rows.projection().byAnchor, rows.live())}
          close={() => props.onCloseFind?.()}
        />
      </Show>
      <Show when={props.noProvider}>
        <NoProviderHint onConfigure={props.onConfigure} />
      </Show>
      <Show
        when={rows.slots().length > 0}
        fallback={
          <Show when={!props.noProvider}>
            <EmptyTimeline
              hasSession={!!props.session}
              loading={props.loading}
              offline={props.offline}
              home={props.home}
            />
          </Show>
        }
      >
        <For each={rows.slots()}>
          {(id, index) => (
            <Show
              when={rows.live().get(id)}
              fallback={
                <WindowSlot
                  id={id}
                  win={slotWindow()}
                  initial={slotInitiallyMounted(index(), rows.slots().length)}
                  pinned={slotPinned(index(), rows.slots().length, rows.activeTurnId() === id)}
                >
                  <Show when={rows.byId().get(id)}>
                    {(msg) => (
                      <TimelineRow id={id} msg={msg()} rows={rows} commands={props} thinkingScroll={thinkingScroll} />
                    )}
                  </Show>
                </WindowSlot>
              }
            >
              {(block) => <LiveMessage id={id} block={block()} thinkingScroll={thinkingScroll} />}
            </Show>
          )}
        </For>
      </Show>
      <For each={rows.sessionNotices()}>{(message) => <ErrorNote message={message} />}</For>
      <RunStatus waiting={props.waiting} idleNote={props.idleNote} />
    </>
  );
}
