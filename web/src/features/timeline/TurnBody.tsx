import { createEffect, createMemo, createSignal, For, Match, onCleanup, Show, Switch } from "solid-js";
import { ErrorNote } from "../../components/ErrorNote.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { Icon } from "../../components/ui.tsx";
import { isFoldOpen } from "../../lib/foldState.ts";
import { turnClock } from "../../lib/visibility.ts";
import { blockerSummary, SAFETY_RETRY_CODES, safetyBlockReason } from "../../state/selectors.ts";
import { createLogMemo, createQuiet } from "../../state/store.ts";
import type { DurableEvent, TurnUsageSummary } from "../../types.ts";
import { CONTINUE_TEXT, truncationLabel } from "../runs/truncation.ts";
import { isPreparation, turnParts } from "./projection.ts";
import { Thinking } from "./Thinking.tsx";
import { ReportLine, ToolActivity } from "./ToolActivity.tsx";
import { settledTool, ToolGroup, ToolStep } from "./ToolGroup.tsx";
import { TurnUsageLine } from "./TurnUsageLine.tsx";
import {
  type FlowSegment,
  type GroupChildSegment,
  isQuotaWrapFinish,
  isWindowSwitch,
  resolveGroupFoldKey,
  turnFlow,
  windowSwitchDetail,
} from "./turnFlow.ts";
import { WindowSwitchCard } from "./WindowSwitchCard.tsx";

/** 回合被截断时的提示和“继续” / Notice shown under a truncated turn, with a Continue action. */
export function TruncatedNotice(props: { reason: string; onContinue?: () => void; busy?: boolean }) {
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
            title={`发送“${CONTINUE_TEXT}”让助手接着写，不影响输入框里的草稿`}
            onClick={() => go()()}
          >
            {CONTINUE_TEXT}
          </button>
        )}
      </Show>
    </div>
  );
}

