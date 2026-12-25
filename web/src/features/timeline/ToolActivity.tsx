import { createEffect, createMemo, createSignal, onCleanup, Show } from "solid-js";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { t } from "../../i18n/translate.ts";
import { visibleClock } from "../../lib/visibility.ts";
import type { DurableEvent } from "../../types.ts";
import { prefetchDidNothing } from "./prefetch.ts";
import { ReportLine } from "./ReportLine.tsx";
import { ToolCard } from "./ToolCard.tsx";
import { isToolRunning, type ToolData, toolCalls } from "./toolCalls.ts";
import { reportToolImages, reportToolText } from "./toolText.ts";

/** A group of tool cards (legacy turns and the prefetch area). */
export function ToolActivity(props: {
  events: DurableEvent[];
  onSkipPrefetch?: (callId: string) => Promise<unknown>;
  /** Lets the caller mark a tool as interrupted when its run is over but it never finished. */
  settle?: (tool: ToolData) => ToolData;
}) {
  const rows = createMemo(() =>
    [...toolCalls(props.events)]
      .filter(([, tool]) => !prefetchDidNothing(tool))
      .map(([id, tool]) => ({ id, tool: props.settle?.(tool) ?? tool })),
  );
  const [now, setNow] = createSignal(Date.now());
  // Only unfinished tools need the clock.
  const ticking = createMemo(() => rows().some(({ tool }) => isToolRunning(tool)));
  createEffect(() => {
    if (!ticking()) return;
    setNow(Date.now());
    const id = visibleClock(() => setNow(Date.now()), 250);
    onCleanup(() => id());
  });
  return (
    <section class="tool-activity" aria-label={t("Tool calls")}>
      <KeyedFor each={rows()} by={(row) => row.id}>
        {(row) => (
          <Show
            when={row().tool.name === "report"}
            fallback={<ToolCard tool={row().tool} now={now()} onSkipPrefetch={props.onSkipPrefetch} />}
          >
            <ReportLine text={reportToolText(row().tool)} images={reportToolImages(row().tool)} />
          </Show>
        )}
      </KeyedFor>
    </section>
  );
}
