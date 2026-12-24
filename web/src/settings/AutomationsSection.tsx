import { createSignal, For, Show } from "solid-js";
import { confirmDialog } from "../components/ConfirmDialog.tsx";
import { LoadError } from "../components/LoadError.tsx";
import { formatTime } from "../lib/format/time.ts";
import { ModelChoice } from "../ModelChoice.tsx";
import type { ProviderStatus } from "../providerCore.ts";
import type { ModelPoolItem, ThinkingLevel, TierBindingTarget } from "../types.ts";
import { Icon, Select, Toggle } from "../ui.tsx";
import { displayAutomationName } from "../workbenchRpc.ts";
import type { AutomationInput, AutomationRecord } from "../workbenchTypes.ts";

export interface AutomationsSectionProps {
  automations: AutomationRecord[];
  loading: boolean;
  loadError?: string;
  canSave: boolean;
  canDelete: boolean;
  canRun: boolean;
  busyAction: string;
  providers: ProviderStatus[];
  pool: ModelPoolItem[];
  defaultWorkspaceRoot?: string;
  onRefresh: () => void;
  onSave: (input: AutomationInput) => Promise<boolean>;
  onDelete: (id: string) => Promise<void> | void;
  onRun: (id: string) => Promise<void> | void;
  onConfigureProviders: () => void;
  onRecheckProvider: (id: string) => Promise<void>;
}

const SCHEDULE_OPTIONS = [
  { value: "hourly", label: "每小时整点" },
  { value: "interval", label: "固定间隔（分钟）" },
  { value: "cron", label: "Cron 表达式" },
  { value: "manual", label: "仅手动运行" },
];

function scheduleText(a: AutomationRecord): string {
  if (a.schedule.kind === "hourly") return "每小时整点";
  if (a.schedule.kind === "interval") return `每 ${a.schedule.minutes ?? 60} 分钟`;
  if (a.schedule.kind === "cron") return `Cron · ${a.schedule.expr ?? "0 * * * *"}`;
  return "仅手动运行";
}

function modelToTarget(
  modelSpec: string | null | undefined,
  effort: ThinkingLevel | null | undefined,
  pool: ModelPoolItem[],
): TierBindingTarget {
  const spec = modelSpec ?? "";
  const slash = spec.indexOf("/");
  const provider_id = slash < 0 ? "" : spec.slice(0, slash);
  const model_id = slash < 0 ? "" : spec.slice(slash + 1);
  const item = pool.find((m) => m.provider_id === provider_id && m.model_id === model_id);
  return {
    provider_id,
    model_id,
    default_thinking: effort ?? item?.default_thinking ?? "medium",
  };
}

interface EditorDraft {
  id?: string;
  template: "generic" | "auto_makefun";
  name: string;
  enabled: boolean;
  scheduleKind: "hourly" | "interval" | "cron" | "manual";
  minutes: string;
  cronExpr: string;
  concurrencyLimit: number;
  subagentSlots: number;
  workspaceRoot: string;
  promptTemplate: string;
  promptFile?: string | null;
  completionMarkersText: string;
  mainModel: string | null;
  mainEffort: ThinkingLevel | null;
  subagentModel: string | null;
  subagentEffort: ThinkingLevel | null;
  deliveryHook: string | null;
}

function emptyDraft(defaultRoot?: string): EditorDraft {
  return {
    template: "generic",
    name: "",
    enabled: true,
    scheduleKind: "hourly",
    minutes: "60",
    cronExpr: "0 3 * * *",
    concurrencyLimit: 2,
    subagentSlots: 2,
    workspaceRoot: defaultRoot ?? "",
    promptTemplate: "",
    completionMarkersText: "[automation:done], [automation:none]",
    mainModel: null,
    mainEffort: null,
    subagentModel: null,
    subagentEffort: null,
    deliveryHook: null,
  };
}

