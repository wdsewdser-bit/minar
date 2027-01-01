import { bi, locale } from '../theme/i18n.ts'
import { createEffect, createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import type { MinarController } from '../kernel/store.ts'
import type {
  HistorySearchHit,
  ReceiptAttempt,
  RunReceipt,
  TokenField,
} from '../protocol/rpc/wire.ts'
import { serverText } from '../protocol/i18n/serverText.ts'
import { COPY, permissionActionLabelZh } from '../theme/copy.ts'
import { clearRunBaseline, RunDiagnosticsCard } from './inspector/RunDiagnosticsCard.tsx'
import {
  Badge,
  type BadgeTone,
  Btn,
  EmptyNote,
  ErrorAlert,
  ModalDialog,
  SegmentedControl,
  SettingCard,
} from './Primitives.tsx'

function errorMessage(err: unknown): string {
  return serverText(err instanceof Error ? err.message : String(err))
}

function formatShortTime(ms: number | null | undefined): string {
  if (!ms || !Number.isFinite(ms)) return '—'
  const d = new Date(ms)
  const now = new Date()
  const hh = String(d.getHours()).padStart(2, '0')
  const mm = String(d.getMinutes()).padStart(2, '0')
  if (d.toDateString() === now.toDateString()) return `${hh}:${mm}`
  return `${d.getMonth() + 1}/${d.getDate()} ${hh}:${mm}`
}

function formatDurationMs(ms: number | null): string {
  if (ms === null || !Number.isFinite(ms) || ms < 0) return '—'
  if (ms < 1000) return `${Math.round(ms)} ms`
  const sec = ms / 1000
  if (sec < 60) return `${sec.toFixed(sec >= 10 ? 1 : 2)} s`
  const min = Math.floor(sec / 60)
  const rem = Math.round(sec % 60)
  return bi(`${min}m ${rem}s`, `${min} 分 ${rem} 秒`)
}

function formatTokens(n: number | null | undefined): string {
  if (typeof n !== 'number' || !Number.isFinite(n) || n < 0) return '—'
  return n.toLocaleString(locale)
}

// ── 1. ApprovalInboxDialog ───────────────────────────────────────────────────

export interface ApprovalInboxDialogProps {
  readonly open: boolean
  readonly onClose: () => void
  readonly controller: MinarController
  readonly onJumpSession: (sessionId: string) => void
}

export function ApprovalInboxDialog(props: ApprovalInboxDialogProps): JSX.Element {
  const [busy, setBusy] = createSignal(false)
  const [error, setError] = createSignal<string | null>(null)
  let generation = 0

  const loadInbox = async (): Promise<void> => {
    const ticket = ++generation
    setBusy(true)
    setError(null)
    try {
      await props.controller.refreshApprovalInbox()
    } catch (err) {
      if (ticket === generation) setError(errorMessage(err))
    } finally {
      if (ticket === generation) setBusy(false)
    }
  }

  createEffect(() => {
    if (!props.open) {
      generation += 1
      return
    }
    void loadInbox()
  })

  const snapshot = () => props.controller.approvalInbox()

  const items = createMemo(() => {
    const snap = snapshot()
    if (snap) {
      return snap.items.map((item) => {
        const sess = props.controller.store.session(item.session_id)
        const firstPending = sess.exists() ? sess.pendingPermissions()[0] : undefined
        return {
          ...item,
          actionLabel: firstPending ? permissionActionLabelZh(firstPending.action) : null,
        }
      })
    }
    const localItems: {
      readonly session_id: string
      readonly title: string
      readonly pending_count: number
      readonly next_expires_at_ms: number
      readonly actionLabel: string | null
    }[] = []
    for (const sid of props.controller.store.orderedSessionIds()) {
      const sess = props.controller.store.session(sid)
      const pending = sess.pendingPermissions()
      if (pending.length === 0) continue
      const meta = sess.meta()
      const first = pending[0]
      localItems.push({
        session_id: sid,
        title: meta.title || bi("Untitled conversation", "未命名对话"),
        pending_count: pending.length,
        next_expires_at_ms: first?.expires_at_ms ?? 0,
        actionLabel: first ? permissionActionLabelZh(first.action) : null,
      })
    }
    return localItems
  })

  return (
    <ModalDialog
      open={props.open}
      title={COPY.approvalQueue}
      testID="approval-inbox-dialog"
      maxWidth={480}
      onClose={props.onClose}
      footer={
        <>
          <Show when={snapshot()}>
            {(snap) => (
              <span class="flex-1 text-[11px] text-muted tabular-nums">
                {bi(`Updated ${formatShortTime(snap().as_of_ms)}${snap().truncated ? bi(" (first 40 only)","（仅前 40 项）") : ''}`, `更新于 ${formatShortTime(snap().as_of_ms)}${snap().truncated ? bi(" (first 40 only)","（仅前 40 项）") : ''}`)}
              </span>
            )}
          </Show>
          <Btn
            label={busy() ? bi("Refreshing…", "刷新中…") : bi("Refresh", "刷新")}
            variant="default"
            size="sm"
            disabled={busy()}
            testID="approval-inbox-refresh"
            onPress={() => void loadInbox()}
          />
          <Btn label={bi("Close", "关闭")} variant="ghost" surface="raised" size="sm" onPress={props.onClose} />
        </>
      }
    >
      <ErrorAlert message={error()} />

      <Show when={!(busy() && items().length === 0)} fallback={<EmptyNote label={bi("Loading…", "加载中…")} />}>
        <Show
          when={items().length > 0}
          fallback={<EmptyNote iconName="check" label={bi("No pending confirmations", "暂无待确认请求")} />}
        >
          <div class="flex max-h-[340px] flex-col gap-1.5 overflow-y-auto">
            <For each={items()}>
              {(item) => (
                <button
                  type="button"
                  data-testid={`approval-inbox-item-${item.session_id}`}
                  onClick={() => {
                    props.onJumpSession(item.session_id)
                    props.onClose()
                  }}
                  class="flex w-full cursor-pointer items-center justify-between gap-2.5 rounded-[8px] border border-line bg-paper px-3 py-2.5 text-left transition-colors hover:bg-hover-paper active:bg-press-paper"
                >
                  <div class="min-w-0 flex-1">
                    <div class="truncate text-[13px] font-medium text-title">
                      {item.title || bi("Untitled conversation", "未命名对话")}
                    </div>
                    <div class="truncate text-[11px] text-muted tabular-nums">
                      {item.actionLabel
                        ? bi(`${item.actionLabel}, expires ${formatShortTime(item.next_expires_at_ms)}`, `${item.actionLabel}，截止 ${formatShortTime(item.next_expires_at_ms)}`)
                        : bi(`Expires ${formatShortTime(item.next_expires_at_ms)}`, `截止 ${formatShortTime(item.next_expires_at_ms)}`)}
                    </div>
                  </div>
                  <div class="flex shrink-0 items-center gap-1.5">
                    <Badge label={String(item.pending_count)} tone="attn" />
                    <span class="text-muted">›</span>
                  </div>
                </button>
              )}
            </For>
          </div>
        </Show>
      </Show>
    </ModalDialog>
  )
}

// ── 2. HistorySearchDialog ───────────────────────────────────────────────────

export interface HistorySearchDialogProps {
  readonly open: boolean
  readonly sessionId: string | null
  readonly onClose: () => void
  readonly controller: MinarController
  readonly onJumpSession: (sessionId: string) => void
}

type SearchScope = 'current' | 'all'

interface SearchTarget {
  readonly sessionId: string
  readonly title: string
  readonly cursor?: string
}

interface ScopedSearchHit {
  readonly key: string
  readonly sessionId: string
  readonly sessionTitle: string
  readonly hit: HistorySearchHit
}

const SEARCH_SCOPES: readonly { readonly id: SearchScope; readonly name: string }[] = [
  { id: 'current', name: bi("Current conversation", "当前对话") },
  { id: 'all', name: bi("All conversations", "全部对话") },
]

function splitSnippet(hit: HistorySearchHit): readonly [string, string, string] {
  const { snippet, match_start: start, match_end: end } = hit
  if (
    !Number.isInteger(start) ||
    !Number.isInteger(end) ||
    start < 0 ||
    end <= start ||
    end > snippet.length
  ) {
    return [snippet, '', '']
  }
  return [snippet.slice(0, start), snippet.slice(start, end), snippet.slice(end)]
}

export function HistorySearchDialog(props: HistorySearchDialogProps): JSX.Element {
  const [queryDraft, setQueryDraft] = createSignal('')
  const [submittedQuery, setSubmittedQuery] = createSignal('')
  const [scope, setScope] = createSignal<SearchScope>('current')
  const [hits, setHits] = createSignal<readonly ScopedSearchHit[]>([])
  const [remaining, setRemaining] = createSignal<readonly SearchTarget[]>([])
  const [busy, setBusy] = createSignal(false)
  const [searched, setSearched] = createSignal(false)
  const [error, setError] = createSignal<string | null>(null)
  let inputEl: HTMLInputElement | undefined
  let generation = 0

  createEffect(() => {
    if (!props.open) {
      generation += 1
      return
    }
    setScope(props.sessionId ? 'current' : 'all')
    setError(null)
    queueMicrotask(() => inputEl?.focus())
  })

  const buildTargets = (): SearchTarget[] => {
    const store = props.controller.store
    const allIds = store.orderedSessionIds()
    const curId = props.sessionId
    const targetOf = (sid: string): SearchTarget => ({
      sessionId: sid,
      title: store.session(sid).meta().title || bi("Untitled conversation", "未命名对话"),
    })
    if (scope() === 'current' && curId) return [targetOf(curId)]
    const list: SearchTarget[] = []
    if (curId) list.push(targetOf(curId))
    for (const sid of allIds) {
      if (sid !== curId) list.push(targetOf(sid))
    }
    return list
  }

  const searchOneTarget = async (
    target: SearchTarget,
    queryText: string,
    singleTarget: boolean,
  ): Promise<{
    readonly hits: ScopedSearchHit[]
    readonly nextCursor?: string
    readonly err?: string
  }> => {
    try {
      const res = await props.controller.searchHistory(target.sessionId, queryText, target.cursor)
      const mapped = res.hits.map((h) => ({
        key: `${target.sessionId}:${h.seq}:${h.message_id}`,
        sessionId: target.sessionId,
        sessionTitle: target.title,
        hit: h,
      }))
      const nextCursor =
        res.next_cursor && res.next_cursor !== target.cursor ? res.next_cursor : undefined
      return { hits: mapped, nextCursor }
    } catch (err) {
      return { hits: [], err: singleTarget ? errorMessage(err) : undefined }
    }
  }

  const collectSearchBatch = async (
    queryText: string,
    queue: readonly SearchTarget[],
    isStale: () => boolean,
  ): Promise<{
    readonly hits: ScopedSearchHit[]
    readonly remaining: SearchTarget[]
    readonly err?: string
    readonly stale: boolean
  }> => {
    const nextQueue = [...queue]
    const batchHits: ScopedSearchHit[] = []
    const singleTarget = queue.length === 1
    let step = 0

    while (step < 6 && nextQueue.length > 0 && batchHits.length < 20) {
      step += 1
      const target = nextQueue.shift()
      if (!target || isStale()) return { hits: batchHits, remaining: nextQueue, stale: isStale() }
      const result = await searchOneTarget(target, queryText, singleTarget)
      if (isStale()) return { hits: batchHits, remaining: nextQueue, stale: true }
      if (result.err)
        return { hits: batchHits, remaining: nextQueue, err: result.err, stale: false }
      batchHits.push(...result.hits)
      if (result.nextCursor) nextQueue.push({ ...target, cursor: result.nextCursor })
      if (singleTarget && batchHits.length > 0) break
    }
    return { hits: batchHits, remaining: nextQueue, stale: false }
  }

  const runBatch = async (
    queryText: string,
    queue: readonly SearchTarget[],
    append: boolean,
  ): Promise<void> => {
    const ticket = ++generation
    setBusy(true)
    setError(null)
    try {
      const outcome = await collectSearchBatch(queryText, queue, () => ticket !== generation)
      if (outcome.stale) return
      if (outcome.err) setError(outcome.err)
      setHits(append ? [...hits(), ...outcome.hits] : outcome.hits)
      setRemaining(outcome.remaining)
      setSearched(true)
    } finally {
      if (ticket === generation) setBusy(false)
    }
  }

  const startSearch = (): void => {
    const trimmed = queryDraft().trim()
    const charLen = [...trimmed].length
    if (charLen < 2 || charLen > 128) {
      setError(bi("Enter 2 to 128 characters", "请输入 2 至 128 个字符"))
      return
    }
    const targets = buildTargets()
    if (targets.length === 0) {
      setError(bi("No searchable conversations", "暂无可搜索的对话"))
      return
    }
    setSubmittedQuery(trimmed)
    setHits([])
    setRemaining([])
    void runBatch(trimmed, targets, false)
  }

  const showScopeToggle = createMemo(
    () => Boolean(props.sessionId) && props.controller.store.orderedSessionIds().length > 1,
  )

  return (
    <ModalDialog
      open={props.open}
      title={COPY.globalSearch}
      testID="history-search-dialog"
      maxWidth={600}
      onClose={props.onClose}
      footer={
        <Btn label={bi("Close", "关闭")} variant="ghost" surface="raised" size="sm" onPress={props.onClose} />
      }
    >
      <div class="flex items-center gap-2">
        <input
          ref={inputEl}
          type="text"
          value={queryDraft()}
          onInput={(e) => {
            setQueryDraft(e.currentTarget.value)
            setError(null)
          }}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault()
              startSearch()
            }
          }}
          placeholder={bi("Search conversation messages…", "搜索对话消息…")}
          data-testid="history-search-input"
          aria-label={COPY.globalSearch}
          class="h-[34px] min-w-0 flex-1 rounded-[8px] border border-edge bg-paper px-2.5 text-[13px] text-title placeholder:text-muted focus:border-accent"
        />
        <Btn
          label={busy() ? bi("Searching…", "搜索中…") : bi("Search", "搜索")}
          variant="solid"
          size="tall"
          disabled={busy()}
          testID="history-search-submit"
          onPress={startSearch}
        />
      </div>

      <Show when={showScopeToggle()}>
        <SegmentedControl
          options={SEARCH_SCOPES}
          value={scope()}
          onChange={(next) => {
            setScope(next)
            generation += 1
            setHits([])
            setRemaining([])
            setSearched(false)
            setError(null)
          }}
          testIDPrefix="history-search-scope"
          size="sm"
        />
      </Show>

      <ErrorAlert message={error()} />

      <div class="flex max-h-[360px] flex-col gap-1.5 overflow-y-auto">
        <Show when={busy() && hits().length === 0}>
          <EmptyNote label={bi("Searching…", "搜索中…")} />
        </Show>
        <Show when={!busy() && searched() && hits().length === 0}>
          <EmptyNote label={bi("No matching records", "未找到匹配记录")} />
        </Show>
        <For each={hits()}>
          {(item) => {
            const parts = (): readonly [string, string, string] => splitSnippet(item.hit)
            return (
              <button
                type="button"
                data-testid={`history-hit-${item.sessionId}-${item.hit.message_id}`}
                onClick={() => {
                  props.onJumpSession(item.sessionId)
                  props.onClose()
                }}
                class="flex w-full cursor-pointer flex-col gap-1 rounded-[8px] border border-line bg-paper px-3 py-2 text-left transition-colors hover:bg-hover-paper"
              >
                <div class="flex items-center gap-1.5">
                  <Badge
                    label={item.hit.role === 'user' ? bi("User", "用户") : bi("Assistant", "助手")}
                    tone={item.hit.role === 'user' ? 'neutral' : 'running'}
                  />
                  <Show when={scope() === 'all'} fallback={<div class="flex-1" />}>
                    <span class="min-w-0 flex-1 truncate text-[11px] font-medium text-title">
                      {item.sessionTitle}
                    </span>
                  </Show>
                  <Show when={item.hit.archived}>
                    <Badge label={bi("Collapsed", "已折叠")} />
                  </Show>
                  <span class="shrink-0 text-[11px] text-muted tabular-nums">
                    {formatShortTime(item.hit.at_ms)}
                  </span>
                </div>
                <div class="line-clamp-3 text-[12px] leading-[19px] text-ink">
                  {parts()[0]}
                  <Show when={parts()[1].length > 0}>
                    <mark class="rounded bg-hit px-0.5 font-medium text-title">{parts()[1]}</mark>
                  </Show>
                  {parts()[2]}
                </div>
              </button>
            )
          }}
        </For>
        <Show when={remaining().length > 0 && !busy()}>
          <div class="flex justify-center pt-1">
            <Btn
              label={bi("Load more", "加载更多")}
              variant="default"
              size="sm"
              testID="history-search-more"
              onPress={() => void runBatch(submittedQuery(), remaining(), true)}
            />
          </div>
        </Show>
      </div>
    </ModalDialog>
  )
}

