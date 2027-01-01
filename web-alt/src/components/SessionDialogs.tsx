import { createEffect, createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import type { MinarController } from '../kernel/store.ts'
import {
  CONSTRAINT_MAX_BYTES,
  type ConstraintView,
  constraintBytes,
  constraintPatch,
  readConstraintView,
  validConstraint,
} from '../protocol/features/composer/sessionConstraint.ts'
import { type RevertPreview, readRevertPreview } from '../protocol/features/revert/revertPreview.ts'
import { errorText } from '../protocol/lib/errors.ts'
import type { RevertMode } from '../protocol/types.ts'
import { COPY } from '../theme/copy.ts'
import { bi } from '../theme/i18n.ts'
import {
  Badge,
  Btn,
  ErrorAlert,
  ModalDialog,
  SegmentedControl,
  SettingCard,
  SettingRow,
  ToggleSwitch,
} from './Primitives.tsx'

function shortWorkspaceName(pathDisplay: string | undefined): string {
  if (!pathDisplay) return ''
  const cleaned = pathDisplay.trim().replace(/[\\/]+$/, '')
  if (!cleaned) return ''
  const parts = cleaned.split(/[\\/]/)
  return parts[parts.length - 1] ?? cleaned
}

function errorMessage(err: unknown): string {
  return errorText(err)
}

// ── 1. CreateSessionDialog ───────────────────────────────────────────────────

export interface CreateSessionDialogProps {
  readonly open: boolean
  readonly onClose: () => void
  readonly controller: MinarController
}

const WORKSPACE_MODES = [
  { id: 'existing', name: bi('Existing workspace', '已有工作区') },
  { id: 'custom', name: bi('Custom path', '自定义路径') },
] as const

type WorkspaceMode = (typeof WORKSPACE_MODES)[number]['id']

export function CreateSessionDialog(props: CreateSessionDialogProps): JSX.Element {
  const [titleDraft, setTitleDraft] = createSignal('')
  const [wsMode, setWsMode] = createSignal<WorkspaceMode>('existing')
  const [selectedWorkspaceId, setSelectedWorkspaceId] = createSignal<string | null>(null)
  const [customPath, setCustomPath] = createSignal('')
  const [ultra, setUltra] = createSignal(false)
  const [busy, setBusy] = createSignal(false)
  const [error, setError] = createSignal<string | null>(null)
  let titleInputEl: HTMLInputElement | undefined

  createEffect(() => {
    if (!props.open) return
    setTitleDraft('')
    setCustomPath('')
    setUltra(false)
    setError(null)
    const list = props.controller.store.workspaces()
    if (list.length > 0) {
      setWsMode('existing')
      setSelectedWorkspaceId(list[0].workspace_id)
    } else {
      setWsMode('custom')
      setSelectedWorkspaceId(null)
    }
    queueMicrotask(() => titleInputEl?.focus())
  })

  const resolvedWorkspaceId = (): string => {
    const picked = selectedWorkspaceId()
    const list = props.controller.store.workspaces()
    if (picked && list.some((w) => w.workspace_id === picked)) return picked
    return list[0]?.workspace_id ?? 'default'
  }

  const selectedWorkspacePath = createMemo(() => {
    const id = resolvedWorkspaceId()
    return (
      props.controller.store.workspaces().find((w) => w.workspace_id === id)?.path_display ?? ''
    )
  })

  const handleSubmit = async (): Promise<void> => {
    if (busy()) return
    const path = customPath().trim()
    const hasWorkspaces = props.controller.store.workspaces().length > 0
    if (wsMode() === 'custom' && hasWorkspaces && !path) {
      setError(bi('Enter the working directory path', '请输入工作目录路径'))
      return
    }
    setBusy(true)
    setError(null)
    try {
      await props.controller.createSession({
        workspace_id: wsMode() === 'existing' ? resolvedWorkspaceId() : 'default',
        ...(wsMode() === 'custom' && path ? { workspace_path: path } : {}),
        title: titleDraft().trim() || COPY.newChat,
        ...(ultra() ? { ultra: true } : {}),
        policy_id: 'default',
      })
      props.onClose()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <ModalDialog
      open={props.open}
      title={COPY.newChat}
      testID="create-session-dialog"
      maxWidth={440}
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Btn
            label={bi('Cancel', '取消')}
            variant="ghost"
            surface="raised"
            disabled={busy()}
            onPress={props.onClose}
          />
          <Btn
            label={busy() ? bi('Creating…', '创建中…') : bi('Create', '创建')}
            variant="solid"
            disabled={busy()}
            testID="create-session-submit"
            onPress={() => void handleSubmit()}
          />
        </>
      }
    >
      <label class="flex flex-col gap-1.5">
        <span class="text-[12px] font-medium text-muted">{bi('Title', '标题')}</span>
        <input
          ref={titleInputEl}
          type="text"
          value={titleDraft()}
          onInput={(e) => setTitleDraft(e.currentTarget.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault()
              void handleSubmit()
            }
          }}
          placeholder={COPY.newChat}
          data-testid="new-session-title"
          aria-label={bi('Chat title', '对话标题')}
          class="h-[34px] rounded-[8px] border border-edge bg-paper px-2.5 text-[13px] text-title placeholder:text-muted focus:border-accent"
        />
      </label>

      <div class="flex flex-col gap-2">
        <SegmentedControl
          options={WORKSPACE_MODES}
          value={wsMode()}
          onChange={(m) => {
            setWsMode(m)
            setError(null)
          }}
          testIDPrefix="create-session-ws-mode"
        />

        <Show
          when={wsMode() === 'existing' && props.controller.store.workspaces().length > 0}
          fallback={
            <input
              type="text"
              value={customPath()}
              onInput={(e) => {
                setCustomPath(e.currentTarget.value)
                setError(null)
              }}
              onKeyDown={(e) => {
                if (e.key === 'Enter') {
                  e.preventDefault()
                  void handleSubmit()
                }
              }}
              placeholder={bi('Working directory path', '工作目录路径')}
              spellcheck={false}
              data-testid="create-session-workspace-path"
              aria-label={bi('Working directory path', '工作目录路径')}
              class="h-[34px] rounded-[8px] border border-edge bg-paper px-2.5 font-mono text-[12px] text-title placeholder:text-muted focus:border-accent"
            />
          }
        >
          <div class="flex flex-col gap-1.5">
            <div class="flex flex-wrap gap-1.5">
              <For each={props.controller.store.workspaces()}>
                {(ws) => {
                  const picked = (): boolean => resolvedWorkspaceId() === ws.workspace_id
                  const label = (): string => shortWorkspaceName(ws.path_display) || ws.workspace_id
                  return (
                    <button
                      type="button"
                      data-testid={`create-session-ws-${ws.workspace_id}`}
                      aria-pressed={picked()}
                      onClick={() => setSelectedWorkspaceId(ws.workspace_id)}
                      class={`inline-flex h-7 max-w-full cursor-pointer items-center rounded-[6px] border px-2.5 text-[12px] font-medium transition-colors ${
                        picked()
                          ? 'border-solid bg-solid text-on-solid'
                          : 'border-edge bg-paper text-ink hover:bg-hover-paper'
                      }`}
                    >
                      <span class="truncate">{label()}</span>
                    </button>
                  )
                }}
              </For>
            </div>
            <Show when={selectedWorkspacePath()}>
              {(p) => <div class="truncate font-mono text-[11px] text-muted">{p()}</div>}
            </Show>
          </div>
        </Show>
      </div>

      <SettingCard>
        <SettingRow label="Ultra">
          <ToggleSwitch
            checked={ultra()}
            onChange={setUltra}
            testID="create-session-ultra"
            accessibilityLabel={bi('Ultra mode', 'Ultra 模式')}
          />
        </SettingRow>
      </SettingCard>

      <ErrorAlert message={error()} />
    </ModalDialog>
  )
}

