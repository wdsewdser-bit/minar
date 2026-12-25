import { createEffect, on, Show } from "solid-js";
import { confirmDialog } from "../../components/ConfirmDialog.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { LoadError } from "../../components/LoadError.tsx";
import { Toggle } from "../../components/Toggle.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { count, rich, t } from "../../i18n/translate.ts";
import { formatTime } from "../../lib/format/time.ts";
import type { AutomationRecord } from "../../rpc/wire.ts";
import { AutomationEditor, type ModelSource } from "./AutomationEditor.tsx";
import { displayAutomationName } from "./automationName.ts";
import type { Automations } from "./createAutomations.ts";

export interface AutomationViewProps extends ModelSource {
  tasks: Automations;
  /** The folder that a new task starts with. */
  workspaceRoot?: string;
}

export const NEW = "new";

export function AutomationList(
  props: AutomationViewProps & {
    /** The task with an open form, NEW, or nothing. */
    editing: string;
    onEdit: (id: string) => void;
  },
) {
  createEffect(
    on(props.tasks.available, (available) => {
      if (available) props.tasks.load();
    }),
  );
  // A form that was saved must not close the one that was opened meanwhile.
  const close = (id: string) => {
    if (props.editing === id) props.onEdit("");
  };
  return (
    <>
      <Show when={!props.tasks.can("save")}>
        <p class="inline-alert">{t("This connection cannot save scheduled tasks.")}</p>
      </Show>
      <Show when={props.tasks.error()}>
        <LoadError
          message={t("The scheduled tasks could not be read: {error}", { error: props.tasks.error() })}
          busy={props.tasks.loading()}
          onRetry={() => void props.tasks.refresh()}
        />
      </Show>
      <Show when={props.editing === NEW}>
        <AutomationEditor {...props} task={undefined} onClose={() => close(NEW)} />
      </Show>
      <Show when={props.editing !== NEW && !props.tasks.items().length && !props.tasks.error()}>
        <div class="auto-empty">
          {props.tasks.loading() ? t("Reading the scheduled tasks…") : t("No scheduled tasks yet. “New” makes one.")}
        </div>
      </Show>
      <KeyedFor each={props.tasks.items()} by={(task) => task.id}>
        {(task) => (
          <Show
            when={props.editing === task().id}
            fallback={<AutomationRow task={task()} tasks={props.tasks} onEdit={() => props.onEdit(task().id)} />}
          >
            <AutomationEditor {...props} task={task()} onClose={() => close(task().id)} />
          </Show>
        )}
      </KeyedFor>
    </>
  );
}

function scheduleText({ kind, minutes, expr }: AutomationRecord["schedule"]): string {
  if (kind === "hourly") return t("Every full hour");
  if (kind === "interval") return count(minutes ?? 60, "Every {n} minute", "Every {n} minutes");
  if (kind === "cron") return `Cron · ${expr ?? "0 * * * *"}`;
  return t("Only by hand");
}

function AutomationRow(props: { task: AutomationRecord; tasks: Automations; onEdit: () => void }) {
  const title = () => displayAutomationName(props.task);
  const running = () => props.task.status?.running ?? 0;
  const busy = () => props.tasks.busy() !== "";
  const remove = async () => {
    const { id } = props.task;
    const yes = await confirmDialog({
      title: t("Delete the scheduled task “{name}”?", { name: title() }),
      text: t("The sessions that it created stay."),
      confirm: t("Delete"),
    });
    if (yes) await props.tasks.remove(id);
  };
  return (
    <div class="auto-item" data-automation-id={props.task.id}>
      <div class="auto-head">
        <div class="auto-title">
          <strong>{title()}</strong>
          <span class={`micro-badge${running() > 0 ? " accent" : props.task.enabled ? " ok" : ""}`}>
            {running() > 0 ? t("Running: {n}", { n: running() }) : props.task.enabled ? t("On") : t("Paused")}
          </span>
          <span class="micro-badge">{scheduleText(props.task.schedule)}</span>
        </div>
        <Toggle
          label={t("Turn on {name}", { name: title() })}
          checked={props.task.enabled}
          disabled={busy() || !props.tasks.can("save")}
          onChange={(enabled) => props.tasks.save({ ...props.task, enabled })}
        />
      </div>

      <div class="auto-meta mono">
        <span>{t("at most {n} at the same time", { n: props.task.concurrency_limit })}</span>
        <Show when={props.task.subagent_slots}>
          <span>{rich("subagents per session: {n}", { n: props.task.subagent_slots })}</span>
        </Show>
        <Show when={props.task.main_model}>
          <span>{rich("model {model}", { model: props.task.main_model })}</span>
        </Show>
        <Show when={props.task.effective_root ?? props.task.workspace_root}>
          {(root) => (
            <span class="truncate" title={root()}>
              {t("in {path}", { path: root() })}
            </span>
          )}
        </Show>
        <Show when={props.task.enabled && props.task.status?.next_run_at_ms}>
          {(next) => <span>{t("next: {time}", { time: formatTime(next()) })}</span>}
        </Show>
      </div>

      <Show when={props.task.status?.last_error}>{(error) => <p class="inline-alert">{serverText(error())}</p>}</Show>

      <div class="auto-actions">
        <Show when={props.tasks.can("run")}>
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={busy()}
            onClick={() => void props.tasks.run(props.task.id)}
          >
            {props.tasks.busy() === `run:${props.task.id}` ? t("Starting…") : t("Run now")}
          </button>
        </Show>
        <Show when={props.tasks.can("save")}>
          <button type="button" class="btn-ghost btn-sm" onClick={() => props.onEdit()}>
            {t("Edit the task")}
          </button>
        </Show>
        <Show when={props.tasks.can("delete")}>
          <button type="button" class="btn-ghost btn-sm danger-text" disabled={busy()} onClick={() => void remove()}>
            {t("Delete")}
          </button>
        </Show>
      </div>
    </div>
  );
}
