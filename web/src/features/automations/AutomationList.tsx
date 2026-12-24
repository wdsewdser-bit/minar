import { createEffect, createSignal, on, Show } from "solid-js";
import { confirmDialog } from "../../components/ConfirmDialog.tsx";
import { KeyedFor } from "../../components/KeyedFor.tsx";
import { LoadError } from "../../components/LoadError.tsx";
import { SettingsCard } from "../../components/SettingsCard.tsx";
import { formatTime } from "../../lib/format/time.ts";
import { Icon, Toggle } from "../../ui.tsx";
import { displayAutomationName } from "../../workbenchRpc.ts";
import type { AutomationRecord } from "../../workbenchTypes.ts";
import { AutomationEditor, type ModelSource } from "./AutomationEditor.tsx";
import type { Automations } from "./createAutomations.ts";
import "./automations.css";

export interface AutomationViewProps extends ModelSource {
  tasks: Automations;
  /** The folder that a new task starts with. */
  workspaceRoot?: string;
}

const NEW = "new";

/** The list as a card of the settings page. */
export function AutomationsCard(props: AutomationViewProps) {
  const [editing, setEditing] = createSignal("");
  return (
    <SettingsCard
      title="定时自动化任务"
      sub="按定时计划或手动触发自动创建会话执行任务，支持独立工作目录、并发上限与模型覆盖。"
      aside={
        <div class="sv2-head-actions">
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={props.tasks.loading()}
            onClick={() => void props.tasks.refresh()}
          >
            {props.tasks.loading() ? "刷新中…" : "刷新"}
          </button>
          <Show when={props.tasks.can("save")}>
            <button type="button" class="btn-primary btn-sm" onClick={() => setEditing(NEW)}>
              <Icon name="plus" size={14} />
              <span>新建任务</span>
            </button>
          </Show>
        </div>
      }
    >
      <AutomationList {...props} editing={editing()} onEdit={setEditing} />
    </SettingsCard>
  );
}

/** The list as a tab of the inspector. */
export function AutomationsTab(props: AutomationViewProps & { onOpenSettings: () => void }) {
  const [editing, setEditing] = createSignal("");
  return (
    <>
      <div class="sec-head">
        <span>定时自动化</span>
        <div class="sv2-head-actions">
          <Show when={props.tasks.can("save")}>
            <button type="button" class="usage-link" onClick={() => setEditing((id) => (id === NEW ? "" : NEW))}>
              {editing() === NEW ? "收起" : "+ 新建"}
            </button>
          </Show>
          <button type="button" class="op-link" onClick={() => props.onOpenSettings()}>
            设置
          </button>
        </div>
      </div>
      <AutomationList {...props} editing={editing()} onEdit={setEditing} />
    </>
  );
}

function AutomationList(
  props: AutomationViewProps & {
    /** The task with an open form, NEW, or nothing. */
    editing: string;
    onEdit: (id: string) => void;
  },
) {
  createEffect(
    on(props.tasks.available, (available) => {
      if (available) void props.tasks.refresh();
    }),
  );
  // A form that was saved must not close the one that was opened meanwhile.
  const close = (id: string) => {
    if (props.editing === id) props.onEdit("");
  };
  return (
    <>
      <Show when={!props.tasks.can("save")}>
        <p class="inline-alert">当前连接暂不支持在线保存定时自动化任务。</p>
      </Show>
      <Show when={props.tasks.error()}>
        <LoadError
          message={"自动化任务读取失败：" + props.tasks.error()}
          busy={props.tasks.loading()}
          onRetry={() => void props.tasks.refresh()}
        />
      </Show>
      <Show when={props.editing === NEW}>
        <AutomationEditor {...props} task={undefined} onClose={() => close(NEW)} />
      </Show>
      <Show when={props.editing !== NEW && !props.tasks.items().length && !props.tasks.error()}>
        <div class="auto-empty">
          {props.tasks.loading() ? "正在读取自动化任务列表…" : "暂无定时自动化任务，点「新建」即可创建。"}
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
  if (kind === "hourly") return "每小时整点";
  if (kind === "interval") return `每 ${minutes ?? 60} 分钟`;
  if (kind === "cron") return `Cron · ${expr ?? "0 * * * *"}`;
  return "仅手动运行";
}

function AutomationRow(props: { task: AutomationRecord; tasks: Automations; onEdit: () => void }) {
  const title = () => displayAutomationName(props.task);
  const running = () => props.task.status?.running ?? 0;
  const busy = () => props.tasks.busy() !== "";
  const remove = async () => {
    const { id } = props.task;
    const yes = await confirmDialog({
      title: `删除定时任务「${title()}」？`,
      text: "已创建的会话不会被删除。",
      confirm: "删除",
    });
    if (yes) await props.tasks.remove(id);
  };
  return (
    <div class="auto-item" data-automation-id={props.task.id}>
      <div class="auto-head">
        <div class="auto-title">
          <strong>{title()}</strong>
          <span class={`micro-badge${running() > 0 ? " accent" : props.task.enabled ? " ok" : ""}`}>
            {running() > 0 ? `运行中 ${running()}` : props.task.enabled ? "已启用" : "已暂停"}
          </span>
          <span class="micro-badge">{scheduleText(props.task.schedule)}</span>
        </div>
        <Toggle
          label={`启用 ${title()}`}
          checked={props.task.enabled}
          disabled={busy() || !props.tasks.can("save")}
          onChange={(enabled) => props.tasks.save({ ...props.task, enabled })}
        />
      </div>

      <div class="auto-meta mono">
        <span>并发上限 {props.task.concurrency_limit}</span>
        <Show when={props.task.subagent_slots}>
          <span>子代理槽位 {props.task.subagent_slots}</span>
        </Show>
        <Show when={props.task.main_model}>
          <span>主模型 {props.task.main_model}</span>
        </Show>
        <Show when={props.task.effective_root ?? props.task.workspace_root}>
          {(root) => (
            <span class="truncate" title={root()}>
              目录 {root()}
            </span>
          )}
        </Show>
        <Show when={props.task.enabled && props.task.status?.next_run_at_ms}>
          {(next) => <span>下次 {formatTime(next())}</span>}
        </Show>
      </div>

      <Show when={props.task.status?.last_error}>{(error) => <p class="inline-alert">{error()}</p>}</Show>

      <div class="auto-actions">
        <Show when={props.tasks.can("run")}>
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={busy()}
            onClick={() => void props.tasks.run(props.task.id)}
          >
            {props.tasks.busy() === `run:${props.task.id}` ? "触发中…" : "立即运行"}
          </button>
        </Show>
        <Show when={props.tasks.can("save")}>
          <button type="button" class="btn-ghost btn-sm" onClick={() => props.onEdit()}>
            编辑配置
          </button>
        </Show>
        <Show when={props.tasks.can("delete")}>
          <button type="button" class="btn-ghost btn-sm danger-text" disabled={busy()} onClick={() => void remove()}>
            删除
          </button>
        </Show>
      </div>
    </div>
  );
}
