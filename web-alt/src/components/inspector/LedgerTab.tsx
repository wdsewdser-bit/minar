import { bi } from '../../theme/i18n.ts'
import { createEffect, createMemo, createSignal, For, type JSX, Show, untrack } from 'solid-js'
import type { MinarController } from '../../kernel/store.ts'
import type { LedgerNote, PinnedItem } from '../../protocol/types.ts'
import {
  Badge,
  type BadgeTone,
  Btn,
  CompactSelect,
  EmptyNote,
  ErrorAlert,
  IconBtn,
  type SelectOption,
  SettingCard,
  SettingRow,
  ToggleSwitch,
} from '../Primitives.tsx'
import {
  collectNoteCitations,
  groupLedgerNotes,
  isClosedLedgerStatus,
  type LedgerTaskGroup,
  parseNoteContent,
} from './ledgerModel.ts'
import { formatClockTime, formatErrorText, type LedgerNoteKind } from './types.ts'

export interface LedgerTabProps {
  readonly controller: MinarController
  readonly refreshNonce?: number
}

const NOTE_KIND_OPTIONS: readonly SelectOption<LedgerNoteKind>[] = [
  { value: 'constraint', label: bi("Constraint", "规则") },
  { value: 'progress', label: bi("Progress", "进度") },
  { value: 'decision', label: bi("Decision", "决策") },
  { value: 'reasoning', label: bi("Rationale", "说明") },
]

const KIND_LABELS: Readonly<Record<string, string>> = {
  constraint: bi("Constraint", "规则"),
  progress: bi("Progress", "进度"),
  decision: bi("Decision", "决策"),
  reasoning: bi("Rationale", "说明"),
}

const PIN_KIND_LABELS: Readonly<Record<PinnedItem['target_kind'], string>> = {
  message: bi("Message", "消息"),
  file_slice: bi("File", "文件"),
  note: bi("Entry", "条目"),
}

const LEDGER_STATUS_LABELS: Readonly<Record<string, string>> = {
  in_progress: bi("In progress", "进行中"),
  active: bi("In progress", "进行中"),
  blocked: bi("Blocked", "阻塞"),
  unverified_evidence: bi("Evidence unverified", "待核验"),
  todo: bi("To do", "待办"),
  done: bi("Completed", "已完成"),
  completed: bi("Completed", "已完成"),
  superseded: bi("Replaced", "已替换"),
  revoked: bi("Revoked", "已撤销"),
}

