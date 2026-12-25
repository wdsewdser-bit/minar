import { createSignal, type JSX, Show } from "solid-js";
import { Select } from "../../components/Select.tsx";
import { count, t } from "../../i18n/translate.ts";
import type { AutomationInput, AutomationRecord, AutomationSchedule, ProviderStatus } from "../../rpc/wire.ts";
import type { ModelPoolItem, ThinkingLevel, TierBindingTarget } from "../../types.ts";
import { ModelChoice } from "../models/ModelChoice.tsx";
import { displayAutomationName } from "./automationName.ts";
import type { Automations } from "./createAutomations.ts";

const SCHEDULE_OPTIONS = [
  { value: "hourly", label: t("Every full hour") },
  { value: "interval", label: t("At an interval (minutes)") },
  { value: "cron", label: t("Cron expression") },
  { value: "manual", label: t("Only by hand") },
];

const countOptions = (max: number, label: (n: number) => string) =>
  Array.from({ length: max }, (_, i) => ({ value: String(i + 1), label: label(i + 1) }));

export interface ModelSource {
  providers: ProviderStatus[];
  pool: ModelPoolItem[];
  onConfigureProviders: () => void;
  onRecheckProvider: (id: string) => Promise<void>;
}

const newTask = (workspaceRoot?: string): AutomationInput => ({
  name: "",
  template: "generic",
  enabled: true,
  schedule: { kind: "hourly" },
  concurrency_limit: 2,
  subagent_slots: 2,
  workspace_root: workspaceRoot,
  prompt_template: "",
  completion_markers: ["[automation:done]", "[automation:none]"],
});

