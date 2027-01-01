import { bi } from '../theme/i18n.ts'
import {
  type Accessor,
  createEffect,
  createMemo,
  createSignal,
  For,
  type JSX,
  Show,
} from 'solid-js'
import type { ComposerDrafts } from '../../../web/src/features/composer/composerDrafts.ts'
import { validateAttachmentFile } from '../kernel/attachments.ts'
import type { MinarController, SessionMeta } from '../kernel/store.ts'
import { POLICY_OPTIONS } from '../protocol/features/approvals/approvals.ts'
import { contextRingInfo } from '../protocol/features/usage/contextUsage.ts'
import { worstQuotaPercent } from '../protocol/features/usage/quota.ts'
import { explainError } from '../protocol/lib/errors.ts'
import { RpcUnconfirmedError } from '../protocol/rpc/codec.ts'
import { isTransientDisconnectError } from '../protocol/rpc/turn.ts'
import type { ContextUsage, UploadedAttachment } from '../protocol/types.ts'
import { COPY, DELIVERY_OPTIONS, permissionPolicyLabelZh } from '../theme/copy.ts'
import { useTheme } from '../theme/useTheme.tsx'
import { Icon } from './Icon.tsx'
import { ModelThinkingPopover } from './ModelThinkingPopover.tsx'
import {
  ActionMenu,
  type ActionMenuItem,
  CircleActionBtn,
  MeterBar,
  type MeterTone,
  PopoverBox,
  ProgressRing,
  WithTooltip,
} from './Primitives.tsx'
import { StatuslineHud } from './StatuslineHud.tsx'
import './composer-mobile.css'

export interface ComposerDockProps {
  readonly controller: MinarController
  readonly draft: Accessor<string>
  readonly setDraft: (value: string) => void
  readonly composerDrafts?: ComposerDrafts
  readonly inputRef?: (el: HTMLTextAreaElement) => void
  readonly onOpenContextTab?: () => void
  readonly onOpenAgentsTab?: () => void
  readonly onOpenConstraints?: () => void
  readonly onOpenModelsSettings?: () => void
}

interface DraftAttachment {
  readonly localId: string
  readonly name: string
  readonly type: string
  readonly data: Uint8Array | null
  readonly status: 'uploading' | 'ready' | 'error'
  readonly uploaded?: UploadedAttachment
  readonly error?: string
}

function formatCompactTtl(ms: number): string {
  const totalSecs = Math.max(0, Math.round(ms / 1000))
  if (totalSecs < 60) return `${totalSecs}s`
  const mins = Math.floor(totalSecs / 60)
  const secs = totalSecs % 60
  return secs > 0 && mins < 10 ? `${mins}m ${secs}s` : `${mins}m`
}

function formatCompactTokens(count: number): string {
  if (!Number.isFinite(count) || count < 0) return '0'
  if (count < 1000) return String(Math.round(count))
  if (count < 100_000) return `${(count / 1000).toFixed(1)}k`
  return `${Math.round(count / 1000)}k`
}

function formatContextTokenReadout(usage: ContextUsage | null | undefined): string {
  if (!usage || usage.source === 'none' || typeof usage.context_tokens !== 'number') {
    if (usage?.context_window != null) {
      return `0 / ${formatCompactTokens(usage.context_window)}`
    }
    return bi("No data yet", "暂无数据")
  }
  if (usage.context_window != null) {
    return `${formatCompactTokens(usage.context_tokens)} / ${formatCompactTokens(usage.context_window)}`
  }
  return `${formatCompactTokens(usage.context_tokens)} tokens`
}

let attachmentSeq = 0

async function prepareDraftAttachment(file: File): Promise<DraftAttachment> {
  const localId = `att-${++attachmentSeq}`
  const mimeType = file.type || 'application/octet-stream'
  const validationError = validateAttachmentFile({
    name: file.name,
    type: mimeType,
    size: file.size,
  })
  if (validationError) {
    return {
      localId,
      name: file.name,
      type: mimeType,
      data: null,
      status: 'error',
      error: validationError,
    }
  }
  const bytes = new Uint8Array(await file.arrayBuffer())
  return { localId, name: file.name, type: mimeType, data: bytes, status: 'uploading' }
}

function composerPlaceholder(
  archived: boolean,
  running: boolean,
  delivery: 'queue' | 'steer',
): string {
  if (archived) return bi("This chat is archived", "此对话已归档")
  if (running) return delivery === 'steer' ? bi("Steer immediately…", "立即插话…") : bi("Queue message…", "队列发送…")
  return bi("Type a message…", "输入消息…")
}

function contextMeterTone(tone: string | undefined): MeterTone {
  if (tone === 'danger') return 'bad'
  if (tone === 'warn') return 'attn'
  return 'accent'
}