function ledgerStatusTone(status: string): BadgeTone {
  if (status === 'in_progress' || status === 'active') return 'running'
  if (status === 'done' || status === 'completed') return 'ok'
  if (status === 'blocked' || status === 'unverified_evidence') return 'attn'
  if (status === 'revoked') return 'bad'
  return 'neutral'
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

interface TowerDigestView {
  readonly summary: string
  readonly stats: readonly { readonly label: string; readonly value: string }[]
}

function parseTowerDigest(raw: unknown): TowerDigestView | null {
  if (!isRecord(raw)) return null
  const summary = typeof raw.core_ledger_summary === 'string' ? raw.core_ledger_summary.trim() : ''
  const stats: { readonly label: string; readonly value: string }[] = []
  if (typeof raw.epoch_no === 'number') stats.push({ label: bi("Epoch", "纪元"), value: `#${raw.epoch_no}` })
  if (Array.isArray(raw.chapter_cards))
    stats.push({ label: bi("Chapter", "章节"), value: String(raw.chapter_cards.length) })
  if (Array.isArray(raw.hot_files))
    stats.push({ label: bi("Hot files", "热文件"), value: String(raw.hot_files.length) })
  if (Array.isArray(raw.notes)) stats.push({ label: bi("Entry", "条目"), value: String(raw.notes.length) })
  if (Array.isArray(raw.pinned_items))
    stats.push({ label: bi("Pinned", "置顶"), value: String(raw.pinned_items.length) })
  if (!summary && stats.length === 0) return null
  return { summary, stats }
}

interface EvidencePreview {
  readonly noteId: string
  readonly seq: string
  readonly loading: boolean
  readonly title: string
  readonly meta?: string
  readonly text?: string
}

function parseEvidenceResponse(raw: unknown, noteId: string, seq: string): EvidencePreview {
  const invalid: EvidencePreview = { noteId, seq, loading: false, title: bi("Unable to verify this citation", "无法验证该引用") }
  if (!isRecord(raw) || raw.seq !== seq) return invalid
  if (raw.status === 'missing') return { noteId, seq, loading: false, title: bi("Original record not found", "未找到原始记录") }
  if (raw.status === 'evicted') return { noteId, seq, loading: false, title: bi("Original content has been pruned", "原始内容已清理") }
  if (raw.status === 'unsupported')
    return { noteId, seq, loading: false, title: bi("No preview content for this record", "此记录无可预览内容") }
  if (raw.status !== 'available' || typeof raw.at_ms !== 'number') return invalid

  const metaParts = [formatClockTime(raw.at_ms)]
  if (raw.archived === true) metaParts.push(bi("Collapsed", "已折叠"))
  if (raw.kind === 'tool') {
    const toolName = typeof raw.tool_name === 'string' ? raw.tool_name : 'tool'
    return {
      noteId,
      seq,
      loading: false,
      title: bi(`Tool receipt: ${toolName}`, `工具回执：${toolName}`),
      meta: metaParts.join('  '),
    }
  }
  if (
    (raw.kind === 'user' || raw.kind === 'assistant') &&
    typeof raw.text === 'string' &&
    raw.text.trim()
  ) {
    return {
      noteId,
      seq,
      loading: false,
      title: raw.kind === 'user' ? bi("User message", "用户消息") : bi("Assistant response", "助手回复"),
      meta: metaParts.join('  '),
      text: raw.text.trim(),
    }
  }
  return invalid
}

export function LedgerTab(props: LedgerTabProps): JSX.Element {
  const [formOpen, setFormOpen] = createSignal(false)
  const [draftKind, setDraftKind] = createSignal<LedgerNoteKind>('constraint')
  const [draftPinned, setDraftPinned] = createSignal(true)
  const [draftText, setDraftText] = createSignal('')
  const [saving, setSaving] = createSignal(false)
  const [busyNoteId, setBusyNoteId] = createSignal<string | null>(null)
  const [actionError, setActionError] = createSignal<string | null>(null)
  const [towerLoading, setTowerLoading] = createSignal(false)
  const [towerSnapshot, setTowerSnapshot] = createSignal<{
    readonly sessionId: string
    readonly raw: unknown
  } | null>(null)
  const [evidence, setEvidence] = createSignal<EvidencePreview | null>(null)

  let towerGen = 0
  let evidenceGen = 0

  const activeSessionId = () => props.controller.store.activeSessionId()
  const activeSession = createMemo(() => {
    const sid = activeSessionId()
    return sid ? props.controller.store.session(sid) : null
  })
  const isConnected = () => props.controller.store.connection().status === 'connected'
  const pinnedItems = createMemo(() => activeSession()?.pinnedItems() ?? [])
  const ledgerNotes = createMemo(() => activeSession()?.ledgerNotes() ?? [])
  const groupedNotes = createMemo(() => groupLedgerNotes(ledgerNotes()))
  const openTaskIds = createMemo(() => groupedNotes().open.map((card) => card.id))
  const closedTaskIds = createMemo(() => groupedNotes().closed.map((card) => card.id))
  const taskById = createMemo(
    () =>
      new Map([...groupedNotes().open, ...groupedNotes().closed].map((card) => [card.id, card])),
  )

  const refreshTower = async (sid?: string): Promise<void> => {
    const targetSid = sid ?? activeSessionId()
    if (!targetSid) return
    const ticket = ++towerGen
    setTowerLoading(true)
    setActionError(null)
    try {
      const res = await props.controller.getSessionDetails(targetSid, true)
      if (ticket === towerGen) setTowerSnapshot({ sessionId: targetSid, raw: res.tower_summary })
    } catch (err) {
      if (ticket === towerGen) setActionError(formatErrorText(err))
    } finally {
      if (ticket === towerGen) setTowerLoading(false)
    }
  }

  createEffect(() => {
    const sid = activeSessionId()
    setEvidence(null)
    setActionError(null)
    if (sid && isConnected()) void refreshTower(sid)
  })

  let lastRefreshNonce = untrack(() => props.refreshNonce ?? 0)
  createEffect(() => {
    const nonce = props.refreshNonce ?? 0
    if (nonce <= lastRefreshNonce) return
    lastRefreshNonce = nonce
    if (isConnected() && activeSessionId()) void refreshTower()
  })

  const currentTower = createMemo(() => {
    const snap = towerSnapshot()
    const sid = activeSessionId()
    if (!snap || !sid || snap.sessionId !== sid) return null
    return parseTowerDigest(snap.raw)
  })

  const canUpdateLedger = createMemo(
    () => !props.controller.store.connection().unsupportedMethods['ledger.update'],
  )
  const canTogglePin = createMemo(
    () => !props.controller.store.connection().unsupportedMethods['pin.toggle'],
  )
  const canReadEvidence = createMemo(
    () => !props.controller.store.connection().unsupportedMethods['ledger.evidence'],
  )

  const runNoteAction = async (key: string, fn: () => Promise<void>): Promise<void> => {
    if (busyNoteId() !== null) return
    setBusyNoteId(key)
    setActionError(null)
    try {
      await fn()
    } catch (err) {
      setActionError(formatErrorText(err))
    } finally {
      if (busyNoteId() === key) setBusyNoteId(null)
    }
  }

  const handleSaveDraft = async (): Promise<void> => {
    const sid = activeSessionId()
    const text = draftText().trim()
    if (!sid || !text || saving()) return
    setSaving(true)
    setActionError(null)
    try {
      await props.controller.updateLedger({
        session_id: sid,
        action: 'upsert',
        kind: draftKind(),
        status: 'active',
        content: text,
        is_pinned: draftPinned(),
      })
      setDraftText('')
      setFormOpen(false)
    } catch (err) {
      setActionError(formatErrorText(err))
    } finally {
      setSaving(false)
    }
  }

  const handleReadEvidence = async (noteId: string, seq: string): Promise<void> => {
    const sid = activeSessionId()
    if (!sid) return
    const cur = evidence()
    if (cur && cur.noteId === noteId && cur.seq === seq && !cur.loading) {
      setEvidence(null)
      return
    }
    const ticket = ++evidenceGen
    setEvidence({ noteId, seq, loading: true, title: bi("Loading…", "读取中…") })
    try {
      const raw = await props.controller.readLedgerEvidence({
        session_id: sid,
        note_id: noteId,
        seq,
      })
      if (ticket === evidenceGen) setEvidence(parseEvidenceResponse(raw, noteId, seq))
    } catch (err) {
      if (ticket === evidenceGen)
        setEvidence({ noteId, seq, loading: false, title: formatErrorText(err) })
    }
  }

  const resolvePinnedLabel = (item: PinnedItem): string => {
    if (item.label?.trim()) return item.label.trim()
    const sess = activeSession()
    if (item.target_kind === 'message' && sess) {
      const msg = sess.messages().find((m) => m.message_id === item.target_id)
      if (msg?.text)
        return bi(`${msg.role === 'user' ? bi("You: ","你：") : bi("Assistant: ","助手：")}${msg.text.replace(/\s+/g, ' ').trim()}`, `${msg.role === 'user' ? bi("You: ","你：") : bi("Assistant: ","助手：")}${msg.text.replace(/\s+/g, ' ').trim()}`)
    }
    return item.target_id
  }

  const renderNote = (note: LedgerNote, idx = 0, historical = false): JSX.Element => {
    const parsed = createMemo(() => parseNoteContent(note.content))
    const effectiveStatus = () => parsed().status ?? note.status ?? ''
    const citations = createMemo(() => collectNoteCitations(note, parsed()))
    const noteEvidence = createMemo(() => {
      const ev = evidence()
      return ev && ev.noteId === note.note_id ? ev : null
    })

    return (
      <div
        data-testid={`ledger-note-${note.note_id}`}
        class={`flex flex-col gap-1.5 py-2.5 ${idx > 0 ? 'border-t border-line' : ''}`}
      >
        <div class="flex flex-wrap items-center justify-between gap-1.5">
          <div class="flex min-w-0 flex-1 items-center gap-1.5">
            <Badge label={KIND_LABELS[note.kind] ?? note.kind} />
            <Show when={note.evidence_status}>
              <Badge label={bi("Evidence unverified", "证据待确认")} tone="attn" />
            </Show>
            <Show when={parsed().title || note.task_key}>
              {(t) => <span class="truncate text-[13px] font-medium text-title">{t()}</span>}
            </Show>
          </div>
          <div class="flex shrink-0 items-center gap-1">
            <Show when={note.is_pinned}>
              <Badge label={bi("Pin", "置顶")} tone="attn" />
            </Show>
            <Show when={effectiveStatus()}>
              <Badge
                label={LEDGER_STATUS_LABELS[effectiveStatus()] ?? effectiveStatus()}
                tone={ledgerStatusTone(effectiveStatus())}
              />
            </Show>
          </div>
        </div>

        <div class="whitespace-pre-wrap text-[12px] leading-[19px] text-ink select-text">
          {parsed().text}
        </div>

        <Show when={parsed().nextStep && !isClosedLedgerStatus(effectiveStatus())}>
          {(step) => <div class="text-[11px] text-muted">{bi(`Next step: ${step()}`, `下一步：${step()}`)}</div>}
        </Show>

        <Show when={parsed().anchors.length > 0}>
          <div class="flex flex-wrap gap-1 text-[11px]">
            <For each={parsed().anchors}>
              {(anchor) => (
                <span
                  class="max-w-full truncate rounded-[5px] border border-line px-1.5 py-0.5 font-mono text-ink"
                  title={[anchor.path, anchor.detail].filter(Boolean).join('\n')}
                >
                  {anchor.path}
                </span>
              )}
            </For>
          </div>
        </Show>

        <Show when={citations().length > 0}>
          <div class="flex flex-wrap gap-1">
            <For each={citations()}>
              {(seq) => (
                <button
                  type="button"
                  data-testid={`evidence-chip-${note.note_id}-${seq.seq}`}
                  disabled={!seq.readable || !canReadEvidence() || !isConnected()}
                  onClick={() => void handleReadEvidence(note.note_id, seq.seq)}
                  class="cursor-pointer rounded-[5px] border border-line bg-hover-paper px-1.5 py-0.5 font-mono text-[11px] text-ink hover:border-edge disabled:opacity-45"
                >
                  {`#${seq.seq}`}
                </button>
              )}
            </For>
          </div>
        </Show>

        <Show when={noteEvidence()}>
          {(ev) => (
            <div class="rounded-[6px] border border-line bg-hover-paper p-2 text-[11.5px]">
              <div class="font-medium text-title">{ev().title}</div>
              <Show when={ev().meta}>
                <div class="text-[11px] text-muted">{ev().meta}</div>
              </Show>
              <Show when={ev().text}>
                <div class="mt-1 whitespace-pre-wrap text-ink">{ev().text}</div>
              </Show>
            </div>
          )}
        </Show>

        <div class="flex items-center justify-end gap-1 pt-0.5">
          <Show when={canTogglePin()}>
            <IconBtn
              iconName="pin"
              size="sm"
              surface="paper"
              active={note.is_pinned}
              tooltip={note.is_pinned ? bi("Unpin", "取消置顶") : bi("Pinned", "置顶")}
              accessibilityLabel={note.is_pinned ? bi("Unpin", "取消置顶") : bi("Pinned", "置顶")}
              disabled={busyNoteId() !== null}
              onPress={() => {
                const sid = activeSessionId()
                if (sid) {
                  void runNoteAction(`note-pin:${note.note_id}`, () =>
                    props.controller.togglePin(sid, 'note', note.note_id, !note.is_pinned),
                  )
                }
              }}
            />
          </Show>
          <Show when={!historical && canUpdateLedger() && !isClosedLedgerStatus(effectiveStatus())}>
            <IconBtn
              iconName="check"
              size="sm"
              surface="paper"
              tooltip={bi("Mark complete", "标记完成")}
              accessibilityLabel={bi("Mark complete", "标记完成")}
              disabled={busyNoteId() !== null}
              onPress={() => {
                const sid = activeSessionId()
                if (sid) {
                  void runNoteAction(`note-done:${note.note_id}`, () =>
                    props.controller
                      .updateLedger({
                        session_id: sid,
                        action: 'upsert',
                        note_id: note.note_id,
                        status: 'done',
                      })
                      .then(() => undefined),
                  )
                }
              }}
            />
          </Show>
          <Show when={!historical && canUpdateLedger()}>
            <IconBtn
              iconName="trash"
              size="sm"
              surface="paper"
              tooltip={bi("Delete note", "删除备忘")}
              accessibilityLabel={bi("Delete note", "删除备忘")}
              disabled={busyNoteId() !== null}
              onPress={() => {
                const sid = activeSessionId()
                if (sid) {
                  void runNoteAction(`note-del:${note.note_id}`, () =>
                    props.controller
                      .updateLedger({
                        session_id: sid,
                        action: 'delete',
                        note_id: note.note_id,
                      })
                      .then(() => {
                        if (evidence()?.noteId === note.note_id) setEvidence(null)
                      }),
                  )
                }
              }}
            />
          </Show>
        </div>
      </div>
    )
  }

  const TaskCard = (p: { readonly card: LedgerTaskGroup; readonly initiallyOpen: boolean }) => (
    <details
      open={p.initiallyOpen}
      data-testid={`ledger-task-${p.card.id}`}
      class="rounded-[6px] border border-line px-2.5 py-2"
    >
      <summary class="cursor-pointer text-[12px] text-title">
        <span class="font-medium">{p.card.title}</span>
        <span class="ml-1.5">
          <Badge
            label={LEDGER_STATUS_LABELS[p.card.status] ?? p.card.status}
            tone={ledgerStatusTone(p.card.status)}
          />
        </span>
        <span class="ml-1.5 font-mono text-[10px] text-muted">{p.card.history.length + 1} {bi(" entries", "条")}</span>
      </summary>
      <div class="mt-1 text-[10px] text-muted font-mono">{p.card.id}</div>
      {renderNote(p.card.latest)}
      <Show when={p.card.standing}>
        <details class="border-t border-line py-2 text-[11px]">
          <summary class="cursor-pointer font-medium text-muted">{bi("Standing rules", "持续规则")}</summary>
          <div class="mt-1 whitespace-pre-wrap text-ink">{p.card.standing}</div>
        </details>
      </Show>
      <Show when={p.card.workStyle}>
        <details class="border-t border-line py-2 text-[11px]">
          <summary class="cursor-pointer font-medium text-muted">{bi("Work style", "工作方式")}</summary>
          <div class="mt-1 whitespace-pre-wrap text-ink">{p.card.workStyle}</div>
        </details>
      </Show>
      <Show when={p.card.decisions.length}>
        <div class="border-t border-line pt-2">
          <div class="text-[11px] text-muted font-medium">{bi("Earlier decisions", "早期决策")}</div>
          <For each={p.card.decisions}>{(note, index) => renderNote(note, index(), true)}</For>
        </div>
      </Show>
      <Show when={p.card.flagged.length}>
        <div class="border-t border-line pt-2">
          <div class="text-[11px] text-muted font-medium">{bi("Pinned or unverified", "置顶或待核实")}</div>
          <For each={p.card.flagged}>{(note, index) => renderNote(note, index(), true)}</For>
        </div>
      </Show>
      <Show when={p.card.history.length}>
        <details
          class="border-t border-line py-2 text-[11px]"
          data-testid={`ledger-history-${p.card.id}`}
        >
          <summary class="cursor-pointer font-medium text-muted">{bi(`History ${p.card.history.length}`, `历史记录 ${p.card.history.length}`)}</summary>
          <For each={p.card.history}>{(note, index) => renderNote(note, index(), true)}</For>
        </details>
      </Show>
    </details>
  )

  return (
    <div class="flex h-full flex-col gap-3.5 overflow-y-auto px-3.5 pt-3 pb-5">
      <Show when={!formOpen() && canUpdateLedger()}>
        <div class="flex justify-end">
          <Btn
            iconName="plus"
            label={bi("New note", "新增备忘")}
            size="sm"
            variant="ghost"
            surface="paper"
            disabled={!activeSessionId()}
            testID="ledger-add-toggle"
            onPress={() => {
              setActionError(null)
              setFormOpen(true)
            }}
          />
        </div>
      </Show>

      <ErrorAlert message={actionError()} />

      <Show when={formOpen()}>
        <div
          data-testid="ledger-add-form"
          class="flex flex-col gap-2.5 rounded-[8px] bg-hover-paper p-3"
        >
          <div class="flex items-center justify-between gap-2">
            <CompactSelect
              options={NOTE_KIND_OPTIONS}
              value={draftKind()}
              onChange={setDraftKind}
              size="sm"
              minMenuWidth={120}
              testID="ledger-kind-select"
              accessibilityLabel={bi("Entry type", "条目类型")}
            />
            <div class="flex items-center gap-1.5 text-[12px] text-muted">
              <span>{bi("Pin", "置顶")}</span>
              <ToggleSwitch
                checked={draftPinned()}
                onChange={setDraftPinned}
                testID="ledger-draft-pin"
                accessibilityLabel={bi("Pin this entry", "置顶该条目")}
              />
            </div>
          </div>

          <textarea
            rows={3}
            value={draftText()}
            onInput={(e) => setDraftText(e.currentTarget.value)}
            placeholder={bi("Enter a constraint, progress update or decision…", "输入规则、进度或决策…")}
            data-testid="ledger-draft-input"
            class="w-full resize-y rounded-[8px] border border-edge bg-raised px-2.5 py-2 text-[13px] text-title placeholder:text-muted focus:border-accent"
          />

          <div class="flex justify-end gap-1.5">
            <Btn
              label={bi("Cancel", "取消")}
              size="sm"
              variant="ghost"
              surface="paper"
              onPress={() => setFormOpen(false)}
            />
            <Btn
              label={saving() ? bi("Saving…", "保存中…") : bi("Save", "保存")}
              size="sm"
              variant="solid"
              disabled={!draftText().trim() || saving() || !activeSessionId()}
              testID="ledger-draft-save"
              onPress={() => void handleSaveDraft()}
            />
          </div>
        </div>
      </Show>

      <Show when={currentTower()}>
        {(tower) => (
          <SettingCard title={bi("Context summary", "上下文摘要")} testID="ledger-tower-card">
            <Show when={tower().summary}>
              <div class="py-2.5 text-[12px] leading-[19px] text-ink select-text">
                {tower().summary}
              </div>
            </Show>
            <Show when={tower().stats.length > 0}>
              <div class="flex flex-wrap gap-1.5 border-t border-line py-2">
                <For each={tower().stats}>
                  {(stat) => <Badge label={`${stat.label} ${stat.value}`} />}
                </For>
              </div>
            </Show>
          </SettingCard>
        )}
      </Show>

      <Show when={pinnedItems().length > 0}>
        <SettingCard title={bi(`Pinned ${pinnedItems().length}`, `已置顶 ${pinnedItems().length}`)} testID="ledger-pinned-card">
          <For each={pinnedItems()}>
            {(item, idx) => (
              <SettingRow
                label={resolvePinnedLabel(item)}
                meta={PIN_KIND_LABELS[item.target_kind] ?? item.target_kind}
                divider={idx() > 0}
              >
                <Show when={canTogglePin()}>
                  <IconBtn
                    iconName="pin"
                    size="sm"
                    surface="paper"
                    active
                    tooltip={bi("Unpin", "取消置顶")}
                    accessibilityLabel={bi("Unpin", "取消置顶")}
                    disabled={busyNoteId() !== null}
                    testID={`unpin-${item.target_id}`}
                    onPress={() => {
                      const sid = activeSessionId()
                      if (sid) {
                        void runNoteAction(`pin:${item.target_id}`, () =>
                          props.controller.togglePin(sid, item.target_kind, item.target_id, false),
                        )
                      }
                    }}
                  />
                </Show>
              </SettingRow>
            )}
          </For>
        </SettingCard>
      </Show>

      <Show when={groupedNotes().open.length || groupedNotes().closed.length}>
        <SettingCard title={bi("Task ledger", "任务账本")}>
          <div class="flex flex-col gap-2 py-2">
            <Show when={groupedNotes().open.length}>
              <div class="text-[11px] font-medium text-muted">{bi(`Open tasks ${groupedNotes().open.length}`, `未完成任务 ${groupedNotes().open.length}`)}</div>
              <For each={openTaskIds()}>
                {(id) => (
                  <Show when={taskById().get(id)}>
                    {(card) => <TaskCard card={card()} initiallyOpen={true} />}
                  </Show>
                )}
              </For>
            </Show>
            <Show when={groupedNotes().closed.length}>
              <details data-testid="ledger-closed-fold" class="border-t border-line pt-2">
                <summary class="cursor-pointer text-[11px] font-medium text-muted">{bi(`Closed tasks ${groupedNotes().closed.length}`, `已关闭任务 ${groupedNotes().closed.length}`)}</summary>
                <div class="mt-2 flex flex-col gap-2">
                  <For each={closedTaskIds()}>
                    {(id) => (
                      <Show when={taskById().get(id)}>
                        {(card) => <TaskCard card={card()} initiallyOpen={false} />}
                      </Show>
                    )}
                  </For>
                </div>
              </details>
            </Show>
          </div>
        </SettingCard>
      </Show>
      <Show when={groupedNotes().loose.length}>
        <SettingCard title={bi(`Other entries ${groupedNotes().loose.length}`, `其他条目 ${groupedNotes().loose.length}`)}>
          <For each={groupedNotes().loose}>{(note, index) => renderNote(note, index())}</For>
        </SettingCard>
      </Show>

      <Show
        when={
          !formOpen() &&
          pinnedItems().length === 0 &&
          ledgerNotes().length === 0 &&
          currentTower() === null &&
          !towerLoading()
        }
      >
        <EmptyNote label={bi("No work notes", "暂无工作备忘")} testID="ledger-empty" />
      </Show>
    </div>
  )
}
