import { bi } from '../../theme/i18n.ts'
import { createEffect, createMemo, createSignal, For, type JSX, Show, untrack } from 'solid-js'
import type { MinarController } from '../../kernel/store.ts'
import type {
  AutomationInput,
  AutomationRecord,
  AutomationSchedule,
} from '../../protocol/rpc/wire.ts'
import {
  Badge,
  Btn,
  CompactSelect,
  EmptyNote,
  ErrorAlert,
  IconBtn,
  type SelectOption,
  ToggleSwitch,
} from '../Primitives.tsx'
import { formatClockTime, formatErrorText, type ScheduleKind } from './types.ts'

export interface AutoTabProps {
  readonly controller: MinarController
  readonly onOpenSettings?: (section?: string) => void
  readonly refreshNonce?: number
}

const NEW_EDITOR_ID = '__new__'

const SCHEDULE_OPTIONS: readonly SelectOption<ScheduleKind>[] = [
  { value: 'hourly', label: bi("Hourly", "每整点") },
  { value: 'interval', label: bi("Interval (minutes)", "间隔（分钟）") },
  { value: 'cron', label: bi("Cron expression", "Cron 表达式") },
  { value: 'manual', label: bi("Manual only", "仅手动") },
]

function scheduleBadgeLabel(schedule: AutomationSchedule): string {
  if (schedule.kind === 'hourly') return bi("Hourly", "每整点")
  if (schedule.kind === 'interval') return bi(`Every ${schedule.minutes ?? 60} minutes`, `每 ${schedule.minutes ?? 60} 分钟`)
  if (schedule.kind === 'cron') return `Cron ${schedule.expr ?? '0 * * * *'}`
  return bi("Manual", "手动")
}

function toAutomationInput(record: AutomationRecord, enabledOverride?: boolean): AutomationInput {
  return {
    id: record.id,
    name: record.name,
    template: record.template,
    enabled: enabledOverride !== undefined ? enabledOverride : record.enabled,
    schedule: record.schedule,
    concurrency_limit: record.concurrency_limit,
    workspace_root: record.workspace_root ?? null,
    prompt_template: record.prompt_template,
    completion_markers: [...record.completion_markers],
    main_model: record.main_model ?? null,
    main_effort: record.main_effort ?? null,
    subagent_model: record.subagent_model ?? null,
    subagent_effort: record.subagent_effort ?? null,
    subagent_slots: record.subagent_slots ?? null,
    delivery_hook: record.delivery_hook ?? null,
  }
}