// ── 2. RenameSessionDialog ───────────────────────────────────────────────────

export interface RenameSessionDialogProps {
  readonly open: boolean
  readonly sessionId: string | null
  readonly currentTitle: string
  readonly onClose: () => void
  readonly controller: MinarController
}

export function RenameSessionDialog(props: RenameSessionDialogProps): JSX.Element {
  const [titleDraft, setTitleDraft] = createSignal('')
  const [busy, setBusy] = createSignal(false)
  const [error, setError] = createSignal<string | null>(null)
  let inputEl: HTMLInputElement | undefined

  createEffect(() => {
    if (!props.open) return
    setTitleDraft(props.currentTitle)
    setError(null)
    queueMicrotask(() => {
      inputEl?.focus()
      inputEl?.select()
    })
  })

  const canSave = createMemo(() => {
    const trimmed = titleDraft().trim()
    return Boolean(
      props.sessionId && trimmed.length > 0 && trimmed !== props.currentTitle && !busy(),
    )
  })

  const handleSave = async (): Promise<void> => {
    const sid = props.sessionId
    const trimmed = titleDraft().trim()
    if (!sid || !trimmed || busy()) return
    setBusy(true)
    setError(null)
    try {
      await props.controller.updateSession(sid, { title: trimmed })
      props.onClose()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <ModalDialog
      open={props.open}
      title={COPY.renameChat}
      testID="rename-session-dialog"
      maxWidth={400}
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Btn
            label={bi('Cancel', '取消')}
            variant="ghost"
            surface="raised"
            disabled={busy()}
            onPress={props.onClose}
          />
          <Btn
            label={busy() ? bi('Saving…', '保存中…') : bi('Save', '保存')}
            variant="solid"
            disabled={!canSave()}
            testID="rename-session-submit"
            onPress={() => void handleSave()}
          />
        </>
      }
    >
      <input
        ref={inputEl}
        type="text"
        value={titleDraft()}
        onInput={(e) => setTitleDraft(e.currentTarget.value)}
        onKeyDown={(e) => {
          if (e.key === 'Enter' && canSave()) {
            e.preventDefault()
            void handleSave()
          }
        }}
        placeholder={bi('Enter chat name', '输入对话名称')}
        data-testid="rename-session-input"
        aria-label={bi('Chat name', '对话名称')}
        class="h-9 rounded-[8px] border border-edge bg-paper px-2.5 text-[13px] text-title placeholder:text-muted focus:border-accent"
      />
      <ErrorAlert message={error()} />
    </ModalDialog>
  )
}

