import { createSignal, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { formatSubagentDuration } from "../../lib/format/time.ts";
import type { LatestReport, SubagentItem } from "../../types.ts";
import type { LedgerCard } from "../ledger/ledgerView.ts";
import { plainLine } from "../timeline/toolText.ts";
import { DeliverNote } from "./DeliverNote.tsx";
import { StateBadge } from "./StateBadge.tsx";
import { modelText, subagentFailureText, subagentThinkingText, triggerTag } from "./subagents.ts";

/** The last report. A click shows all of it. */
function ReportButton(props: { text: string }) {
  const [open, setOpen] = createSignal(false);
  return (
    <button
      type="button"
      class="child-session-now is-report"
      classList={{ open: open() }}
      aria-label={t("Latest report")}
      aria-expanded={open()}
      title={props.text}
      onClick={() => setOpen((v) => !v)}
    >
      <span class="flow-report-dot" aria-hidden="true" />
      <span>{props.text}</span>
    </button>
  );
}

/** The task that is still open in the ledger of a subagent that no longer runs. A click leads to the ledger. */
function OpenTaskButton(props: { task: LedgerCard; onOpen: () => void }) {
  const text = () => {
    const next = props.task.latest.entry?.next_step;
    return t("In progress · {title}{next}", {
      title: props.task.title,
      next: next ? t(" — next: {step}", { step: next }) : "",
    });
  };
  return (
    <button type="button" class="child-session-now" title={text()} onClick={() => props.onOpen()}>
      {text()}
    </button>
  );
}

/** What a subagent is, how it stands and what it does now. */
export function SubagentHead(props: {
  item?: SubagentItem;
  status: string;
  /** The records are still being read, or could not be. */
  unread: boolean;
  loadingMore?: boolean;
  modelLabel?: string;
  thinking?: string;
  report?: LatestReport | null;
  openTask?: LedgerCard;
  now: number;
  onOpenLedger: () => void;
}) {
  const running = () => props.status === "running";
  const model = () =>
    props.modelLabel
      ? [props.modelLabel, subagentThinkingText(props.thinking ?? props.item?.thinking)].filter(Boolean).join(" · ")
      : props.item && modelText(props.item);
  const duration = () => (props.item ? formatSubagentDuration(props.item, props.now) : "");
  const failure = () =>
    ["failed", "interrupted", "paused"].includes(props.status) ? subagentFailureText(props.item) : undefined;
  return (
    <>
      <div class="agent-facts">
        <StateBadge state={props.status} spin={running() && !props.unread} />
        <Show when={duration()}>
          <span class="subagent-dur">{duration()}</span>
        </Show>
        <Show when={model()}>
          {(model) => (
            <span class="subagent-model mono" title={model()}>
              {model()}
            </span>
          )}
        </Show>
        <Show when={props.item?.readonly}>
          <span class="subagent-tag">{t("Read only")}</span>
        </Show>
        <Show when={props.item && triggerTag(props.item)}>{(tag) => <span class="subagent-tag">{tag()}</span>}</Show>
        <Show when={props.loadingMore}>
          <span class="cs-loading muted" title={t("Loading the earlier part…")}>
            {t("Loading")}
          </span>
        </Show>
      </div>
      <Show when={props.item?.task_summary}>
        {(summary) => (
          <p class="agent-summary" title={summary()}>
            {summary()}
          </p>
        )}
      </Show>
      <Show when={failure()}>
        {(reason) => (
          <p class="subagent-fail" role="note">
            {t("Failed: {reason}", { reason: reason() })}
          </p>
        )}
      </Show>
      <Show when={props.status === "pending_delivery"}>
        <DeliverNote />
      </Show>
      <Show
        when={running()}
        fallback={
          <Show when={props.openTask}>
            {(task) => <OpenTaskButton task={task()} onOpen={() => props.onOpenLedger()} />}
          </Show>
        }
      >
        <Show when={props.report}>{(report) => <ReportButton text={plainLine(report().text)} />}</Show>
      </Show>
    </>
  );
}
