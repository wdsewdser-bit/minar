import { createMemo, createSignal, For, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { t } from "../../i18n/translate.ts";
import { formatTime } from "../../lib/format/time.ts";
import { readStored, writeStored } from "../../lib/stored.ts";
import type { QuotaBucketStatus } from "../../types.ts";
import { quotaWindowName } from "./quota.ts";
import { type ChildNoticeState, currentQuotaWarning, type QuotaWarning, quotaWarningPlan } from "./quotaWarning.ts";

const CLOSED = "closedQuotaWarnings";

const CHILD_LINES: [ChildNoticeState, string][] = [
  ["told", t("Subagents that were told")],
  ["not_reached", t("Subagents that could not be told")],
  ["overdue", t("Subagents still running after the notice")],
];

function readClosed(): string[] {
  try {
    const ids: unknown = JSON.parse(readStored(CLOSED) ?? "[]");
    return Array.isArray(ids) ? ids.map(String) : [];
  } catch {
    return [];
  }
}

// Remembered across reloads, because a warning about the weekly window can apply for days.
const [closed, setClosed] = createSignal(readClosed());

function close(id: string) {
  setClosed((ids) => [...ids, id].slice(-20));
  writeStored(CLOSED, JSON.stringify(closed()));
}

/** Warnings about a nearly used up quota. They stay above the timeline, because their place in a running turn is out of view. */
export function QuotaBanners(props: {
  warnings: QuotaWarning[];
  buckets: Record<string, QuotaBucketStatus>;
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
            .join(t(", "));
        return (
          <Show when={now()}>
            {(state) => (
              <div class="banner warn" role="alert">
                <Icon name="alert" size={15} />
                <div class="banner-text">
                  <strong>
                    {t("{label} · {window}: {percent}% used, ", {
                      label: state().label,
                      window: quotaWindowName(warning().window),
                      percent: Math.round(state().usedPercent),
                    })}
                    {t("resets {time}", { time: formatTime(warning().resetAtMs, props.nowMs) })}
                  </strong>
                  <Show when={plan()}>
                    <div>{plan()}</div>
                  </Show>
                  <For each={CHILD_LINES}>
                    {([state, label]) => (
                      <Show when={names(state)}>
                        <div>{t("{title}: {text}", { title: label, text: names(state) })}</div>
                      </Show>
                    )}
                  </For>
                </div>
                <button
                  type="button"
                  class="icon-btn"
                  aria-label={t("Close this notice")}
                  onClick={() => close(warning().id)}
                >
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