// ── 3. RunReceiptDialog ──────────────────────────────────────────────────────

export interface RunReceiptTarget {
  readonly sessionId: string
  readonly runId: string
}

export interface RunReceiptDialogProps {
  readonly open: boolean
  readonly target: RunReceiptTarget | null
  readonly onClose: () => void
  readonly controller: MinarController
}

const TOKEN_FIELDS: readonly { readonly key: TokenField; readonly label: string }[] = [
  { key: 'input_uncached', label: bi("Uncached input", "未缓存输入") },
  { key: 'cache_read', label: bi("Cache read", "缓存读取") },
  { key: 'cache_write', label: bi("Cache write", "缓存写入") },
  { key: 'output', label: bi("Output tokens", "输出 Token") },
  { key: 'reasoning', label: bi("Reasoning tokens", "思考 Token") },
]

function runStateBadge(state: string): { readonly label: string; readonly tone: BadgeTone } {
  switch (state) {
    case 'completed':
    case 'succeeded':
      return { label: bi("Completed", "已完成"), tone: 'ok' }
    case 'running':
      return { label: bi("Running", "运行中"), tone: 'running' }
    case 'failed':
    case 'error':
      return { label: bi("Failed", "失败"), tone: 'bad' }
    case 'interrupted':
    case 'cancelled':
      return { label: bi("Interrupted", "已中断"), tone: 'attn' }
    default:
      return { label: state || bi("Unknown", "未知"), tone: 'neutral' }
  }
}

