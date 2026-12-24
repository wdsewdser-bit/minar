import { createSignal, type JSX, Show } from "solid-js";
import { Select } from "../../components/ui.tsx";
import type { ModelPoolItem, ThinkingLevel, TierBindingTarget } from "../../types.ts";
import type { AutomationInput, AutomationRecord, AutomationSchedule } from "../inspector/types.ts";
import { ModelChoice } from "../models/ModelChoice.tsx";
import type { ProviderStatus } from "../providers/providerStatus.ts";
import { displayAutomationName } from "./automationName.ts";
import type { Automations } from "./createAutomations.ts";

const SCHEDULE_OPTIONS = [
  { value: "hourly", label: "每小时整点" },
  { value: "interval", label: "固定间隔（分钟）" },
  { value: "cron", label: "Cron 表达式" },
  { value: "manual", label: "仅手动运行" },
];

const countOptions = (max: number, unit: string) =>
  Array.from({ length: max }, (_, i) => ({ value: String(i + 1), label: `${i + 1} ${unit}` }));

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
    if (!task.name) return setProblem("请填写任务名称");
    if (!task.prompt_template && task.template === "generic") return setProblem("请填写任务提示词模板");
    if (await props.tasks.save(task)) props.onClose();
  };

  return (
    <form class="auto-editor" onSubmit={(event) => void submit(event)}>
      <div class="sv2-subblock-h">{initial.id ? "编辑定时任务" : "新建定时任务"}</div>
      <div class="auto-grid">
        <label class="field">
          <span>任务名称</span>
          <input
            type="text"
            placeholder="例如：夜间回归巡检、定时文档整理"
            value={draft().name}
            onInput={(e) => change({ name: e.currentTarget.value })}
          />
        </label>
        <Field label="触发计划">
          <Select
            ariaLabel="触发计划"
            value={draft().schedule.kind}
            options={SCHEDULE_OPTIONS}
            onChange={(kind) => change({ schedule: { kind: kind as AutomationSchedule["kind"] } })}
          />
        </Field>
        <Show when={draft().schedule.kind === "interval"}>
          <label class="field">
            <span>间隔分钟数</span>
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
            <span>Cron 表达式（分 时 日 月 周）</span>
            <input
              type="text"
              class="mono"
              placeholder="0 3 * * *"
              value={cron()}
              onInput={(e) => setCron(e.currentTarget.value)}
            />
          </label>
        </Show>
        <Field label="并发上限（1–10）">
          <Select
            ariaLabel="并发上限"
            value={String(draft().concurrency_limit)}
            options={countOptions(10, "个并发会话")}
            onChange={(count) => change({ concurrency_limit: Number(count) })}
          />
        </Field>
        <Field label="单会话子代理槽位（1–8）">
          <Select
            ariaLabel="子代理槽位"
            value={String(draft().subagent_slots ?? 2)}
            options={countOptions(8, "个子代理")}
            onChange={(count) => change({ subagent_slots: Number(count) })}
          />
        </Field>
      </div>

      <label class="field">
        <span>工作目录（可选，填服务端绝对路径；留空使用任务默认目录）</span>
        <input
          type="text"
          autocomplete="off"
          spellcheck={false}
          placeholder="留空使用默认工作目录"
          value={draft().workspace_root ?? ""}
          onInput={(e) => change({ workspace_root: e.currentTarget.value })}
        />
      </label>

      <div class="auto-grid">
        <Field label="主会话模型与思考强度">
          <TaskModel
            {...props}
            model={draft().main_model}
            effort={draft().main_effort}
            inherit="沿用新建会话默认模型"
            onChange={(main_model, main_effort) => change({ main_model, main_effort })}
          />
        </Field>
        <Field label="子代理模型与思考强度">
          <TaskModel
            {...props}
            model={draft().subagent_model}
            effort={draft().subagent_effort}
            inherit="沿用主会话设置"
            onChange={(subagent_model, subagent_effort) => change({ subagent_model, subagent_effort })}
          />
        </Field>
      </div>

      <label class="field">
        <span>任务提示词模板</span>
        <Show when={props.task?.prompt_file}>
          {(path) => <span class="row-d mono">已同步本地文件：{path()}（保存后将直接更新该文件）</span>}
        </Show>
        <textarea
          rows={props.task?.prompt_file || initial.prompt_template.length > 300 ? 12 : 5}
          placeholder="触发时自动创建会话并发送给助手的执行指令…"
          value={draft().prompt_template}
          onInput={(e) => change({ prompt_template: e.currentTarget.value })}
        />
      </label>

      <label class="field">
        <span>完成自动归档标记（逗号分隔，可选）</span>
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
          取消
        </button>
        <button type="submit" class="btn-primary btn-sm" disabled={props.tasks.busy() !== ""}>
          {saving() ? "保存中…" : "保存任务"}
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