// ── 3. DeleteSessionDialog ───────────────────────────────────────────────────

export interface DeleteSessionDialogProps {
  readonly open: boolean
  readonly sessionId: string | null
  readonly title: string
  readonly onClose: () => void
  readonly controller: MinarController
}

export function DeleteSessionDialog(props: DeleteSessionDialogProps): JSX.Element {
  const [busy, setBusy] = createSignal(false)
  const [error, setError] = createSignal<string | null>(null)

  createEffect(() => {
    if (props.open) setError(null)
  })

  const handleDelete = async (): Promise<void> => {
    const sid = props.sessionId
    if (!sid || busy()) return
    setBusy(true)
    setError(null)
    try {
      await props.controller.deleteSession(sid)
      props.onClose()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setBusy(false)
    }
  }

  return (
    <ModalDialog
      open={props.open}
      title={COPY.deleteChat}
      testID="delete-session-dialog"
      maxWidth={400}
      busy={busy()}
      onClose={props.onClose}
      footer={
        <>
          <Btn
            label={bi('Cancel', '取消')}
            variant="ghost"
            surface="raised"
            disabled={busy()}
            onPress={props.onClose}
          />
          <Btn
            label={busy() ? bi('Deleting…', '删除中…') : bi('Delete', '删除')}
            variant="bad"
            disabled={!props.sessionId || busy()}
            testID="delete-session-submit"
            onPress={() => void handleDelete()}
          />
        </>
      }
    >
      <div class="rounded-[8px] border border-line bg-hover-raised px-3 py-2.5 text-[14px] font-medium text-title">
        {props.title || bi('Untitled chat', '未命名对话')}
      </div>
      <ErrorAlert message={error()} />
    </ModalDialog>
  )
}