export function AutoTab(props: AutoTabProps): JSX.Element {
  const [loading, setLoading] = createSignal(false)
  const [error, setError] = createSignal<string | null>(null)
  const [busyKey, setBusyKey] = createSignal<string | null>(null)

  const [editingId, setEditingId] = createSignal<string | null>(null)
  const [editingBase, setEditingBase] = createSignal<AutomationRecord | null>(null)
  const [draftName, setDraftName] = createSignal('')
  const [draftScheduleKind, setDraftScheduleKind] = createSignal<ScheduleKind>('hourly')
  const [draftMinutes, setDraftMinutes] = createSignal('60')
  const [draftCron, setDraftCron] = createSignal('0 3 * * *')
  const [draftWorkspaceRoot, setDraftWorkspaceRoot] = createSignal('')
  const [draftPrompt, setDraftPrompt] = createSignal('')
  const [formError, setFormError] = createSignal<string | null>(null)
  let loadGen = 0

  const isConnected = () => props.controller.store.connection().status === 'connected'
  const automations = () => props.controller.automations()
  const activeWorkspacePath = createMemo(() => {
    const sid = props.controller.store.activeSessionId()
    return sid ? (props.controller.store.session(sid).meta().workspacePath ?? '') : ''
  })

  const canSave = createMemo(
    () => !props.controller.store.connection().unsupportedMethods['automation.save'],
  )
  const canDelete = createMemo(
    () => !props.controller.store.connection().unsupportedMethods['automation.delete'],
  )
  const canRun = createMemo(
    () => !props.controller.store.connection().unsupportedMethods['automation.run'],
  )

  const refresh = async (): Promise<void> => {
    const ticket = ++loadGen
    setLoading(true)
    setError(null)
    try {
      await props.controller.refreshAutomations()
    } catch (err) {
      if (ticket === loadGen) setError(formatErrorText(err))
    } finally {
      if (ticket === loadGen) setLoading(false)
    }
  }

  createEffect(() => {
    if (isConnected()) void refresh()
  })

  let lastRefreshNonce = untrack(() => props.refreshNonce ?? 0)
  createEffect(() => {
    const nonce = props.refreshNonce ?? 0
    if (nonce <= lastRefreshNonce) return
    lastRefreshNonce = nonce
    if (isConnected()) void refresh()
  })

  const closeEditor = (): void => {
    setEditingId(null)
    setEditingBase(null)
    setFormError(null)
  }

  const openNewEditor = (): void => {
    if (editingId() === NEW_EDITOR_ID) {
      closeEditor()
      return
    }
    setEditingBase(null)
    setDraftName('')
    setDraftScheduleKind('hourly')
    setDraftMinutes('60')
    setDraftCron('0 3 * * *')
    setDraftWorkspaceRoot(activeWorkspacePath())
    setDraftPrompt('')
    setFormError(null)
    setEditingId(NEW_EDITOR_ID)
  }

  const openEditRecord = (record: AutomationRecord): void => {
    if (editingId() === record.id) {
      closeEditor()
      return
    }
    setEditingBase(record)
    setDraftName(record.name)
    setDraftScheduleKind(record.schedule.kind)
    setDraftMinutes(String(record.schedule.minutes ?? 60))
    setDraftCron(record.schedule.expr ?? '0 3 * * *')
    setDraftWorkspaceRoot(record.workspace_root ?? '')
    setDraftPrompt(record.prompt_template)
    setFormError(null)
    setEditingId(record.id)
  }

  const buildSchedule = (): AutomationSchedule => {
    const kind = draftScheduleKind()
    if (kind === 'interval') {
      const parsed = Number.parseInt(draftMinutes().trim(), 10)
      return { kind, minutes: Number.isFinite(parsed) ? Math.max(1, Math.min(10080, parsed)) : 60 }
    }
    if (kind === 'cron') return { kind, expr: draftCron().trim() || '0 * * * *' }
    return { kind }
  }

  const runAction = async (key: string, fn: () => Promise<void>): Promise<void> => {
    if (busyKey() !== null) return
    setBusyKey(key)
    setError(null)
    try {
      await fn()
    } catch (err) {
      setError(formatErrorText(err))
    } finally {
      if (busyKey() === key) setBusyKey(null)
    }
  }

  const handleSaveEditor = async (): Promise<void> => {
    const name = draftName().trim()
    const promptTemplate = draftPrompt().trim()
    const base = editingBase()
    if (!name) {
      setFormError(bi("Enter a task name", "请输入任务名称"))
      return
    }
    if (!promptTemplate && (base?.template ?? 'generic') === 'generic') {
      setFormError(bi("Enter a task prompt", "请输入任务提示词"))
      return
    }
    const payload: AutomationInput = base
      ? {
          ...toAutomationInput(base),
          name,
          schedule: buildSchedule(),
          workspace_root: draftWorkspaceRoot().trim() || null,
          prompt_template: promptTemplate,
        }
      : {
          name,
          template: 'generic',
          enabled: true,
          schedule: buildSchedule(),
          concurrency_limit: 2,
          subagent_slots: 2,
          workspace_root: draftWorkspaceRoot().trim() || null,
          prompt_template: promptTemplate,
          completion_markers: ['[automation:done]', '[automation:none]'],
        }
    await runAction(`save:${base?.id ?? 'new'}`, async () => {
      await props.controller.saveAutomation(payload)
      closeEditor()
    })
  }

  return (
    <div class="flex h-full flex-col gap-3 overflow-y-auto px-3.5 pt-3 pb-5">
      <Show when={editingId() === null && (canSave() || Boolean(props.onOpenSettings))}>
        <div class="flex items-center justify-end gap-1">
          <Show when={canSave()}>
            <Btn
              iconName="plus"
              label={bi("New scheduled task", "新建定时任务")}
              size="sm"
              variant="ghost"
              surface="paper"
              testID="auto-new-toggle"
              onPress={openNewEditor}
            />
          </Show>
          <Show when={props.onOpenSettings}>
            <IconBtn
              iconName="gear"
              size="sm"
              surface="paper"
              tooltip={bi("Automation and quota settings", "自动化与额度设置")}
              accessibilityLabel={bi("Automation and quota settings", "自动化与额度设置")}
              testID="auto-open-settings"
              onPress={() => props.onOpenSettings?.('decision')}
            />
          </Show>
        </div>
      </Show>

      <ErrorAlert message={error()} />

      <Show when={editingId() !== null}>
        <div
          data-testid="auto-editor"
          class="flex flex-col gap-2.5 rounded-[8px] bg-hover-paper p-3"
        >
          <span class="text-[12px] font-medium text-title">
            {editingBase() ? bi("Edit scheduled task", "编辑定时任务") : bi("New scheduled task", "新建定时任务")}
          </span>
          <input
            type="text"
            value={draftName()}
            onInput={(e) => {
              setDraftName(e.currentTarget.value)
              setFormError(null)
            }}
            placeholder={bi("Task name", "任务名称")}
            data-testid="auto-editor-name"
            class="h-8 rounded-[8px] border border-edge bg-raised px-2.5 text-[12px] text-title placeholder:text-muted focus:border-accent"
          />
          <div class="flex items-center gap-2">
            <CompactSelect
              options={SCHEDULE_OPTIONS}
              value={draftScheduleKind()}
              onChange={setDraftScheduleKind}
              size="md"
              minMenuWidth={140}
              testID="auto-editor-schedule"
              accessibilityLabel={bi("Schedule", "调度频率")}
            />
            <Show when={draftScheduleKind() === 'interval'}>
              <input
                type="text"
                value={draftMinutes()}
                onInput={(e) => setDraftMinutes(e.currentTarget.value)}
                placeholder={bi("Minutes (1–10080)", "分钟（1-10080）")}
                data-testid="auto-editor-minutes"
                class="h-8 min-w-0 flex-1 rounded-[8px] border border-edge bg-raised px-2.5 font-mono text-[12px] text-title focus:border-accent"
              />
            </Show>
            <Show when={draftScheduleKind() === 'cron'}>
              <input
                type="text"
                value={draftCron()}
                onInput={(e) => setDraftCron(e.currentTarget.value)}
                placeholder="0 3 * * *"
                data-testid="auto-editor-cron"
                class="h-8 min-w-0 flex-1 rounded-[8px] border border-edge bg-raised px-2.5 font-mono text-[12px] text-title focus:border-accent"
              />
            </Show>
          </div>
          <input
            type="text"
            value={draftWorkspaceRoot()}
            onInput={(e) => setDraftWorkspaceRoot(e.currentTarget.value)}
            placeholder={bi("Working directory (blank for default)", "工作目录（留空使用默认）")}
            data-testid="auto-editor-root"
            class="h-8 rounded-[8px] border border-edge bg-raised px-2.5 font-mono text-[11px] text-title placeholder:text-muted focus:border-accent"
          />
          <textarea
            rows={3}
            value={draftPrompt()}
            onInput={(e) => {
              setDraftPrompt(e.currentTarget.value)
              setFormError(null)
            }}
            placeholder={bi("Task prompt…", "任务提示词…")}
            data-testid="auto-editor-prompt"
            class="w-full resize-y rounded-[8px] border border-edge bg-raised px-2.5 py-2 text-[12px] text-title placeholder:text-muted focus:border-accent"
          />
          <ErrorAlert message={formError()} />
          <div class="flex justify-end gap-1.5">
            <Btn label={bi("Cancel", "取消")} size="sm" variant="ghost" surface="paper" onPress={closeEditor} />
            <Btn
              label={busyKey()?.startsWith('save:') ? bi("Saving…", "保存中…") : bi("Save", "保存")}
              size="sm"
              variant="solid"
              disabled={busyKey() !== null}
              testID="auto-editor-save"
              onPress={() => void handleSaveEditor()}
            />
          </div>
        </div>
      </Show>

      <Show when={automations().length > 0}>
        <div class="border-t border-line">
          <For each={automations()}>
            {(item, idx) => {
              const runningCount = () => item.status?.running ?? 0
              const rootPath = () => item.effective_root ?? item.workspace_root ?? ''
              const nextRun = () => (item.enabled ? item.status?.next_run_at_ms : null)
              const isEditing = () => editingId() === item.id
              return (
                <div
                  data-testid={`auto-item-${item.id}`}
                  class={`flex flex-col gap-1.5 py-2.5 ${idx() > 0 ? 'border-t border-line' : ''} ${
                    isEditing() ? 'rounded-[6px] bg-picked px-2' : ''
                  }`}
                >
                  <div class="flex items-center justify-between gap-2">
                    <div class="flex min-w-0 flex-1 flex-col gap-1">
                      <span class="truncate text-[13px] font-medium text-title">
                        {item.name || item.id}
                      </span>
                      <div class="flex flex-wrap items-center gap-1">
                        <Badge label={scheduleBadgeLabel(item.schedule)} />
                        <Show when={runningCount() > 0}>
                          <Badge label={bi(`Running ${runningCount()}`, `运行中 ${runningCount()}`)} tone="running" />
                        </Show>
                      </div>
                    </div>
                    <ToggleSwitch
                      checked={item.enabled}
                      disabled={busyKey() !== null || !canSave()}
                      testID={`auto-toggle-${item.id}`}
                      accessibilityLabel={bi(`Enable ${item.name || item.id}`, `启用 ${item.name || item.id}`)}
                      onChange={(next) =>
                        void runAction(`toggle:${item.id}`, () =>
                          props.controller
                            .saveAutomation(toAutomationInput(item, next))
                            .then(() => undefined),
                        )
                      }
                    />
                  </div>
                  <Show when={rootPath() || nextRun()}>
                    <div class="flex flex-wrap items-center gap-2 font-mono text-[11px] text-muted">
                      <Show when={rootPath()}>
                        <span class="min-w-0 flex-1 truncate">{rootPath()}</span>
                      </Show>
                      <Show when={nextRun()}>
                        <span class="shrink-0 tabular-nums">{bi(`Next ${formatClockTime(nextRun())}`, `下次 ${formatClockTime(nextRun())}`)}</span>
                      </Show>
                    </div>
                  </Show>
                  <Show when={item.status?.last_error}>
                    {(err) => <div class="line-clamp-2 text-[11px] text-bad">{err()}</div>}
                  </Show>
                  <div class="flex items-center justify-end gap-1 pt-0.5">
                    <Show when={canRun()}>
                      <Btn
                        label={busyKey() === `run:${item.id}` ? bi("Starting…", "启动中…") : bi("Run", "运行")}
                        size="sm"
                        variant="default"
                        disabled={busyKey() !== null}
                        testID={`auto-run-${item.id}`}
                        onPress={() =>
                          void runAction(`run:${item.id}`, () =>
                            props.controller.runAutomation(item.id).then(() => undefined),
                          )
                        }
                      />
                    </Show>
                    <Show when={canSave()}>
                      <IconBtn
                        iconName="edit"
                        size="sm"
                        surface="paper"
                        active={isEditing()}
                        tooltip={bi("Edit task", "编辑任务")}
                        accessibilityLabel={bi("Edit", "编辑")}
                        disabled={busyKey() !== null}
                        testID={`auto-edit-${item.id}`}
                        onPress={() => openEditRecord(item)}
                      />
                    </Show>
                    <Show when={canDelete()}>
                      <IconBtn
                        iconName="trash"
                        size="sm"
                        surface="paper"
                        tooltip={bi("Delete task", "删除任务")}
                        accessibilityLabel={bi("Delete", "删除")}
                        disabled={busyKey() !== null}
                        testID={`auto-delete-${item.id}`}
                        onPress={() =>
                          void runAction(`delete:${item.id}`, async () => {
                            await props.controller.deleteAutomation(item.id)
                            if (editingId() === item.id) closeEditor()
                          })
                        }
                      />
                    </Show>
                  </div>
                </div>
              )
            }}
          </For>
        </div>
      </Show>

      <Show when={automations().length === 0 && editingId() === null && !loading() && !error()}>
        <EmptyNote label={bi("No scheduled tasks", "暂无定时任务")} testID="auto-empty" />
      </Show>
    </div>
  )
}