function draftFromRecord(a: AutomationRecord): EditorDraft {
  return {
    id: a.id,
    template: a.template,
    name: displayAutomationName(a),
    enabled: a.enabled,
    scheduleKind: a.schedule.kind,
    minutes: String(a.schedule.minutes ?? 60),
    cronExpr: a.schedule.expr ?? "0 * * * *",
    concurrencyLimit: a.concurrency_limit || 2,
    subagentSlots: a.subagent_slots ?? 2,
    workspaceRoot: a.workspace_root ?? "",
    promptTemplate: a.prompt_template ?? "",
    promptFile: a.prompt_file ?? null,
    completionMarkersText: (a.completion_markers ?? []).join(", "),
    mainModel: a.main_model ?? null,
    mainEffort: a.main_effort ?? null,
    subagentModel: a.subagent_model ?? null,
    subagentEffort: a.subagent_effort ?? null,
    deliveryHook: a.delivery_hook ?? null,
  };
}

export function AutomationsSection(props: AutomationsSectionProps) {
  const [editing, setEditing] = createSignal<EditorDraft | null>(null);
  const [formError, setFormError] = createSignal("");

  const patchDraft = (patch: Partial<EditorDraft>) => {
    setFormError("");
    setEditing((cur) => (cur ? { ...cur, ...patch } : cur));
  };

  const openCreate = () => {
    setFormError("");
    setEditing(emptyDraft(props.defaultWorkspaceRoot));
  };

  const openEdit = (record: AutomationRecord) => {
    setFormError("");
    setEditing(draftFromRecord(record));
  };

  const submitDraft = async (e: Event) => {
    e.preventDefault();
    const d = editing();
    if (!d) return;
    if (!d.name.trim()) {
      setFormError("请填写任务名称");
      return;
    }
    if (!d.promptTemplate.trim() && d.template === "generic") {
      setFormError("请填写任务提示词模板");
      return;
    }
    const markers = d.completionMarkersText
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    const input: AutomationInput = {
      ...(d.id ? { id: d.id } : {}),
      name: d.name.trim(),
      template: d.template,
      enabled: d.enabled,
      schedule: {
        kind: d.scheduleKind,
        ...(d.scheduleKind === "interval" ? { minutes: Math.max(1, Math.min(10080, Number(d.minutes) || 60)) } : {}),
        ...(d.scheduleKind === "cron" ? { expr: d.cronExpr.trim() || "0 * * * *" } : {}),
      },
      concurrency_limit: Math.max(1, Math.min(10, d.concurrencyLimit)),
      subagent_slots: Math.max(1, Math.min(8, d.subagentSlots)),
      workspace_root: d.workspaceRoot.trim() || null,
      prompt_template: d.promptTemplate.trim(),
      completion_markers: markers,
      main_model: d.mainModel,
      main_effort: d.mainEffort,
      subagent_model: d.subagentModel,
      subagent_effort: d.subagentEffort,
      delivery_hook: d.deliveryHook,
    };
    const ok = await props.onSave(input);
    if (ok) setEditing(null);
  };

  return (
    <section class="sv2-card">
      <div class="sv2-card-head">
        <div>
          <h3 class="sv2-card-title">定时自动化任务</h3>
          <p class="sv2-card-sub">按定时计划或手动触发自动创建会话执行任务，支持独立工作目录、并发上限与模型覆盖。</p>
        </div>
        <div class="sv2-head-actions">
          <button type="button" class="btn-secondary btn-sm" disabled={props.loading} onClick={props.onRefresh}>
            {props.loading ? "刷新中…" : "刷新"}
          </button>
          <Show when={props.canSave}>
            <button type="button" class="btn-primary btn-sm" onClick={openCreate}>
              <Icon name="plus" size={14} />
              <span>新建任务</span>
            </button>
          </Show>
        </div>
      </div>

      <Show when={!props.canSave}>
        <p class="inline-alert">当前连接暂不支持在线保存定时自动化任务。</p>
      </Show>

      <Show when={editing()}>
        {(draft) => (
          <form class="sv2-auto-editor" onSubmit={(e) => void submitDraft(e)}>
            <div class="sv2-subblock-h">{draft().id ? "编辑定时任务" : "新建定时任务"}</div>
            <div class="sv2-form-grid">
              <label class="field">
                <span>任务名称</span>
                <input
                  type="text"
                  placeholder="例如：夜间回归巡检、定时文档整理"
                  value={draft().name}
                  onInput={(e) => patchDraft({ name: e.currentTarget.value })}
                />
              </label>

              <label class="field">
                <span>触发计划</span>
                <Select
                  ariaLabel="触发计划"
                  value={draft().scheduleKind}
                  options={SCHEDULE_OPTIONS}
                  onChange={(v) => patchDraft({ scheduleKind: v as EditorDraft["scheduleKind"] })}
                />
              </label>

              <Show when={draft().scheduleKind === "interval"}>
                <label class="field">
                  <span>间隔分钟数</span>
                  <input
                    type="number"
                    min="1"
                    max="10080"
                    value={draft().minutes}
                    onInput={(e) => patchDraft({ minutes: e.currentTarget.value })}
                  />
                </label>
              </Show>

              <Show when={draft().scheduleKind === "cron"}>
                <label class="field">
                  <span>Cron 表达式（分 时 日 月 周）</span>
                  <input
                    type="text"
                    class="mono"
                    placeholder="0 3 * * *"
                    value={draft().cronExpr}
                    onInput={(e) => patchDraft({ cronExpr: e.currentTarget.value })}
                  />
                </label>
              </Show>

              <label class="field">
                <span>并发上限（1–10）</span>
                <Select
                  ariaLabel="并发上限"
                  value={String(draft().concurrencyLimit)}
                  options={Array.from({ length: 10 }, (_, i) => ({
                    value: String(i + 1),
                    label: `${i + 1} 个并发会话`,
                  }))}
                  onChange={(v) => patchDraft({ concurrencyLimit: Number(v) })}
                />
              </label>

              <label class="field">
                <span>单会话子代理槽位（1–8）</span>
                <Select
                  ariaLabel="子代理槽位"
                  value={String(draft().subagentSlots)}
                  options={Array.from({ length: 8 }, (_, i) => ({ value: String(i + 1), label: `${i + 1} 个子代理` }))}
                  onChange={(v) => patchDraft({ subagentSlots: Number(v) })}
                />
              </label>
            </div>

            <label class="field">
              <span>工作目录（可选，填服务端绝对路径；留空使用任务默认目录）</span>
              <input
                type="text"
                autocomplete="off"
                spellcheck={false}
                placeholder="留空使用默认工作目录"
                value={draft().workspaceRoot}
                onInput={(e) => patchDraft({ workspaceRoot: e.currentTarget.value })}
              />
            </label>

            <div class="sv2-form-grid">
              <div class="field">
                <span>主会话模型与思考强度</span>
                <ModelChoice
                  target={modelToTarget(draft().mainModel, draft().mainEffort, props.pool)}
                  providers={props.providers}
                  pool={props.pool}
                  inherit={{
                    label: "沿用新建会话默认模型",
                    onSelect: () => patchDraft({ mainModel: null, mainEffort: null }),
                  }}
                  onChange={(t) =>
                    patchDraft({
                      mainModel: `${t.provider_id}/${t.model_id}`,
                      mainEffort: t.default_thinking,
                    })
                  }
                  onConfigure={props.onConfigureProviders}
                  onRecheck={props.onRecheckProvider}
                />
              </div>

              <div class="field">
                <span>子代理模型与思考强度</span>
                <ModelChoice
                  target={modelToTarget(draft().subagentModel, draft().subagentEffort, props.pool)}
                  providers={props.providers}
                  pool={props.pool}
                  inherit={{
                    label: "沿用主会话设置",
                    onSelect: () => patchDraft({ subagentModel: null, subagentEffort: null }),
                  }}
                  onChange={(t) =>
                    patchDraft({
                      subagentModel: `${t.provider_id}/${t.model_id}`,
                      subagentEffort: t.default_thinking,
                    })
                  }
                  onConfigure={props.onConfigureProviders}
                  onRecheck={props.onRecheckProvider}
                />
              </div>
            </div>

            <label class="field">
              <span>任务提示词模板</span>
              <Show when={draft().promptFile}>
                {(path) => (
                  <span class="row-d mono" style="margin-bottom:4px">
                    已同步本地文件：{path()}（保存后将直接更新该文件）
                  </span>
                )}
              </Show>
              <textarea
                rows={draft().promptFile || draft().promptTemplate.length > 300 ? 12 : 5}
                style="resize:vertical;line-height:1.55"
                placeholder="触发时自动创建会话并发送给助手的执行指令…"
                value={draft().promptTemplate}
                onInput={(e) => patchDraft({ promptTemplate: e.currentTarget.value })}
              />
            </label>

            <label class="field">
              <span>完成自动归档标记（逗号分隔，可选）</span>
              <input
                type="text"
                class="mono"
                placeholder="[automation:done], [automation:none]"
                value={draft().completionMarkersText}
                onInput={(e) => patchDraft({ completionMarkersText: e.currentTarget.value })}
              />
            </label>

            <Show when={formError()}>
              <p class="inline-alert" role="alert">
                {formError()}
              </p>
            </Show>

            <div class="sv2-editor-actions">
              <button type="button" class="btn-secondary btn-sm" onClick={() => setEditing(null)}>
                取消
              </button>
              <button type="submit" class="btn-primary btn-sm" disabled={props.busyAction.startsWith("auto:save:")}>
                {props.busyAction.startsWith("auto:save:") ? "保存中…" : "保存任务"}
              </button>
            </div>
          </form>
        )}
      </Show>

      <Show when={props.loadError}>
        <LoadError message={"自动化任务读取失败：" + props.loadError} busy={props.loading} onRetry={props.onRefresh} />
      </Show>
      <div class="sv2-auto-list">
        <Show
          when={props.automations.length > 0}
          fallback={
            <Show when={!props.loadError}>
              <div class="sv2-empty-hint">
                {props.loading ? "正在读取自动化任务列表…" : "暂无定时自动化任务，点右上角「新建任务」即可创建。"}
              </div>
            </Show>
          }
        >
          <For each={props.automations}>
            {(auto) => {
              const title = () => displayAutomationName(auto);
              const running = () => auto.status?.running ?? 0;
              return (
                <div class="sv2-auto-item" data-automation-id={auto.id}>
                  <div class="sv2-auto-head">
                    <div class="sv2-auto-title-wrap">
                      <strong>{title()}</strong>
                      <span class={`micro-badge${running() > 0 ? " accent" : auto.enabled ? " ok" : ""}`}>
                        {running() > 0 ? `运行中 ${running()}` : auto.enabled ? "已启用" : "已暂停"}
                      </span>
                      <span class="micro-badge">{scheduleText(auto)}</span>
                    </div>
                    <Toggle
                      label={`启用 ${title()}`}
                      checked={auto.enabled}
                      disabled={!props.canSave || props.busyAction === `auto:save:${auto.id}`}
                      onChange={(enabled) => props.onSave({ ...auto, enabled })}
                    />
                  </div>

                  <div class="sv2-auto-meta mono">
                    <span>并发上限 {auto.concurrency_limit}</span>
                    <Show when={auto.subagent_slots}>
                      <span>子代理槽位 {auto.subagent_slots}</span>
                    </Show>
                    <Show when={auto.main_model}>
                      <span>主模型 {auto.main_model}</span>
                    </Show>
                    <Show when={auto.effective_root ?? auto.workspace_root}>
                      {(root) => (
                        <span class="truncate" title={root()}>
                          目录 {root()}
                        </span>
                      )}
                    </Show>
                    <Show when={auto.enabled && auto.status?.next_run_at_ms}>
                      {(next) => <span>下次 {formatTime(next())}</span>}
                    </Show>
                  </div>

                  <Show when={auto.status?.last_error}>{(err) => <p class="inline-alert">{err()}</p>}</Show>

                  <div class="sv2-auto-ops">
                    <Show when={props.canRun}>
                      <button
                        type="button"
                        class="btn-secondary btn-sm"
                        disabled={props.busyAction === `auto:run:${auto.id}`}
                        onClick={() => void props.onRun(auto.id)}
                      >
                        {props.busyAction === `auto:run:${auto.id}` ? "触发中…" : "立即运行"}
                      </button>
                    </Show>
                    <Show when={props.canSave}>
                      <button type="button" class="btn-ghost btn-sm" onClick={() => openEdit(auto)}>
                        编辑配置
                      </button>
                    </Show>
                    <Show when={props.canDelete}>
                      <button
                        type="button"
                        class="btn-ghost btn-sm danger-text"
                        disabled={props.busyAction === `auto:del:${auto.id}`}
                        onClick={() =>
                          void confirmDialog({
                            title: `删除定时任务「${title()}」？`,
                            text: "已创建的会话不会被删除。",
                            confirm: "删除",
                          }).then((yes) => yes && void props.onDelete(auto.id))
                        }
                      >
                        删除
                      </button>
                    </Show>
                  </div>
                </div>
              );
            }}
          </For>
        </Show>
      </div>
    </section>
  );
}
