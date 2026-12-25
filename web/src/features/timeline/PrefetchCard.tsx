import { createSignal, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { PrefetchBody } from "./PrefetchBody.tsx";
import { prefetchSummary } from "./prefetch.ts";
import { ToolRow } from "./ToolRow.tsx";
import type { ToolData } from "./toolCalls.ts";
import { toolTime } from "./toolText.ts";

/** The search for code before a turn. While it runs, the turn can go on without it. */
export function PrefetchCard(props: { tool: ToolData; now: number; onSkip?: (callId: string) => Promise<unknown> }) {
  const [skipFailed, setSkipFailed] = createSignal(false);
  const final = () => props.tool.final as ToolData | undefined;
  const canSkip = () => !final() && props.tool.skippable === true && !!props.onSkip;
  return (
    <div class={canSkip() ? "fold-wrap has-fold-action" : "fold-wrap"}>
      <ToolRow
        tool={props.tool}
        class={final()?.action === "pass" ? "prefetch-card prefetch-pass" : "prefetch-card"}
        verb={t("Prefetch")}
        label={t("Prefetch")}
        text={<span class="s">{prefetchSummary(props.tool)}</span>}
        time={toolTime(props.tool, props.now)}
      >
        <PrefetchBody tool={props.tool} />
      </ToolRow>
      <Show when={canSkip()}>
        <button
          type="button"
          class="btn-secondary btn-sm fold-action"
          onClick={() => void props.onSkip!(String(props.tool.call_id)).catch(() => setSkipFailed(true))}
        >
          {t("Skip the search and go on")}
        </button>
        <Show when={skipFailed()}>
          <p role="alert" class="warn-text">
            {t("Could not be skipped. Try again")}
          </p>
        </Show>
      </Show>
    </div>
  );
}