function ComposerAttachmentsStrip(props: {
  readonly items: readonly DraftAttachment[]
  readonly onRetry: (localId: string) => void
  readonly onRemove: (localId: string) => void
}): JSX.Element {
  return (
    <Show when={props.items.length > 0}>
      <div data-testid="attachment-drafts-strip" class="flex flex-wrap items-center gap-1.5">
        <For each={props.items}>
          {(item) => (
            <div
              class={`flex h-[26px] items-center gap-1.5 rounded-[8px] border pr-1 pl-2 text-[12px] ${
                item.status === 'error'
                  ? 'border-bad bg-bad-bg text-bad'
                  : 'border-line bg-hover-raised text-title'
              }`}
            >
              <span class="max-w-[160px] truncate font-medium">{item.name}</span>
              <Show when={item.status === 'uploading'}>
                <span class="text-[11px] text-muted">{bi("Uploading", "上传中")}</span>
              </Show>
              <Show when={item.status === 'error' && item.data !== null}>
                <button
                  type="button"
                  onClick={() => props.onRetry(item.localId)}
                  class="cursor-pointer rounded px-1 text-[11px] font-medium text-bad hover:bg-hover-paper"
                >
                  {bi("Try again", "重试")}
                </button>
              </Show>
              <button
                type="button"
                aria-label={bi(`Remove attachment ${item.name}`, `移除附件 ${item.name}`)}
                onClick={() => props.onRemove(item.localId)}
                class="inline-flex h-[18px] w-[18px] cursor-pointer items-center justify-center rounded text-muted hover:bg-press-raised hover:text-title"
              >
                <Icon name="close" size={11} />
              </button>
            </div>
          )}
        </For>
      </div>
    </Show>
  )
}

function ComposerContextChip(props: {
  readonly info: NonNullable<ReturnType<typeof contextRingInfo>>
  readonly cacheTtlText: string | null
  readonly onOpen: () => void
}): JSX.Element {
  const pct = (): number => Math.round(props.info.percent ?? 0)
  const isDanger = (): boolean => props.info.tone === 'danger' || pct() >= 85
  const isWarn = (): boolean => !isDanger() && (props.info.tone === 'warn' || pct() >= 65)
  const ringTone = (): MeterTone => (isDanger() ? 'bad' : isWarn() ? 'attn' : 'accent')
  const tip = (): string => {
    const base = bi(`Context ${pct()}% ${props.info.label}`, `上下文 ${pct()}% ${props.info.label}`)
    return props.cacheTtlText ? bi(`${base}, cache ${props.cacheTtlText}`, `${base}，缓存 ${props.cacheTtlText}`) : base
  }
  return (
    <WithTooltip text={tip()}>
      <button
        type="button"
        data-testid="composer-context-chip"
        aria-label={bi(`Context usage ${pct()}%`, `上下文用量 ${pct()}%`)}
        onClick={props.onOpen}
        class={`inline-flex h-7 cursor-pointer items-center gap-1.5 rounded-full text-[11.5px] font-medium tabular-nums transition-colors hover:bg-hover-raised ${
          isDanger()
            ? 'bg-bad-bg px-2 text-bad'
            : isWarn()
              ? 'bg-attn-bg px-2 text-attn-text'
              : 'px-1.5 text-muted hover:text-title'
        }`}
      >
        <ProgressRing
          value={pct()}
          tone={ringTone()}
          size={14}
          strokeWidth={2.2}
          testID="composer-context-ring"
        />
        <span>{`${pct()}%`}</span>
      </button>
    </WithTooltip>
  )
}

function ComposerPolicyPicker(props: {
  readonly policyId: string
  readonly open: boolean
  readonly disabled: boolean
  readonly onOpenChange: (next: boolean) => void
  readonly onSelect: (policyId: string) => void
}): JSX.Element {
  const isAutoApprove = (): boolean => props.policyId === 'auto_approve'
  const items = createMemo<readonly ActionMenuItem[]>(() =>
    POLICY_OPTIONS.map(([id]) => ({
      id,
      label: permissionPolicyLabelZh(id),
      iconName: id === 'default' ? 'shield' : 'lock',
      checked: props.policyId === id,
      destructive: id === 'auto_approve',
      testID: `policy-option-${id}`,
      onSelect: () => props.onSelect(id),
    })),
  )
  return (
    <ActionMenu
      open={!props.disabled && props.open}
      onOpenChange={(next) => {
        if (!props.disabled) props.onOpenChange(next)
      }}
      placement="top-start"
      minWidth={168}
      items={items()}
      trigger={
        <WithTooltip text={props.open ? undefined : bi("Permission policy", "权限策略")}>
          <button
            type="button"
            data-testid="policy-picker"
            aria-label={bi(`Permission policy: ${permissionPolicyLabelZh(props.policyId)}`, `权限策略：${permissionPolicyLabelZh(props.policyId)}`)}
            disabled={props.disabled}
            class={`composer-policy-trigger inline-flex h-7 cursor-pointer items-center gap-1 rounded-[8px] px-2 text-[12px] font-medium transition-colors disabled:cursor-default disabled:opacity-45 ${
              props.open ? 'bg-press-raised' : 'hover:bg-hover-raised'
            } ${isAutoApprove() ? 'text-bad' : 'text-ink'}`}
          >
            <Icon
              name={props.policyId === 'default' ? 'shield' : 'lock'}
              size={13}
              class={isAutoApprove() ? 'text-bad' : 'text-muted'}
            />
            <span class="composer-policy-label">{permissionPolicyLabelZh(props.policyId)}</span>
            <Icon name="down" size={11} class={`composer-policy-arrow ${isAutoApprove() ? 'text-bad' : 'text-muted'}`} />
          </button>
        </WithTooltip>
      }
    />
  )
}