// ── 4. RevertDialog ──────────────────────────────────────────────────────────

export interface RevertTarget {
  readonly sessionId: string
  readonly messageId: string
  readonly turn: number
  readonly text: string
}

export interface RevertDialogProps {
  readonly open: boolean
  readonly target: RevertTarget | null
  readonly onClose: () => void
  readonly controller: MinarController
  readonly onRestoredDraft?: (text: string) => void
}

const REVERT_MODES: readonly { readonly id: RevertMode; readonly name: string }[] = [
  { id: 'context_only', name: bi('Conversation only', '仅对话') },
  { id: 'files_only', name: bi('Files only', '仅文件') },
  { id: 'both', name: bi('Conversation and files', '对话与文件') },
]

export function RevertDialog(props: RevertDialogProps): JSX.Element {
  const [mode, setMode] = createSignal<RevertMode>('context_only')
  const [previewing, setPreviewing] = createSignal(false)
  const [reverting, setReverting] = createSignal(false)
  const [preview, setPreview] = createSignal<RevertPreview | null>(null)
  const [rawPreviewText, setRawPreviewText] = createSignal<string | null>(null)
  const [error, setError] = createSignal<string | null>(null)

  createEffect(() => {
    if (!props.open) return
    setMode('context_only')
    setPreview(null)
    setRawPreviewText(null)
    setError(null)
  })

  const quotedText = createMemo(() => {
    const raw = props.target?.text.trim() ?? ''
    return raw.length > 160 ? `${raw.slice(0, 160)}…` : raw
  })

  const dialogTitle = createMemo(() =>
    props.target
      ? bi(`Revert to before turn ${props.target.turn}`, `回滚到第 ${props.target.turn} 轮之前`)
      : COPY.revertChanges,
  )

  const handlePreview = async (): Promise<void> => {
    const t = props.target
    if (!t || previewing() || reverting()) return
    setPreviewing(true)
    setError(null)
    setPreview(null)
    setRawPreviewText(null)
    try {
      const res = await props.controller.previewRevert(t.sessionId, t.messageId, mode())
      const parsed = readRevertPreview(res, mode())
      if (parsed) setPreview(parsed)
      else setRawPreviewText(typeof res === 'string' ? res : JSON.stringify(res, null, 2))
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setPreviewing(false)
    }
  }

  const handleConfirm = async (): Promise<void> => {
    const t = props.target
    if (!t || reverting()) return
    setReverting(true)
    setError(null)
    try {
      const reply = await props.controller.revertSession(t.sessionId, mode(), t.messageId)
      if (reply?.rejection) {
        setError(
          reply.rejection.message ||
            reply.rejection.reason ||
            bi('Revert validation failed', '回滚未通过校验'),
        )
        return
      }
      if (mode() !== 'files_only' && t.text && props.onRestoredDraft) {
        props.onRestoredDraft(t.text)
      }
      props.onClose()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setReverting(false)
    }
  }

  return (
    <ModalDialog
      open={props.open && props.target !== null}
      title={dialogTitle()}
      testID="revert-dialog"
      maxWidth={500}
      busy={reverting()}
      onClose={props.onClose}
      footer={
        <>
          <Btn
            label={bi('Cancel', '取消')}
            variant="ghost"
            surface="raised"
            disabled={reverting()}
            onPress={props.onClose}
          />
          <Btn
            label={previewing() ? bi('Previewing…', '预览中…') : COPY.previewRevert}
            variant="default"
            disabled={previewing() || reverting() || !props.target}
            testID="revert-preview-btn"
            onPress={() => void handlePreview()}
          />
          <Btn
            label={reverting() ? bi('Reverting…', '回滚中…') : bi('Confirm revert', '确认回滚')}
            variant="bad"
            disabled={reverting() || !props.target}
            testID="revert-confirm-btn"
            onPress={() => void handleConfirm()}
          />
        </>
      }
    >
      <Show when={quotedText()}>
        {(q) => (
          <div class="rounded-[8px] border-l-[3px] border-accent bg-hover-raised px-3 py-2 text-[12px] leading-[18px] text-ink">
            {q()}
          </div>
        )}
      </Show>

      <SegmentedControl
        options={REVERT_MODES}
        value={mode()}
        onChange={(next) => {
          setMode(next)
          setPreview(null)
          setRawPreviewText(null)
          setError(null)
        }}
        testIDPrefix="revert-mode"
      />

      <Show when={preview()}>
        {(p) => (
          <div
            data-testid="revert-preview-summary"
            class="flex flex-col gap-2 rounded-[8px] border border-line bg-paper p-3"
          >
            <div class="flex items-center justify-between gap-2">
              <span class="font-mono text-[11px] font-medium text-title">
                {`#${p().target_through_seq}`}
              </span>
              <div class="flex items-center gap-1.5">
                <Show when={p().mode !== 'files_only'}>
                  <Badge
                    label={bi(
                      `Remove ${p().context_messages_removed} messages`,
                      `移除 ${p().context_messages_removed} 条`,
                    )}
                  />
                </Show>
                <Show when={p().mode !== 'context_only'}>
                  <Badge label={bi(`Files ${p().path_count}`, `文件 ${p().path_count}`)} />
                </Show>
                <Show when={p().conflict_count > 0}>
                  <Badge
                    label={bi(`Conflicts ${p().conflict_count}`, `冲突 ${p().conflict_count}`)}
                    tone="bad"
                  />
                </Show>
              </div>
            </div>
            <Show when={p().paths.length > 0}>
              <div class="flex max-h-[140px] flex-col gap-1 overflow-y-auto">
                <For each={p().paths}>
                  {(item) => (
                    <div class="flex items-center gap-1.5">
                      <Badge
                        label={
                          item.action === 'remove' ? bi('Delete', '删除') : bi('Restore', '恢复')
                        }
                        tone={item.action === 'remove' ? 'bad' : 'ok'}
                      />
                      <span class="min-w-0 flex-1 truncate font-mono text-[11px] text-ink">
                        {item.path}
                      </span>
                    </div>
                  )}
                </For>
              </div>
            </Show>
            <Show when={p().conflicts.length > 0}>
              <div class="flex flex-col gap-1">
                <For each={p().conflicts}>
                  {(c) => (
                    <div class="font-mono text-[11px] text-bad">{`${c.path}: ${c.reason}`}</div>
                  )}
                </For>
              </div>
            </Show>
          </div>
        )}
      </Show>

      <Show when={rawPreviewText()}>
        {(raw) => (
          <pre class="m-0 max-h-[160px] overflow-auto rounded-[8px] border border-line bg-paper p-3 font-mono text-[11px] text-ink">
            {raw()}
          </pre>
        )}
      </Show>

      <ErrorAlert message={error()} />
    </ModalDialog>
  )
}