function ReceiptAttemptRow(props: { readonly attempt: ReceiptAttempt }): JSX.Element {
  const a = () => props.attempt
  const routeLabel = () => {
    const route = a().effective_route ?? a().requested_route
    return route ? `${route.provider_id} / ${route.model_id}` : a().request_key
  }
  const statusTone = (): BadgeTone =>
    a().status === 'complete' ? 'ok' : a().status === 'partial' ? 'attn' : 'neutral'

  return (
    <div class="flex flex-col gap-1 rounded-[8px] border border-line bg-paper px-3 py-2 text-[12px]">
      <div class="flex items-center justify-between gap-2">
        <span class="min-w-0 flex-1 truncate font-mono font-medium text-title">{routeLabel()}</span>
        <div class="flex shrink-0 items-center gap-1.5">
          <Badge label={a().status} tone={statusTone()} />
          <span class="font-mono text-[11px] text-muted tabular-nums">
            {formatShortTime(a().observed_at_ms)}
          </span>
        </div>
      </div>
      <div class="flex flex-wrap items-center gap-3 font-mono text-[11px] text-muted tabular-nums">
        <span>{`↑${formatTokens(a().tokens.input_uncached)}`}</span>
        <span>{`↓${formatTokens(a().tokens.output)}`}</span>
        <Show when={(a().tokens.cache_read ?? 0) > 0}>
          <span>{bi(`Cache read ${formatTokens(a().tokens.cache_read)}`, `缓存读 ${formatTokens(a().tokens.cache_read)}`)}</span>
        </Show>
        <span>{bi(`Cache write ${formatTokens(a().tokens.cache_write)}`, `缓存写入 ${formatTokens(a().tokens.cache_write)}`)}</span>
        <Show when={(a().tokens.reasoning ?? 0) > 0}>
          <span>{bi(`Reasoning ${formatTokens(a().tokens.reasoning)}`, `思考 ${formatTokens(a().tokens.reasoning)}`)}</span>
        </Show>
      </div>
      <Show
        when={
          a().requested_route &&
          a().effective_route &&
          (a().requested_route?.provider_id !== a().effective_route?.provider_id ||
            a().requested_route?.model_id !== a().effective_route?.model_id)
        }
      >
        <div class="text-[11px] text-muted">{bi(`Requested route: ${a().requested_route?.provider_id} / ${a().requested_route?.model_id}`, `请求路由：${a().requested_route?.provider_id} / ${a().requested_route?.model_id}`)}</div>
      </Show>
      <Show
        when={
          a().effective_route?.billing_profile || a().service_tier || a().requested_service_tier
        }
      >
        <div class="text-[11px] text-muted">
          {[
            a().effective_route?.billing_profile,
            a().service_tier,
            a().requested_service_tier && bi(`Requested service tier ${a().requested_service_tier}`, `请求服务档位 ${a().requested_service_tier}`),
          ]
            .filter(Boolean)
            .join(' / ')}
        </div>
      </Show>
    </div>
  )
}