function ComposerPlusPopover(props: {
  readonly open: boolean
  readonly disabled: boolean
  readonly subagentCount: number
  readonly ultraEnabled: boolean
  readonly ultraDisabled: boolean
  readonly contextInfo: ReturnType<typeof contextRingInfo>
  readonly contextUsage: ContextUsage | null | undefined
  readonly meterTone: MeterTone
  readonly cacheTtlText: string | null
  readonly quotaPercentText: string | null
  readonly delivery: 'queue' | 'steer'
  readonly onDelivery: (value: 'queue' | 'steer') => void
  readonly onOpenChange: (next: boolean) => void
  readonly onAttachClick: () => void
  readonly onToggleUltra: () => void
  readonly onOpenConstraints?: () => void
  readonly onOpenAgentsTab?: () => void
  readonly onOpenContextTab?: () => void
}): JSX.Element {
  const toneClass = (): string => {
    const tone = props.contextInfo?.tone
    if (tone === 'danger') return 'text-bad'
    if (tone === 'warn') return 'text-attn-text'
    return 'text-muted'
  }
  const readoutText = (): string => {
    const readout = formatContextTokenReadout(props.contextUsage)
    const pct = props.contextInfo?.percent
    return pct != null ? `${Math.round(pct)}%  ${readout}` : readout
  }
  const meterVal = (): number => {
    const pct = props.contextInfo?.percent
    return pct != null ? Math.max(2, Math.round(pct)) : 0
  }

  return (
    <PopoverBox
      open={!props.disabled && props.open}
      onOpenChange={(next) => {
        if (!props.disabled) props.onOpenChange(next)
      }}
      placement="top-start"
      width={264}
      contentClass="composer-plus-popover flex flex-col gap-0.5 p-1.5"
      trigger={
        <WithTooltip text={props.open ? undefined : bi("Add attachments and conversation options", "添加附件与会话选项")}>
          <button type="button" data-testid="composer-plus-btn"
            aria-label={bi("Add attachments and conversation options", "添加附件与会话选项")} aria-expanded={props.open}
            disabled={props.disabled}
            class={`composer-plus-trigger inline-flex h-7 cursor-pointer items-center justify-center gap-1 rounded-[7px] px-2 transition-colors disabled:opacity-40 ${props.open ? 'bg-press-raised text-title' : 'text-muted hover:bg-hover-raised hover:text-title'}`}>
            <Icon name="plus" size={16} />
            <span class="composer-plus-label text-[12px] font-medium sm:hidden">{bi("More", "更多")}</span>
          </button>
        </WithTooltip>
      }
    >
      <button
        type="button"
        data-testid="attach-btn"
        onClick={() => {
          props.onOpenChange(false)
          props.onAttachClick()
        }}
        class="flex h-8 w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 text-[13px] text-title transition-colors hover:bg-hover-raised"
      >
        <Icon name="file" size={14} class="text-muted" />
        <span>{bi("Attach file or image", "附加文件或图片")}</span>
      </button>

      <button
        type="button"
        data-testid="session-constraints-btn"
        onClick={() => {
          props.onOpenChange(false)
          props.onOpenConstraints?.()
        }}
        class="flex h-8 w-full cursor-pointer items-center gap-2 rounded-[6px] px-2.5 text-[13px] text-title transition-colors hover:bg-hover-raised"
      >
        <Icon name="sliders" size={14} class="text-muted" />
        <span>{COPY.sessionInstructions}</span>
      </button>

      <button
        type="button"
        data-testid="mobile-ultra-toggle"
        disabled={props.ultraDisabled}
        onClick={() => {
          props.onOpenChange(false)
          props.onToggleUltra()
        }}
        class="flex h-8 w-full cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2.5 text-[13px] text-title transition-colors hover:bg-hover-raised disabled:cursor-default disabled:opacity-45 sm:hidden"
      >
        <span class="inline-flex items-center gap-2">
          <Icon
            name="sparkle"
            size={14}
            class={props.ultraEnabled ? 'text-accent' : 'text-muted'}
          />
          <span>{bi("Ultra deep collaboration", "Ultra 深度协同")}</span>
        </span>
        <span
          class={`text-[11px] font-medium ${props.ultraEnabled ? 'text-accent' : 'text-muted'}`}
        >
          {props.ultraEnabled ? bi("Enabled", "已开启") : bi("Off", "关闭")}
        </span>
      </button>

      <Show when={props.subagentCount > 0}>
        <button
          type="button"
          data-testid="composer-subagents-btn"
          onClick={() => {
            props.onOpenChange(false)
            props.onOpenAgentsTab?.()
          }}
          class="flex h-8 w-full cursor-pointer items-center justify-between gap-2 rounded-[6px] px-2.5 text-[13px] text-title transition-colors hover:bg-hover-raised"
        >
          <span class="inline-flex items-center gap-2">
            <Icon name="agents" size={14} class="text-muted" />
            <span>{bi("Subagents", "子代理")}</span>
          </span>
          <span class="text-[11px] font-medium text-muted tabular-nums">{props.subagentCount}</span>
        </button>
      </Show>

      <div class="sm:hidden flex flex-col gap-1 px-2.5 py-2">
        <span class="text-[12px] font-medium text-muted">{bi("Delivery during run", "运行时发送方式")}</span>
        <div class="flex items-center gap-1" role="group" aria-label={bi("Delivery during run", "运行时发送方式")}>
          <For each={DELIVERY_OPTIONS}>{(option) =>
            <button type="button" data-testid={`mobile-delivery-${option.id}`}
              aria-pressed={props.delivery === option.id}
              onClick={() => props.onDelivery(option.id)}
              class={`flex flex-1 cursor-pointer items-center justify-center rounded-[6px] px-2 py-2 text-[12px] ${props.delivery === option.id ? 'bg-picked text-title' : 'text-muted hover:bg-hover-raised'}`}>
              {option.name}
            </button>
          }</For>
        </div>
      </div>
      <div class="mx-1 my-1 h-px bg-line" />

      <button
        type="button"
        data-testid="context-meter-btn"
        onClick={() => {
          props.onOpenChange(false)
          props.onOpenContextTab?.()
        }}
        class="flex w-full cursor-pointer flex-col gap-1.5 rounded-[6px] px-2.5 py-2 text-left transition-colors hover:bg-hover-raised"
      >
        <div class="flex items-center justify-between gap-2">
          <span class="text-[12px] font-medium text-title">{bi("Context usage", "上下文用量")}</span>
          <span class={`text-[11px] font-medium tabular-nums ${toneClass()}`}>{readoutText()}</span>
        </div>
        <MeterBar value={meterVal()} tone={props.meterTone} height={4} />
      </button>

      <Show when={props.cacheTtlText}>
        {(ttl) => (
          <div class="flex items-center justify-between px-2.5 py-1 text-[11px]">
            <span class="text-muted">{bi("Prompt cache remaining", "提示词缓存剩余")}</span>
            <span class="font-medium text-ink tabular-nums">{ttl()}</span>
          </div>
        )}
      </Show>
      <Show when={props.quotaPercentText}>
        {(q) => (
          <div class="flex items-center justify-between px-2.5 py-1 text-[11px]">
            <span class="text-muted">{bi("Subscription quota", "订阅额度")}</span>
            <span class="font-medium text-ink tabular-nums">{q()}</span>
          </div>
        )}
      </Show>
    </PopoverBox>
  )
}

