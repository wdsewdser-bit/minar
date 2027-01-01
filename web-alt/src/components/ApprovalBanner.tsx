import { createEffect, createMemo, createSignal, type JSX, Show } from 'solid-js'
import type { MinarController } from '../kernel/store.ts'
import { explainError } from '../protocol/lib/errors.ts'
import type { PendingPermission, PermissionDecision, PermissionRule } from '../protocol/types.ts'
import { permissionActionLabelZh } from '../theme/copy.ts'
import { bi } from '../theme/i18n.ts'
import { Icon } from './Icon.tsx'

const EMPTY_PERMISSIONS: readonly PendingPermission[] = []

function normalizeActionKey(action: string): string {
  return action.trim().replace(/^h\./, '')
}

function formatSuggestedRuleLabel(rule: PermissionRule, action: string): string {
  if (rule.command_prefix) return rule.command_prefix
  if (rule.directory) {
    const tail = rule.directory.match(/[\\/][^\\/]+(?=[\\/]*$)/)?.[0] ?? rule.directory
    return `…${tail}`
  }
  return permissionActionLabelZh(normalizeActionKey(action))
}

function buildPermissionPreview(perm: PendingPermission): string {
  if (perm.preview?.trim()) return perm.preview.trim()
  if (perm.resources.length > 0) return perm.resources.join('\n')
  return perm.action
}

export interface ApprovalBannerProps {
  readonly controller: MinarController
}

export function ApprovalBanner(props: ApprovalBannerProps): JSX.Element {
  const [submittingId, setSubmittingId] = createSignal<string | null>(null)
  const [submitError, setSubmitError] = createSignal<string | null>(null)

  const pendingItems = createMemo<readonly PendingPermission[]>(() => {
    const sid = props.controller.store.activeSessionId()
    if (!sid) return EMPTY_PERMISSIONS
    return props.controller.store.session(sid).pendingPermissions()
  })

  const current = createMemo<PendingPermission | null>(() => pendingItems()[0] ?? null)
  const isSubmitting = createMemo(() => {
    const item = current()
    return Boolean(item && submittingId() === item.permission_id)
  })

  createEffect(() => {
    const id = current()?.permission_id ?? null
    if (submittingId() && submittingId() !== id) {
      setSubmittingId(null)
    }
    setSubmitError(null)
  })

  const handleReply = async (
    perm: PendingPermission,
    decision: PermissionDecision,
    rule?: PermissionRule,
  ): Promise<void> => {
    if (submittingId() === perm.permission_id) return
    setSubmittingId(perm.permission_id)
    setSubmitError(null)
    try {
      await props.controller.replyPermission(perm.permission_id, decision, rule)
    } catch (err) {
      setSubmitError(explainError(err))
    } finally {
      if (submittingId() === perm.permission_id) setSubmittingId(null)
    }
  }

  return (
    <Show when={current()}>
      {(perm) => (
        <div class="ui-banner-in mx-auto w-full max-w-[772px] bg-paper px-4 pb-1.5">
          <div
            data-testid="approval-banner"
            class="flex flex-col gap-2 rounded-[var(--ui-radius-card)] border border-attn-border bg-attn-bg px-3.5 py-2.5 shadow-card"
          >
            <div class="flex items-center justify-between gap-2">
              <div class="flex min-w-0 flex-1 items-center gap-2">
                <Icon name="shield" size={15} class="text-attn" />
                <span class="truncate text-[13px] font-semibold text-attn-text">
                  {permissionActionLabelZh(normalizeActionKey(perm().action))}
                </span>
              </div>
              <Show when={pendingItems().length > 1}>
                <span class="shrink-0 text-[11px] font-medium text-attn-text tabular-nums">
                  {bi(
                    `${pendingItems().length - 1} more requests awaiting approval`,
                    `还有 ${pendingItems().length - 1} 项待确认`,
                  )}
                </span>
              </Show>
            </div>

            <pre class="m-0 overflow-x-auto pl-[23px] font-mono text-[12px] leading-[1.5] whitespace-pre-wrap break-all text-title select-text">
              {buildPermissionPreview(perm())}
            </pre>

            <Show when={submitError()}>
              {(msg) => <div class="text-[12px] text-bad">{msg()}</div>}
            </Show>

            <div class="flex flex-wrap items-center justify-end gap-1.5">
              <Show when={isSubmitting()}>
                <span class="mr-1 text-[12px] text-attn-text">{bi('Submitting…', '提交中…')}</span>
              </Show>

              <button
                type="button"
                data-testid="approval-reject"
                disabled={isSubmitting()}
                onClick={() => void handleReply(perm(), 'reject')}
                class="inline-flex h-7 cursor-pointer items-center rounded-[var(--ui-radius-cta)] border border-attn-border px-2.5 text-[12px] font-medium text-title transition-colors hover:bg-attn/12 disabled:opacity-45"
              >
                {bi('Deny', '拒绝')}
              </button>

              <Show when={perm().suggested_rule}>
                {(rule) => (
                  <button
                    type="button"
                    data-testid="approval-always"
                    disabled={isSubmitting()}
                    onClick={() => void handleReply(perm(), 'always', rule())}
                    class="inline-flex h-7 max-w-[260px] cursor-pointer items-center truncate rounded-[var(--ui-radius-cta)] border border-attn-border px-2.5 text-[12px] font-medium text-attn-text transition-colors hover:bg-attn/12 disabled:opacity-45"
                  >
                    <span class="truncate">
                      {bi(
                        `Always allow: ${formatSuggestedRuleLabel(rule(), perm().action)}`,
                        `始终允许：${formatSuggestedRuleLabel(rule(), perm().action)}`,
                      )}
                    </span>
                  </button>
                )}
              </Show>

              <Show when={props.controller.canManage()}>
                <button
                  type="button"
                  data-testid={perm().suggested_rule ? 'approval-always-kind' : 'approval-always'}
                  disabled={isSubmitting()}
                  onClick={() => void handleReply(perm(), 'always')}
                  class="inline-flex h-7 cursor-pointer items-center rounded-[var(--ui-radius-cta)] border border-attn-border px-2.5 text-[12px] font-medium text-attn-text transition-colors hover:bg-attn/12 disabled:opacity-45"
                >
                  {bi('Always allow this kind', '始终允许此类')}
                </button>
              </Show>

              <button
                type="button"
                data-testid="approval-once"
                disabled={isSubmitting()}
                onClick={() => void handleReply(perm(), 'once')}
                class="inline-flex h-7 cursor-pointer items-center rounded-[var(--ui-radius-cta)] bg-solid px-3 text-[12px] font-medium text-on-solid shadow-control transition-colors hover:bg-solid-hover active:bg-solid-press disabled:opacity-45"
              >
                {bi('Allow once', '仅本次允许')}
              </button>
            </div>
          </div>
        </div>
      )}
    </Show>
  )
}