export function RunReceiptDialog(props: RunReceiptDialogProps): JSX.Element {
  const [loading, setLoading] = createSignal(false)
  const [receipt, setReceipt] = createSignal<RunReceipt | null>(null)
  const [error, setError] = createSignal<string | null>(null)
  const [refresh, setRefresh] = createSignal(0)
  const scope = () => {
    const connection = props.controller.store.connection()
    return [
      props.controller.serverOrigin(),
      connection.serverInstanceId,
      connection.device?.id,
    ].join('|')
  }
  createEffect(() => {
    if (props.controller.store.connection().status !== 'connected')
      clearRunBaseline(props.controller)
  })
  let gen = 0

  createEffect(() => {
    refresh()
    if (!props.open || !props.target) {
      gen += 1
      return
    }
    const { sessionId, runId } = props.target
    const ticket = ++gen
    setLoading(true)
    setReceipt(null)
    setError(null)
    void props.controller
      .loadRunReceipt(sessionId, runId)
      .then((res) => {
        if (ticket === gen) setReceipt(res)
      })
      .catch((err) => {
        if (ticket === gen) setError(errorMessage(err))
      })
      .finally(() => {
        if (ticket === gen) setLoading(false)
      })
  })

  const elapsedMs = createMemo(() => {
    const r = receipt()
    if (!r || typeof r.started_at_ms !== 'number' || typeof r.ended_at_ms !== 'number') return null
    return Math.max(0, r.ended_at_ms - r.started_at_ms)
  })

  const visibleTokenFields = createMemo(() => {
    const r = receipt()
    if (!r) return []
    return TOKEN_FIELDS
  })

  return (
    <ModalDialog
      open={props.open && props.target !== null}
      title={COPY.usageDetails}
      testID="run-receipt-dialog"
      maxWidth={560}
      onClose={props.onClose}
      footer={
        <div class="flex justify-end gap-1.5">
          <Btn
            label={bi("Refresh details", "刷新明细")}
            variant="ghost"
            surface="raised"
            size="sm"
            disabled={loading()}
            onPress={() => setRefresh((n) => n + 1)}
          />
          <Btn label={bi("Close", "关闭")} variant="ghost" surface="raised" size="sm" onPress={props.onClose} />
        </div>
      }
    >
      <ErrorAlert message={error()} />
      <Show when={loading()}>
        <EmptyNote label={bi("Loading usage details…", "正在读取用量明细…")} />
      </Show>
      <Show when={receipt()}>
        {(r) => (
          <div class="flex max-h-[440px] flex-col gap-3 overflow-y-auto">
            <div class="flex flex-wrap items-center gap-2">
              <Badge label={runStateBadge(r().state).label} tone={runStateBadge(r().state).tone} />
              <Badge label={formatDurationMs(elapsedMs())} />
              <Badge label={bi(`${r().coverage.total} requests`, `${r().coverage.total} 次请求`)} />
            </div>

            <p class="text-[11px] text-muted">
              {bi("Main model requests only, excluding subagents, prefetch and cache keepalive. Subscription records may aggregate model calls; usage is not a bill and unknown is not zero.", "仅主模型请求，不含子代理、预取与缓存保活。订阅记录可能聚合多次模型调用；用量不是账单，未知不等于零。")}</p>
            <div class="flex flex-wrap gap-1.5">
              <Badge label={bi(`Complete ${r().coverage.complete}`, `完整 ${r().coverage.complete}`)} tone="ok" />
              <Badge label={bi(`Partial ${r().coverage.partial}`, `部分 ${r().coverage.partial}`)} tone="attn" />
              <Badge label={bi(`Unknown ${r().coverage.unknown}`, `未知 ${r().coverage.unknown}`)} />
            </div>
            <RunDiagnosticsCard receipt={r()} client={props.controller} scope={scope()} />

            <SettingCard title={bi("Token totals", "Token 汇总")}>
              <For each={visibleTokenFields()}>
                {(field, idx) => {
                  const row = () => r().totals[field.key]
                  return (
                    <div
                      class={`flex items-center justify-between gap-3 py-2 text-[12px] ${
                        idx() > 0 ? 'border-t border-line' : ''
                      }`}
                    >
                      <span class="text-ink">{field.label}</span>
                      <div class="flex items-center gap-2 font-mono tabular-nums">
                        <span class="text-[11px] text-muted">
                          {`${row()?.reported_attempts ?? 0}/${r().coverage.total}`}
                        </span>
                        <span class="min-w-[72px] text-right font-medium text-title">
                          {formatTokens(row()?.tokens)}
                        </span>
                      </div>
                    </div>
                  )
                }}
              </For>
            </SettingCard>

            <div class="flex flex-col gap-1.5">
              <div class="flex items-center justify-between px-0.5 text-[12px]">
                <span class="font-medium text-muted">{bi("Request details", "请求明细")}</span>
                <Show when={r().attempts_truncated}>
                  <span class="text-[11px] text-muted">{bi("Latest 100 only", "仅最近 100 条")}</span>
                </Show>
              </div>
              <Show
                when={r().attempts.length > 0}
                fallback={<EmptyNote label={bi("No request records", "暂无请求记录")} class="py-3" />}
              >
                <div class="flex flex-col gap-1.5">
                  <For each={r().attempts}>
                    {(attempt) => <ReceiptAttemptRow attempt={attempt} />}
                  </For>
                </div>
              </Show>
            </div>
          </div>
        )}
      </Show>
    </ModalDialog>
  )
}