/** The form of one task. It keeps what is typed until it is closed, whatever happens to the list. */
export function AutomationEditor(
  props: ModelSource & {
    /** Without a task the form makes a new one. */
    task?: AutomationRecord;
    /** The folder that a new task starts with. */
    workspaceRoot?: string;
    tasks: Automations;
    onClose: () => void;
  },
) {
  const initial = props.task
    ? { ...props.task, name: displayAutomationName(props.task) }
    : newTask(props.workspaceRoot);
  const [draft, setDraft] = createSignal<AutomationInput>(initial);
  // Texts of their own, so that a half typed number or list stays as it is.
  const [minutes, setMinutes] = createSignal(String(initial.schedule.minutes ?? 60));
  const [cron, setCron] = createSignal(initial.schedule.expr ?? "0 3 * * *");
  const [markers, setMarkers] = createSignal(initial.completion_markers.join(", "));
  const [problem, setProblem] = createSignal("");
  const saving = () => props.tasks.busy() === `save:${initial.id ?? "new"}`;

  const change = (patch: Partial<AutomationInput>) => {
    setProblem("");
    setDraft((current) => ({ ...current, ...patch }));
  };

  const schedule = (): AutomationSchedule => {
    const { kind } = draft().schedule;
    if (kind === "interval") return { kind, minutes: Math.max(1, Math.min(10080, Number(minutes()) || 60)) };
    if (kind === "cron") return { kind, expr: cron().trim() || "0 * * * *" };
    return { kind };
  };

  const submit = async (event: Event) => {
    event.preventDefault();
    const task = {
      ...draft(),
      name: draft().name.trim(),
      schedule: schedule(),
      workspace_root: draft().workspace_root?.trim() || null,
      prompt_template: draft().prompt_template.trim(),
      completion_markers: markers()
        .split(",")
        .map((marker) => marker.trim())
        .filter(Boolean),
    };
    if (!task.name) return setProblem(t("Give the task a name"));
    if (!task.prompt_template && task.template === "generic") return setProblem(t("Write the prompt of the task"));
    if (await props.tasks.save(task)) props.onClose();
  };

  return (
    <form class="auto-editor" onSubmit={(event) => void submit(event)}>
      <div class="settings-subblock-h">{initial.id ? t("Edit the scheduled task") : t("New scheduled task")}</div>
      <div class="auto-grid">
        <label class="field">
          <span>{t("Name of the task")}</span>
          <input
            type="text"
            placeholder={t("For example: nightly test run, tidy up the docs")}
            value={draft().name}
            onInput={(e) => change({ name: e.currentTarget.value })}
          />
        </label>
        <Field label={t("Schedule")}>
          <Select
            ariaLabel={t("Schedule")}
            value={draft().schedule.kind}
            options={SCHEDULE_OPTIONS}
            onChange={(kind) => change({ schedule: { kind: kind as AutomationSchedule["kind"] } })}
          />
        </Field>
        <Show when={draft().schedule.kind === "interval"}>
          <label class="field">
            <span>{t("Minutes between two runs")}</span>
            <input
              type="number"
              min="1"
              max="10080"
              value={minutes()}
              onInput={(e) => setMinutes(e.currentTarget.value)}
            />
          </label>
        </Show>
        <Show when={draft().schedule.kind === "cron"}>
          <label class="field">
            <span>{t("Cron expression (minute, hour, day, month, weekday)")}</span>
            <input
              type="text"
              class="mono"
              placeholder="0 3 * * *"
              value={cron()}
              onInput={(e) => setCron(e.currentTarget.value)}
            />
          </label>
        </Show>
        <Field label={t("Sessions at the same time (1–10)")}>
          <Select
            ariaLabel={t("Sessions at the same time")}
            value={String(draft().concurrency_limit)}
            options={countOptions(10, (n) => t("{n} at the same time", { n }))}
            onChange={(count) => change({ concurrency_limit: Number(count) })}
          />
        </Field>
        <Field label={t("Subagents per session (1–8)")}>
          <Select
            ariaLabel={t("Subagents per session")}
            value={String(draft().subagent_slots ?? 2)}
            options={countOptions(8, (n) => count(n, "{n} subagent", "{n} subagents"))}
            onChange={(count) => change({ subagent_slots: Number(count) })}
          />
        </Field>
      </div>

      <label class="field">
        <span>
          {t("Working directory (optional, a full path on the server; empty: the default directory of the task)")}
        </span>
        <input
          type="text"
          autocomplete="off"
          spellcheck={false}
          placeholder={t("Empty: the default working directory")}
          value={draft().workspace_root ?? ""}
          onInput={(e) => change({ workspace_root: e.currentTarget.value })}
        />
      </label>

      <div class="auto-grid">
        <Field label={t("Model and effort of the session")}>
          <TaskModel
            {...props}
            model={draft().main_model}
            effort={draft().main_effort}
            inherit={t("The default model of new sessions")}
            onChange={(main_model, main_effort) => change({ main_model, main_effort })}
          />
        </Field>
        <Field label={t("Model and effort of the subagents")}>
          <TaskModel
            {...props}
            model={draft().subagent_model}
            effort={draft().subagent_effort}
            inherit={t("The same as the session")}
            onChange={(subagent_model, subagent_effort) => change({ subagent_model, subagent_effort })}
          />
        </Field>
      </div>

      <label class="field">
        <span>{t("Prompt of the task")}</span>
        <Show when={props.task?.prompt_file}>
          {(path) => (
            <span class="row-d mono">{t("Kept in the file {path}. Saving changes that file", { path: path() })}</span>
          )}
        </Show>
        <textarea
          rows={props.task?.prompt_file || initial.prompt_template.length > 300 ? 12 : 5}
          placeholder={t("What the assistant gets to do when the task starts a session…")}
          value={draft().prompt_template}
          onInput={(e) => change({ prompt_template: e.currentTarget.value })}
        />
      </label>

      <label class="field">
        <span>{t("Marks in the last answer that archive the session (separated by commas, optional)")}</span>
        <input
          type="text"
          class="mono"
          placeholder="[automation:done], [automation:none]"
          value={markers()}
          onInput={(e) => setMarkers(e.currentTarget.value)}
        />
      </label>

      <Show when={problem()}>
        <p class="inline-alert" role="alert">
          {problem()}
        </p>
      </Show>

      <div class="auto-editor-actions">
        <button type="button" class="btn-secondary btn-sm" onClick={() => props.onClose()}>
          {t("Cancel")}
        </button>
        <button type="submit" class="btn-primary btn-sm" disabled={props.tasks.busy() !== ""}>
          {saving() ? t("Saving…") : t("Save the task")}
        </button>
      </div>
    </form>
  );
}

/** A field whose control is a menu and names itself. */
function Field(props: { label: string; children: JSX.Element }) {
  return (
    <div class="field">
      <span>{props.label}</span>
      {props.children}
    </div>
  );
}

function TaskModel(
  props: ModelSource & {
    model?: string | null;
    effort?: ThinkingLevel | null;
    /** What happens without a model of its own. */
    inherit: string;
    onChange: (model: string | null, effort: ThinkingLevel | null) => void;
  },
) {
  const target = (): TierBindingTarget => {
    const slash = props.model?.indexOf("/") ?? -1;
    const provider_id = slash < 0 ? "" : props.model!.slice(0, slash);
    const model_id = slash < 0 ? "" : props.model!.slice(slash + 1);
    const known = props.pool.find((model) => model.provider_id === provider_id && model.model_id === model_id);
    return { provider_id, model_id, default_thinking: props.effort ?? known?.default_thinking ?? "medium" };
  };
  return (
    <ModelChoice
      target={target()}
      providers={props.providers}
      pool={props.pool}
      inherit={{ label: props.inherit, onSelect: () => props.onChange(null, null) }}
      onChange={(chosen) => props.onChange(`${chosen.provider_id}/${chosen.model_id}`, chosen.default_thinking)}
      onConfigure={props.onConfigureProviders}
      onRecheck={props.onRecheckProvider}
    />
  );
}