export function TurnBody(props: {
  leadingNotices?: string[];
  notices?: string[];
  truncation?: import("../runs/truncation.ts").TruncationInfo | null;
  onContinue?: () => void;
  continueBusy?: boolean;
  events: DurableEvent[];
  pending?: import("./turnFlow.ts").TurnFlowOptions["pending"];
  running: boolean;
  idle?: boolean;
  runEnded?: (callId: string) => boolean;
  inBackground?: (callId: string) => boolean;
  thinkingScroll: Map<string, number>;
  thinkingFoldId: (messageId: string) => string;
  fallbackUsage?: TurnUsageSummary;
  fallbackQuota?: string[];
  onShowReceipt?: () => void;
  onSkipPrefetch: (callId: string) => Promise<unknown>;
}) {
  const [now, setNow] = createSignal(Date.now());
  // 历史回合不需要计时，只在会话仍有运行时走表 / Settled history needs no clock; tick only while something can still run.
  createEffect(() => {
    const stop = turnClock(props.running, setNow);
    if (stop) onCleanup(stop);
  });
  const events = createLogMemo(() => props.events);
  const running = createQuiet(() => props.running);
  const pending = createMemo(() => props.pending);
  const turn = createMemo(() => turnParts(events()));
  const pre = createMemo(() => turn().preparation);
  const parts = createMemo(() => turn().hasReply);
  const callData = () => turn().byCall;
  const liveFoldParts = new Map<string, string>();
  const liveGroupKeys = new Map<string, string>();
  const seenOutside = new Set<string>();
  const pinnedOutside = new Set<string>();
  const reasoningKeyFor = (messageId: string, partKey: string, allKeys?: Set<string>) => {
    if (!messageId) return "part:" + partKey;
    let livePart = liveFoldParts.get(messageId);
    if (livePart === undefined || (allKeys && !allKeys.has(livePart))) {
      livePart = partKey;
      liveFoldParts.set(messageId, livePart);
    }
    const fold = props.thinkingFoldId(messageId);
    return livePart === partKey ? fold : fold + ":" + partKey;
  };
  const childFoldId = (seg: GroupChildSegment, allKeys?: Set<string>) =>
    seg.kind === "tool" ? "tool:" + seg.callId : reasoningKeyFor(seg.messageId, seg.key, allKeys);
  const flow = createMemo(() => {
    if (!parts()) return new Map<string, FlowSegment>();
    for (const fid of seenOutside) {
      if (isFoldOpen(fid)) pinnedOutside.add(fid);
    }
    const evs = events();
    const base = turnFlow(evs, { liveTail: running(), pending: pending() });
    const allKeys = new Set<string>();
    for (const seg of base) {
      if (seg.kind === "group") {
        for (const item of seg.items) allKeys.add(item.key);
      } else {
        allKeys.add(seg.key);
      }
    }
    for (const seg of base) {
      if (seg.kind === "reasoning" && seg.messageId) {
        reasoningKeyFor(seg.messageId, seg.key, allKeys);
      }
    }
    const segments =
      pinnedOutside.size === 0
        ? base
        : turnFlow(evs, {
            liveTail: running(),
            pending: pending(),
            isPinnedOutside: (seg) => pinnedOutside.has(childFoldId(seg, allKeys)),
          });
    return new Map(
      segments.map((seg) => {
        let key = "part:" + seg.key;
        if (seg.kind === "group") {
          const toolCallIds = seg.items
            .filter((item): item is Extract<GroupChildSegment, { kind: "tool" }> => item.kind === "tool")
            .map((item) => item.callId);
          key = resolveGroupFoldKey(toolCallIds, liveGroupKeys);
        } else if (seg.kind === "report") {
          key = "report:" + seg.callId;
        } else if (seg.kind === "tool") {
          const fid = "tool:" + seg.callId;
          seenOutside.add(fid);
          if (isFoldOpen(fid)) pinnedOutside.add(fid);
        } else if (seg.kind === "reasoning") {
          key = reasoningKeyFor(seg.messageId, seg.key, allKeys);
          seenOutside.add(key);
          if (isFoldOpen(key)) pinnedOutside.add(key);
        }
        return [key, seg] as const;
      }),
    );
  });
  const flowKeys = createMemo(() => [...flow().keys()], [], {
    equals: (a, b) => a.length === b.length && a.every((id, i) => id === b[i]),
  });
  const rest = createMemo(() => events().filter((e) => !isPreparation(e.type)));
  const blocker = createMemo(() =>
    blockerSummary(events().find((e) => e.type === "run.finished" && e.data.status === "failed")?.data.reason),
  );
  const safetyBlock = createMemo(() =>
    safetyBlockReason(events().find((e) => e.type === "run.finished" && e.data.status === "failed")?.data.reason),
  );
  const safetyNotes = createMemo(() =>
    events()
      .filter((e) => e.type === "provider.warning" && SAFETY_RETRY_CODES.has(String(e.data.code ?? "")))
      .map((e) => String(e.data.message ?? "").split(" / ")[0]),
  );
  const quotaPausedRuns = createMemo(() =>
    [
      ...new Set(
        events()
          .filter(isQuotaWrapFinish)
          .map((e) => e.run_id ?? String(e.data.run_id ?? "")),
      ),
    ].filter(Boolean),
  );
  return (
    <>
      <ToolActivity events={pre()} onSkipPrefetch={props.onSkipPrefetch} />
      <For each={props.leadingNotices ?? []}>{(message) => <ErrorNote message={message} />}</For>
      <Show
        when={parts()}
        fallback={
          <>
            <For each={events().filter(isWindowSwitch)}>
              {(e) => <WindowSwitchCard detail={windowSwitchDetail(e, events())} />}
            </For>
            <ToolActivity
              events={rest()}
              onSkipPrefetch={props.onSkipPrefetch}
              settle={(tool) =>
                settledTool(
                  tool,
                  !!props.idle || !!props.runEnded?.(String(tool.call_id ?? "")),
                  !!props.inBackground?.(String(tool.call_id ?? "")),
                )
              }
            />
          </>
        }
      >
        <article class="msg msg-assistant turn-flow">
          {/* 运行状态在输入框下的状态行；时间在回合末尾 / Run state lives in the status line; the time sits at the end of the turn. */}
          <span class="sr-only">助手：</span>
          <For each={flowKeys()}>
            {(id) => {
              const seg = createMemo(() => flow().get(id));
              return (
                <Show when={seg()}>
                  {(s) => (
                    <Switch
                      fallback={
                        <div class="msg-body" data-flow-part={s().key}>
                          <Markdown
                            text={(s() as { text: string }).text}
                            streaming={running() && id === flowKeys().at(-1)}
                          />
                        </div>
                      }
                    >
                      <Match when={s().kind === "tool"}>
                        <ToolStep
                          events={callData().get((s() as { callId: string }).callId)}
                          settled={!!props.idle || !!props.runEnded?.((s() as { callId: string }).callId)}
                          inBackground={!!props.inBackground?.((s() as { callId: string }).callId)}
                          now={now()}
                        />
                      </Match>
                      <Match when={s().kind === "report"}>
                        <ReportLine
                          text={(s() as { text: string }).text}
                          images={(s() as { images?: unknown[] }).images}
                        />
                      </Match>
                      <Match when={s().kind === "group"}>
                        <ToolGroup
                          foldId={id}
                          items={(s() as { items: GroupChildSegment[] }).items}
                          callData={callData()}
                          idle={!!props.idle}
                          runEnded={props.runEnded}
                          inBackground={props.inBackground}
                          now={now()}
                          running={running()}
                          isLast={id === flowKeys().at(-1)}
                          thinkingScroll={props.thinkingScroll}
                          layoutOrder={flowKeys()}
                          reasoningFoldId={(item) => {
                            if (!item.messageId) return "part:" + item.key;
                            const fold = props.thinkingFoldId(item.messageId);
                            const livePart = liveFoldParts.get(item.messageId);
                            if (livePart === undefined) {
                              liveFoldParts.set(item.messageId, item.key);
                              return fold;
                            }
                            return livePart === item.key ? fold : fold + ":" + item.key;
                          }}
                        />
                      </Match>
                      <Match when={s().kind === "window"}>
                        <WindowSwitchCard detail={(s() as { detail: string }).detail} />
                      </Match>
                      <Match when={s().kind === "reasoning"}>
                        <Thinking
                          reasoning={(s() as { text: string }).text}
                          live={running() && id === flowKeys().at(-1)}
                          foldId={id}
                          scrollPositions={props.thinkingScroll}
                          layoutOrder={flowKeys()}
                        />
                      </Match>
                    </Switch>
                  )}
                </Show>
              );
            }}
          </For>
        </article>
      </Show>
      <For each={quotaPausedRuns()}>
        {() => (
          <div class="inline-note" role="status">
            旧回合已因额度收尾
          </div>
        )}
      </For>
      <For each={props.notices ?? []}>{(message) => <ErrorNote message={message} />}</For>
      <For each={safetyNotes()}>
        {(note) => (
          <div class="inline-note" role="status">
            {note}
          </div>
        )}
      </For>
      <Show when={safetyBlock()}>
        {(reason) => (
          <div class="inline-note" role="status">
            模型确认拦截：{reason()}
          </div>
        )}
      </Show>
      <Show when={blocker()}>
        {(summary) => (
          <div class="inline-note" role="status">
            需要人工介入：{summary()}
          </div>
        )}
      </Show>
      <Show when={!props.running && props.truncation}>
        {(info) => <TruncatedNotice reason={info().reason} onContinue={props.onContinue} busy={props.continueBusy} />}
      </Show>
      <Show when={!props.running && (props.fallbackUsage || (props.fallbackQuota && props.fallbackQuota.length > 0))}>
        <TurnUsageLine usage={props.fallbackUsage} quota={props.fallbackQuota} onShowReceipt={props.onShowReceipt} />
      </Show>
    </>
  );
}