export function ComposerDock(props: ComposerDockProps): JSX.Element {
  const theme = useTheme()
  const [focused, setFocused] = createSignal(false)
  const [delivery, setDelivery] = createSignal<'queue' | 'steer'>('queue')
  const [stopping, setStopping] = createSignal(false)
  const [undoingRevert, setUndoingRevert] = createSignal(false)
  const [plusOpen, setPlusOpen] = createSignal(false)
  const [policyOpen, setPolicyOpen] = createSignal(false)
  const [updatingPolicy, setUpdatingPolicy] = createSignal(false)
  const [updatingUltra, setUpdatingUltra] = createSignal(false)
  const [actionError, setActionError] = createSignal<string | null>(null)
  const [attachments, setAttachments] = createSignal<readonly DraftAttachment[]>([])

  let textareaEl: HTMLTextAreaElement | undefined
  let fileInputEl: HTMLInputElement | undefined

  const activeSessionId = (): string | null => props.controller.store.activeSessionId()
  const activeSessionMeta = createMemo<SessionMeta | null>(() => {
    const sid = activeSessionId()
    return sid ? props.controller.store.session(sid).meta() : null
  })

  const isRunning = createMemo(() => Boolean(activeSessionMeta()?.activeRunId))
  const isArchived = createMemo(() => Boolean(activeSessionMeta()?.archived))

  const readyAttachmentIds = createMemo<string[]>(() =>
    attachments()
      .filter((item) => item.status === 'ready' && item.uploaded)
      .map((item) => item.uploaded?.id ?? '')
      .filter(Boolean),
  )

  const hasUploadingAttachments = createMemo(() =>
    attachments().some((item) => item.status === 'uploading'),
  )
  const hasDraftOrAttachments = createMemo(
    () => Boolean(props.draft().trim()) || attachments().length > 0,
  )
  const canSend = createMemo(() => {
    const hasContent = Boolean(props.draft().trim()) || readyAttachmentIds().length > 0
    return (
      hasContent &&
      !hasUploadingAttachments() &&
      !props.controller.sending() &&
      Boolean(activeSessionId()) &&
      !isArchived()
    )
  })

  const showRevertUndo = createMemo(() => {
    const sid = activeSessionId()
    const undo = props.controller.lastRevertUndo()
    return Boolean(sid && undo && undo.sessionId === sid)
  })

  const contextInfo = createMemo(() => contextRingInfo(activeSessionMeta()?.contextUsage))

  const cacheTtlText = createMemo<string | null>(() => {
    const ttl = props.controller.store.cacheTtl()
    return ttl.remainingMs !== null && ttl.remainingMs > 0
      ? formatCompactTtl(ttl.remainingMs)
      : null
  })

  const quotaPercentText = createMemo<string | null>(() => {
    const worst = worstQuotaPercent([...props.controller.store.quotaBuckets()])
    return worst !== null ? `${Math.round(worst)}%` : null
  })

  const activeDeliveryOption = createMemo(
    () => DELIVERY_OPTIONS.find((opt) => opt.id === delivery()) ?? DELIVERY_OPTIONS[0],
  )

  const resizeTextarea = (): void => {
    if (!textareaEl) return
    textareaEl.style.height = 'auto'
    const minimum = parseFloat(getComputedStyle(textareaEl).minHeight) || 36
    textareaEl.style.height = `${Math.min(180, Math.max(minimum, textareaEl.scrollHeight))}px`
  }

  createEffect(() => {
    void props.draft()
    resizeTextarea()
  })

  createEffect(() => {
    void activeSessionId()
    setActionError(null)
    setAttachments([])
    setPlusOpen(false)
    setPolicyOpen(false)
  })

  createEffect(() => {
    if (!isRunning() && stopping()) setStopping(false)
  })

  const uploadDraftItem = async (
    sid: string,
    localId: string,
    name: string,
    type: string,
    data: Uint8Array,
  ): Promise<void> => {
    try {
      const uploaded = await props.controller.uploadAttachment(sid, { name, type, data })
      if (activeSessionId() !== sid) return
      setAttachments((prev) =>
        prev.map((item) =>
          item.localId === localId
            ? { ...item, status: 'ready', uploaded, error: undefined }
            : item,
        ),
      )
    } catch (err) {
      if (activeSessionId() !== sid) return
      setAttachments((prev) =>
        prev.map((item) =>
          item.localId === localId ? { ...item, status: 'error', error: explainError(err) } : item,
        ),
      )
    }
  }

  const handleFilesSelected = async (files: FileList | File[]): Promise<void> => {
    const sid = activeSessionId()
    if (!sid || isArchived()) return
    setActionError(null)
    for (const file of Array.from(files)) {
      const draft = await prepareDraftAttachment(file)
      if (activeSessionId() !== sid) return
      setAttachments((prev) => [...prev, draft])
      if (draft.status === 'uploading' && draft.data) {
        void uploadDraftItem(sid, draft.localId, draft.name, draft.type, draft.data)
      }
    }
  }

  const handleRetryAttachment = (localId: string): void => {
    const sid = activeSessionId()
    const target = attachments().find((item) => item.localId === localId)
    if (!sid || !target?.data) return
    setAttachments((prev) =>
      prev.map((item) =>
        item.localId === localId ? { ...item, status: 'uploading', error: undefined } : item,
      ),
    )
    void uploadDraftItem(sid, localId, target.name, target.type, target.data)
  }

  const handleSend = async (): Promise<void> => {
    if (!canSend()) return
    const sid = activeSessionId()
    if (!sid) return
    const previous = props.draft()
    const text = previous.trim()
    const readyIds = readyAttachmentIds()
    if (!text && readyIds.length === 0) return
    setActionError(null)
    const captured = props.composerDrafts?.capture(sid, attachments().filter((item) => item.status === 'ready').map((item) => item.localId))
    if (captured) props.composerDrafts?.submitting(captured)
    try {
      const sent = await props.controller.sendMessage({
        sessionId: sid,
        text,
        attachments: readyIds.length > 0 ? readyIds : undefined,
        delivery: isRunning() ? delivery() : 'queue',
        onClear: () => {
          if (captured) props.composerDrafts?.confirm(captured,(key) => {
            if (activeSessionId() === sid) setAttachments((items) => items.filter((item) => item.localId !== key))
          })
          else if (activeSessionId() === sid && props.draft() === previous) {
            props.setDraft('')
            setAttachments([])
          }
        },
      })
      if (!sent && captured) props.composerDrafts?.notSent(captured)
    } catch (err) {
      // An ambiguous transport failure may already have sent the message.
      // Keep its in-memory draft but do not persist it as an unsent message.
      const uncertain = err instanceof RpcUnconfirmedError || isTransientDisconnectError(err)
      if (captured && !uncertain) props.composerDrafts?.notSent(captured)
      setActionError(uncertain ? bi("Send status is unconfirmed. Check whether the message was sent in the conversation.", "发送状态未确认，请先在会话中检查消息是否已发送。") : explainError(err))
    }
  }

  const handleStop = async (): Promise<void> => {
    if (!isRunning() || stopping()) return
    setStopping(true)
    setActionError(null)
    try {
      await props.controller.interruptTurn()
    } catch (err) {
      setActionError(explainError(err))
      setStopping(false)
    }
  }

  const handleUndoRevert = async (): Promise<void> => {
    const sid = activeSessionId()
    if (!sid || undoingRevert()) return
    setUndoingRevert(true)
    setActionError(null)
    try {
      await props.controller.revertSession(sid, 'context_only', undefined, true)
    } catch (err) {
      setActionError(explainError(err))
    } finally {
      setUndoingRevert(false)
    }
  }

  const handleSelectPolicy = async (policyId: string): Promise<void> => {
    const sid = activeSessionId()
    if (!sid || updatingPolicy()) return
    setPolicyOpen(false)
    setUpdatingPolicy(true)
    setActionError(null)
    try {
      await props.controller.updateSession(sid, { policy_id: policyId })
    } catch (err) {
      setActionError(explainError(err))
    } finally {
      setUpdatingPolicy(false)
    }
  }

  const handleToggleUltra = async (): Promise<void> => {
    const sid = activeSessionId()
    const meta = activeSessionMeta()
    if (!sid || !meta || updatingUltra() || isArchived()) return
    setUpdatingUltra(true)
    setActionError(null)
    try {
      await props.controller.updateSession(sid, { ultra: !meta.ultra })
    } catch (err) {
      setActionError(explainError(err))
    } finally {
      setUpdatingUltra(false)
    }
  }

  const placeholderText = (): string => composerPlaceholder(isArchived(), isRunning(), delivery())
  const meterTone = (): MeterTone => contextMeterTone(contextInfo()?.tone)

  const plusDisabled = (): boolean => !activeSessionId() || isArchived()

  return (
    <div class="minar-composer-shell ui-workspace-surface mx-auto flex w-full max-w-[772px] shrink-0 flex-col gap-1.5 px-4 pt-1 pb-3.5">
      <input
        ref={fileInputEl}
        type="file"
        multiple
        class="hidden"
        onChange={(e) => {
          const files = e.currentTarget.files
          if (files && files.length > 0) void handleFilesSelected(files)
          e.currentTarget.value = ''
        }}
      />

      {/* Revert Undo Strip */}
      <Show when={showRevertUndo()}>
        <div
          data-testid="revert-undo-strip"
          class="flex h-[30px] items-center justify-between rounded-[8px] border border-line bg-hover-paper px-3 text-[12px]"
        >
          <span class="text-muted">{bi("Changes reverted", "已回滚变更")}</span>
          <button
            type="button"
            data-testid="revert-undo-btn"
            disabled={undoingRevert()}
            onClick={() => void handleUndoRevert()}
            class="cursor-pointer rounded-[6px] px-2 py-0.5 font-medium text-accent transition-colors hover:bg-press-paper disabled:opacity-45"
          >
            {undoingRevert() ? bi("Revoking…", "撤销中…") : bi("Undo", "撤销")}
          </button>
        </div>
      </Show>

      {/* Composer-docked Real-Telemetry Statusline HUD */}
      <StatuslineHud
        controller={props.controller}
        sessionMeta={activeSessionMeta()}
        onOpenContextTab={props.onOpenContextTab}
        onOpenAgentsTab={props.onOpenAgentsTab}
      />

      {/* Floating Tactile Composer Card */}
      <form
        aria-label={bi("Message composer", "消息输入区")}
        onSubmit={(e) => {
          e.preventDefault()
          void handleSend()
        }}
        onDragOver={(e) => {
          if (e.dataTransfer?.types.includes('Files')) e.preventDefault()
        }}
        onDrop={(e) => {
          const files = e.dataTransfer?.files
          if (files && files.length > 0) {
            e.preventDefault()
            void handleFilesSelected(files)
          }
        }}
        data-testid="composer-card"
        class={`minar-composer-card flex flex-col gap-2 rounded-[var(--ui-radius-composer)] border bg-raised px-3.5 py-2.5 shadow-composer transition-[border-color,box-shadow] duration-150 ${
          focused() ? 'border-edge' : 'border-line'
        }`}
      >
        {/* Attachment chips */}
        <ComposerAttachmentsStrip
          items={attachments()}
          onRetry={handleRetryAttachment}
          onRemove={(localId) =>
            setAttachments((prev) => prev.filter((x) => x.localId !== localId))
          }
        />

        {/* Auto-growing multiline input */}
        <textarea
          ref={(el) => {
            textareaEl = el
            props.inputRef?.(el)
          }}
          data-testid="composer-input"
          rows={1}
          readOnly={isArchived()}
          value={props.draft()}
          onInput={(e) => {
            props.setDraft(e.currentTarget.value)
            if (actionError()) setActionError(null)
            resizeTextarea()
          }}
          onFocus={() => {
            setFocused(true)
            props.controller.warmDecision()
          }}
          onBlur={() => setFocused(false)}
          onPaste={(e) => {
            const files = e.clipboardData?.files
            if (files && files.length > 0) {
              e.preventDefault()
              void handleFilesSelected(files)
            }
          }}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) {
              e.preventDefault()
              void handleSend()
            }
          }}
          placeholder={placeholderText()}
          class="min-h-[36px] max-h-[180px] w-full resize-none border-0 bg-transparent py-1 text-[14px] leading-[22px] text-title placeholder:text-muted focus:outline-none"
        />

        <Show when={actionError()}>{(msg) => <div class="text-[12px] text-bad">{msg()}</div>}</Show>

        {/* Bottom controls */}
        <div data-running={isRunning()} data-constraints={Boolean(activeSessionMeta()?.hasSessionConstraint)} data-hidden-hud={theme.statuslineMode() === 'hidden'} class="composer-controls flex h-8 min-w-0 flex-nowrap items-center justify-between gap-1 sm:gap-1.5">
          {/* Left: + Popover, Policy Picker, Active-only Rules chip */}
          <div class="composer-controls-left flex shrink-0 items-center gap-0.5 sm:gap-1">
            <ComposerPlusPopover
              open={plusOpen()}
              disabled={plusDisabled()}
              subagentCount={activeSessionMeta()?.subagentCount ?? 0}
              ultraEnabled={Boolean(activeSessionMeta()?.ultra)}
              ultraDisabled={updatingUltra() || isArchived()}
              contextInfo={contextInfo()}
              contextUsage={activeSessionMeta()?.contextUsage}
              meterTone={meterTone()}
              cacheTtlText={cacheTtlText()}
              quotaPercentText={quotaPercentText()}
              delivery={delivery()}
              onDelivery={setDelivery}
              onOpenChange={setPlusOpen}
              onAttachClick={() => fileInputEl?.click()}
              onToggleUltra={() => void handleToggleUltra()}
              onOpenConstraints={props.onOpenConstraints}
              onOpenAgentsTab={props.onOpenAgentsTab}
              onOpenContextTab={props.onOpenContextTab}
            />

            <Show when={activeSessionMeta()}>
              {(meta) => (
                <ComposerPolicyPicker
                  policyId={meta().policyId}
                  open={policyOpen()}
                  disabled={updatingPolicy() || isArchived()}
                  onOpenChange={setPolicyOpen}
                  onSelect={(id) => void handleSelectPolicy(id)}
                />
              )}
            </Show>

            <Show when={activeSessionMeta()}>
              {(meta) => (
                <button type="button" data-testid="mobile-ultra-inline"
                  aria-pressed={meta().ultra} aria-label={bi("Ultra deep collaboration", "Ultra 深度协同")}
                  disabled={updatingUltra() || isArchived()}
                  onClick={() => void handleToggleUltra()}
                  class={`composer-mobile-ultra sm:hidden inline-flex cursor-pointer items-center gap-1 rounded-full border px-2 text-[12px] font-medium transition-colors disabled:opacity-45 ${meta().ultra ? 'border-accent bg-picked text-title' : 'border-transparent text-muted hover:bg-hover-raised'}`}>
                  <Icon name="sparkle" size={14} class={meta().ultra ? "text-accent" : "text-muted"} />
                  <span class="composer-ultra-label">Ultra</span>
                </button>
              )}
            </Show>

            <Show when={isRunning()}>
              <WithTooltip text={delivery() === 'steer' ? bi("Steer immediately; click to queue", "即时插话，点击切换为排队") : bi("Queue message; click to steer", "排队发送，点击切换为插话")}>
                <button type="button" data-testid="delivery-toggle"
                  aria-label={activeDeliveryOption().accessibilityLabel}
                  onClick={() => setDelivery((d) => d === 'queue' ? 'steer' : 'queue')}
                  class={`composer-delivery-toggle inline-flex h-[26px] cursor-pointer items-center rounded-full border px-2.5 text-[11px] font-medium transition-colors ${delivery() === 'steer' ? 'border-accent bg-picked text-title' : 'border-line bg-hover-raised text-ink hover:bg-press-raised'}`}>
                  {activeDeliveryOption().name}
                </button>
              </WithTooltip>
            </Show>

            {/* Active-only Session Instructions pill */}
            <Show
              when={
                Boolean(activeSessionMeta()?.hasSessionConstraint) &&
                Boolean(props.onOpenConstraints)
              }
            >
              <WithTooltip text={bi("Session instructions enabled. Click to view or edit.", "当前对话已启用会话指令，点击查看或编辑")}>
                <button
                  type="button"
                  data-testid="composer-active-rules-chip"
                  onClick={() => props.onOpenConstraints?.()}
                  class="inline-flex h-6 cursor-pointer items-center gap-1 rounded-full border border-line bg-picked px-2 text-[11px] font-medium text-title transition-colors hover:bg-hover-raised"
                >
                  <Icon name="lock" size={11} class="text-accent" />
                  <span class="hidden sm:inline">{bi("Instructions enabled", "指令已启用")}</span>
                </button>
              </WithTooltip>
            </Show>
          </div>

          {/* Right: Ring fallback (when Statusline hidden), Ultra, Model/Thinking, Single Morphing Stop/Send */}
          <div class="composer-controls-right flex min-w-0 items-center gap-1 sm:gap-1.5">
            <Show
              when={
                theme.statuslineMode() === 'hidden' && props.onOpenContextTab ? contextInfo() : null
              }
            >
              {(info) => (
                <ComposerContextChip
                  info={info()}
                  cacheTtlText={cacheTtlText()}
                  onOpen={() => props.onOpenContextTab?.()}
                />
              )}
            </Show>

            <Show when={activeSessionMeta()}>
              {(meta) => {
                const isUltra = (): boolean => meta().ultra
                const disabled = (): boolean => updatingUltra() || isArchived()
                return (
                  <WithTooltip text={bi("Ultra multi-agent collaboration", "Ultra 多代理深度协同")}>
                    <button
                      type="button"
                      data-testid="ultra-toggle"
                      aria-pressed={isUltra()}
                      disabled={disabled()}
                      onClick={() => void handleToggleUltra()}
                      class={`hidden h-[26px] cursor-pointer items-center gap-1.5 rounded-full border px-2.5 text-[12px] font-medium transition-colors disabled:cursor-default disabled:opacity-45 sm:inline-flex ${
                        isUltra()
                          ? 'border-accent bg-picked text-title'
                          : 'border-transparent text-muted hover:bg-hover-raised hover:text-title'
                      }`}
                    >
                      <Show when={isUltra()}>
                        <span class="h-[5px] w-[5px] rounded-full bg-accent" />
                      </Show>
                      <span>Ultra</span>
                    </button>
                  </WithTooltip>
                )
              }}
            </Show>

            <Show when={activeSessionId()}>
              {(sid) => (
                <div class="composer-model-slot min-w-0">
                  <ModelThinkingPopover
                    controller={props.controller}
                    sessionId={sid()}
                    disabled={isArchived()}
                    running={isRunning()}
                    onOpenModelsSettings={props.onOpenModelsSettings}
                  />
                </div>
              )}
            </Show>

            <div class="composer-submit-group flex shrink-0 items-center gap-1.5">
              <Show when={isRunning() || stopping()}>
                <CircleActionBtn
                  iconName="stop" iconSize={13} size={32}
                  tooltip={bi("Stop run", "停止运行")} testID="composer-stop-btn" accessibilityLabel={bi("Stop run", "停止运行")}
                  disabled={stopping() || !isRunning()} onPress={() => void handleStop()}
                />
              </Show>
              <Show when={!isRunning() || hasDraftOrAttachments()}>
                <CircleActionBtn
                  iconName="send" iconSize={15} size={32}
                  tooltip={isRunning() ? activeDeliveryOption().accessibilityLabel : bi("Send", "发送")}
                  testID="composer-send-btn"
                  accessibilityLabel={isRunning() ? activeDeliveryOption().accessibilityLabel : bi("Send", "发送")}
                  disabled={!canSend()} onPress={() => void handleSend()}
                />
              </Show>
            </div>
          </div>
        </div>
      </form>
    </div>
  )
}