// ── 5. SessionConstraintsDialog ──────────────────────────────────────────────

export interface SessionConstraintsDialogProps {
  readonly open: boolean
  readonly sessionId: string | null
  readonly onClose: () => void
  readonly controller: MinarController
}

export function SessionConstraintsDialog(props: SessionConstraintsDialogProps): JSX.Element {
  const [text, setText] = createSignal('')
  const [loading, setLoading] = createSignal(false)
  const [saving, setSaving] = createSignal(false)
  const [view, setView] = createSignal<ConstraintView | null>(null)
  const [error, setError] = createSignal<string | null>(null)
  let loadGen = 0

  createEffect(() => {
    if (!props.open || !props.sessionId) {
      loadGen += 1
      return
    }
    const sid = props.sessionId
    const ticket = ++loadGen
    setLoading(true)
    setError(null)
    void props.controller
      .getSessionDetails(sid)
      .then((res) => {
        if (ticket !== loadGen) return
        const parsed = readConstraintView(res)
        setView(parsed ?? null)
        setText(parsed?.constraint?.text ?? '')
      })
      .catch((err) => {
        if (ticket === loadGen) setError(errorMessage(err))
      })
      .finally(() => {
        if (ticket === loadGen) setLoading(false)
      })
  })

  const usedBytes = createMemo(() => constraintBytes(text()))
  const isValid = createMemo(() => {
    const trimmed = text().trim()
    return trimmed.length === 0 || validConstraint(text())
  })
  const canSubmit = createMemo(() => validConstraint(text()))

  const handleSave = async (clear = false): Promise<void> => {
    const sid = props.sessionId
    if (!sid || saving()) return
    if (!clear && !canSubmit()) {
      setError(
        bi(
          `Instructions cannot be empty and must not exceed ${CONSTRAINT_MAX_BYTES} bytes`,
          `指令内容不能为空，且须不超过 ${CONSTRAINT_MAX_BYTES} 字节`,
        ),
      )
      return
    }
    setSaving(true)
    setError(null)
    try {
      await props.controller.updateSession(sid, constraintPatch(clear ? null : text().trim()))
      props.onClose()
    } catch (err) {
      setError(errorMessage(err))
    } finally {
      setSaving(false)
    }
  }

  return (
    <ModalDialog
      open={props.open && props.sessionId !== null}
      title={COPY.sessionInstructions}
      testID="session-constraints-dialog"
      maxWidth={540}
      busy={saving()}
      onClose={props.onClose}
      footer={
        <>
          <Show when={Boolean(view()?.constraint)}>
            <Btn
              label={bi('Clear instructions', '清空指令')}
              variant="ghost"
              surface="raised"
              disabled={saving() || loading()}
              testID="constraints-clear-btn"
              onPress={() => void handleSave(true)}
            />
          </Show>
          <div class="flex-1" />
          <Btn
            label={bi('Cancel', '取消')}
            variant="ghost"
            surface="raised"
            disabled={saving()}
            onPress={props.onClose}
          />
          <Btn
            label={saving() ? bi('Saving…', '保存中…') : bi('Save', '保存')}
            variant="solid"
            disabled={saving() || loading() || !canSubmit()}
            testID="constraints-save-btn"
            onPress={() => void handleSave(false)}
          />
        </>
      }
    >
      <div class="flex items-center justify-between text-[12px] text-muted">
        <span>
          {bi(
            'Additional rules and constraints for this conversation only',
            '仅作用于当前对话的附加规则与约束',
          )}
        </span>
        <span class={`font-mono text-[11px] tabular-nums ${isValid() ? 'text-muted' : 'text-bad'}`}>
          {`${usedBytes()} / ${CONSTRAINT_MAX_BYTES} B`}
        </span>
      </div>

      <textarea
        rows={7}
        disabled={loading()}
        value={text()}
        onInput={(e) => {
          setText(e.currentTarget.value)
          setError(null)
        }}
        placeholder={bi(
          'Enter ongoing requirements, prohibitions or output instructions for this conversation…',
          '输入当前对话须持续遵守的规范、禁忌或输出要求…',
        )}
        data-testid="constraints-textarea"
        aria-label={COPY.sessionInstructions}
        class="w-full resize-y rounded-[8px] border border-edge bg-paper p-3 text-[13px] leading-[1.6] text-title placeholder:text-muted focus:border-accent disabled:opacity-55"
      />

      <ErrorAlert
        message={
          error() ??
          (isValid()
            ? null
            : bi(
                `Instructions exceed ${CONSTRAINT_MAX_BYTES} bytes or contain control characters`,
                `指令内容超出 ${CONSTRAINT_MAX_BYTES} 字节或包含控制字符`,
              ))
        }
      />
    </ModalDialog>
  )
}
