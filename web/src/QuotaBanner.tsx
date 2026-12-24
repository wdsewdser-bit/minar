import { createMemo, createSignal, For, Show } from "solid-js";
import { KeyedFor } from "./components/KeyedFor.tsx";
import { formatTime } from "./lib/format/time.ts";
import { type ChildNoticeState, currentQuotaWarning, type QuotaWarning, quotaWarningPlan } from "./quotaWarning.ts";
import type { CurrentProvider, QuotaBucketStatus } from "./types.ts";
import { Icon } from "./ui.tsx";
import { quotaWindowName } from "./usageCore.ts";

const CLOSED_KEY = "harness.closedQuotaWarnings";

const CHILD_LINES: [ChildNoticeState, string][] = [
  ["told", "已通知子代理"],
  ["not_reached", "没有通知到的子代理"],
  ["overdue", "收到通知后仍未结束的子代理"],
];

function readClosed(): string[] {
  try {
    const ids: unknown = JSON.parse(globalThis.localStorage?.getItem(CLOSED_KEY) ?? "[]");
    return Array.isArray(ids) ? ids.map(String) : [];
  } catch {
    return [];
  }
}

// Remembered across reloads, because a warning about the weekly window can apply for days.
const [closed, setClosed] = createSignal(readClosed());

function close(id: string) {
  setClosed((ids) => [...ids, id].slice(-20));
  try {
    globalThis.localStorage?.setItem(CLOSED_KEY, JSON.stringify(closed()));
  } catch {
    // Without storage the warning is closed until the next reload.
  }
}

/** Warnings about a nearly used up quota. They stay above the timeline, because their place in a running turn is out of view. */
export function QuotaBanners(props: {
  warnings: QuotaWarning[];
  buckets: Record<string, QuotaBucketStatus>;
  current: CurrentProvider | null;
  nowMs: number;
}) {
  return (
    <KeyedFor each={props.warnings.filter((warning) => !closed().includes(warning.id))} by={(warning) => warning.id}>
      {(warning) => {
        const now = createMemo(() => currentQuotaWarning(warning(), props));
        const plan = () => quotaWarningPlan(warning().message);
        const names = (state: ChildNoticeState) =>
          warning()
            .children.filter((child) => child.state === state)
            .map((child) => child.name)
            .join("、");
        return (
          <Show when={now()}>
            {(state) => (
              <div class="banner warn" role="alert">
                <Icon name="alert" size={15} />
                <div class="banner-text">
                  <strong>
                    {state().label} {quotaWindowName(warning().window)}额度已用 {Math.round(state().usedPercent)}%，
                    {formatTime(warning().resetAtMs, props.nowMs)} 重置
                  </strong>
                  <Show when={plan()}>
                    <div>{plan()}</div>
                  </Show>
                  <For each={CHILD_LINES}>
                    {([state, label]) => (
                      <Show when={names(state)}>
                        <div>
                          {label}：{names(state)}
                        </div>
                      </Show>
                    )}
                  </For>
                </div>
                <button type="button" class="icon-btn" aria-label="关闭此提示" onClick={() => close(warning().id)}>
                  <Icon name="close" size={14} />
                </button>
              </div>
            )}
          </Show>
        );
      }}
    </KeyedFor>
  );
}
