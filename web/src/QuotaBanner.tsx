import { createMemo, createSignal, For, Show } from "solid-js";
import { formatTime } from "./lib/format/time.ts";
import { currentQuotaWarning, type QuotaWarning, quotaWarningPlan } from "./quotaWarning.ts";
import type { CurrentProvider, QuotaBucketStatus } from "./types.ts";
import { Icon } from "./ui.tsx";
import { quotaWindowName } from "./usageCore.ts";

const CLOSED_KEY = "harness.closedQuotaWarnings";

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
    <For each={props.warnings.filter((warning) => !closed().includes(warning.id))}>
      {(warning) => {
        const now = createMemo(() => currentQuotaWarning(warning, props));
        const plan = quotaWarningPlan(warning.message);
        return (
          <Show when={now()}>
            {(state) => (
              <div class="banner warn" role="alert">
                <Icon name="alert" size={15} />
                <div class="banner-text">
                  <strong>
                    {state().label} {quotaWindowName(warning.window)}额度已用 {Math.round(state().usedPercent)}%，
                    {formatTime(warning.resetAtMs, props.nowMs)} 重置
                  </strong>
                  <Show when={plan}>
                    <div>{plan}</div>
                  </Show>
                  <Show when={warning.told.length}>
                    <div>已通知子代理：{warning.told.join("、")}</div>
                  </Show>
                  <Show when={warning.notReached.length}>
                    <div>没有通知到的子代理：{warning.notReached.join("、")}</div>
                  </Show>
                </div>
                <button type="button" class="icon-btn" aria-label="关闭此提示" onClick={() => close(warning.id)}>
                  <Icon name="close" size={14} />
                </button>
              </div>
            )}
          </Show>
        );
      }}
    </For>
  );
}
