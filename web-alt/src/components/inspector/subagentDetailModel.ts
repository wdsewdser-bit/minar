import { bi } from '../../theme/i18n.ts'
import type { ChildSessionViewData } from '../../protocol/features/subagents/childView.ts'
import { toolDisplayName } from '../../protocol/lib/toolNames.ts'
import type { ChildNote, DurableEvent, SubagentItem } from '../../protocol/types.ts'
import { thinkingLabelFullZh } from '../../theme/copy.ts'

export type SubagentDetailEntry =
  | {
      readonly key: string
      readonly kind: 'reasoning'
      readonly text: string
      readonly streaming: boolean
    }
  | {
      readonly key: string
      readonly kind: 'text' | 'result' | 'message' | 'question' | 'error'
      readonly text: string
    }
  | {
      readonly key: string
      readonly kind: 'tool'
      readonly callId: string
      readonly name: string
      readonly state: string
      readonly summary: string
      readonly argsPreview: string
      readonly outputPreview: string
      readonly errorText: string
      readonly durationMs?: number
    }
  | {
      readonly key: string
      readonly kind: 'window'
      readonly label: string
    }

export interface SubagentRoundModel {
  readonly key: string
  readonly roundNumber: number
  readonly taskText: string
  readonly entries: readonly SubagentDetailEntry[]
  readonly toolCount: number
  readonly status: string
  readonly hasQuestion: boolean
  readonly deferredAssistantId?: string
  readonly isLive: boolean
}

export interface SubagentNoteView {
  readonly key: string
  readonly title: string
  readonly kindLabel: string
  readonly status?: string
  readonly body: string
  readonly nextStep?: string
}

export interface SubagentDetailModel {
  readonly modelDisplay: string
  readonly triggerLabel: string
  readonly earlierRounds: readonly SubagentRoundModel[]
  readonly currentRound: SubagentRoundModel
  readonly notes: readonly SubagentNoteView[]
}

function strField(obj: Record<string, unknown>, key: string): string {
  const val = obj[key]
  return typeof val === 'string' ? val.trim() : ''
}

function formatCompactPayload(val: unknown): string {
  if (val === null || val === undefined) return ''
  if (typeof val === 'string') return val.trim()
  try {
    const json = JSON.stringify(val, null, 2)
    return json.length > 2400 ? `${json.slice(0, 2400)}\n…` : json
  } catch {
    return ''
  }
}

/** Formats `[tier, model]` cleanly with `/` (zero middle-dot separators). */
export function formatSubagentModelDisplay(
  rawModelLabel: string | undefined,
  item: SubagentItem | undefined,
  fallbackThinking?: string,
): string {
  const tier = item?.tier?.trim() ?? ''
  const itemModel = (item?.actual_model ?? item?.model ?? '').trim()
  const effort = thinkingLabelFullZh(item?.thinking ?? fallbackThinking)
  if (tier || itemModel) {
    return [tier, itemModel, effort ? bi(`Thinking: ${effort}`, `思考：${effort}`) : ''].filter(Boolean).join(' / ')
  }
  const rawParts = (rawModelLabel ?? '')
    .split(/\s*\u00b7\s*/)
    .map((part) => part.trim())
    .filter(Boolean)
  return [...rawParts, effort ? bi(`Thinking: ${effort}`, `思考：${effort}`) : ''].filter(Boolean).join(' / ')
}

export function formatSubagentTriggerLabel(item: SubagentItem | undefined): string {
  if (!item?.automatic) return ''
  return item.trigger === 'prefetch' ? bi("Preflight", "预检") : bi("Light assistance", "轻量辅助")
}

function appendPartEntry(
  entries: SubagentDetailEntry[],
  prefix: string,
  seq: string,
  idx: number,
  d: Record<string, unknown>,
  isLive: boolean,
): void {
  const text = typeof d.text === 'string' ? d.text : ''
  if (!text) return
  const partKind = d.kind === 'reasoning' ? 'reasoning' : 'text'
  const prev = entries[entries.length - 1]
  if (prev && prev.kind === partKind) {
    entries[entries.length - 1] =
      prev.kind === 'reasoning'
        ? { ...prev, text: prev.text + text, streaming: isLive }
        : { ...prev, text: prev.text + text }
    return
  }
  if (partKind === 'reasoning') {
    entries.push({
      key: `${prefix}:reasoning:${seq}:${idx}`,
      kind: 'reasoning',
      text,
      streaming: isLive,
    })
  } else {
    entries.push({
      key: `${prefix}:text:${seq}:${idx}`,
      kind: 'text',
      text,
    })
  }
}

function upsertToolEntry(
  entries: SubagentDetailEntry[],
  toolIndexByCallId: Map<string, number>,
  prefix: string,
  seq: string,
  idx: number,
  d: Record<string, unknown>,
): void {
  const callId = strField(d, 'call_id') || `${seq}:${idx}`
  const name = toolDisplayName(strField(d, 'name') || 'tool')
  const state = strField(d, 'state') || 'running'
  const summary =
    strField(d, 'rationale') || strField(d, 'command_summary') || strField(d, 'task_summary')
  const durationMs = typeof d.duration_ms === 'number' ? d.duration_ms : undefined
  const argsPreview = formatCompactPayload(d.arguments)
  const outputPreview =
    strField(d, 'output') || strField(d, 'output_preview') || formatCompactPayload(d.result)
  const errorText = strField(d, 'error')

  const existingIdx = toolIndexByCallId.get(callId)
  const next: SubagentDetailEntry = {
    key: `${prefix}:tool:${callId}`,
    kind: 'tool',
    callId,
    name,
    state,
    summary,
    argsPreview,
    outputPreview,
    errorText,
    durationMs,
  }
  if (existingIdx !== undefined) {
    const prev = entries[existingIdx]
    if (prev.kind === 'tool') {
      entries[existingIdx] = {
        ...next,
        summary: summary || prev.summary,
        argsPreview: argsPreview || prev.argsPreview,
        outputPreview: outputPreview || prev.outputPreview,
        errorText: errorText || prev.errorText,
        durationMs: durationMs ?? prev.durationMs,
      }
      return
    }
  }
  toolIndexByCallId.set(callId, entries.length)
  entries.push(next)
}

function collectRoundEvents(
  events: readonly DurableEvent[],
  prefix: string,
  isLive: boolean,
): { readonly entries: SubagentDetailEntry[]; readonly toolCount: number } {
  const entries: SubagentDetailEntry[] = []
  const toolIndexByCallId = new Map<string, number>()

  for (let i = 0; i < events.length; i += 1) {
    const ev = events[i]
    const d = (ev.data ?? {}) as Record<string, unknown>
    if (ev.type === 'message.part') {
      appendPartEntry(entries, prefix, ev.seq, i, d, isLive)
    } else if (ev.type === 'tool.state') {
      upsertToolEntry(entries, toolIndexByCallId, prefix, ev.seq, i, d)
    } else if (ev.type === 'subagent.message') {
      const text = strField(d, 'text') || strField(d, 'message')
      if (text) entries.push({ key: `${prefix}:msg:${ev.seq}:${i}`, kind: 'message', text })
    } else if (ev.type === 'context.bridge_handoff') {
      entries.push({ key: `${prefix}:win:${ev.seq}:${i}`, kind: 'window', label: bi("New context window", "新建上下文窗口") })
    }
  }
  return { entries, toolCount: toolIndexByCallId.size }
}

function finalizeRoundEntries(
  entries: SubagentDetailEntry[],
  round: ChildSessionViewData,
  prefix: string,
  isLive: boolean,
): void {
  for (let i = 0; i < entries.length; i += 1) {
    const entry = entries[i]
    if (entry.kind === 'reasoning' && (!isLive || i < entries.length - 1)) {
      entries[i] = { ...entry, streaming: false }
    }
  }
  if (!isLive && round.terminalStatus === 'succeeded') {
    for (let i = entries.length - 1; i >= 0; i -= 1) {
      const entry = entries[i]
      if (entry.kind === 'text') {
        entries[i] = { ...entry, kind: 'result' }
        break
      }
      if (entry.kind === 'tool' || entry.kind === 'window') break
    }
  }
  if (round.question?.trim()) {
    entries.push({ key: `${prefix}:q`, kind: 'question', text: round.question.trim() })
  }
  if (round.terminalReason?.trim()) {
    entries.push({ key: `${prefix}:err`, kind: 'error', text: round.terminalReason.trim() })
  }
}

function resolveRoundStatus(round: ChildSessionViewData, isLive: boolean): string {
  if (isLive) return 'running'
  if (round.terminalStatus === 'succeeded') return 'completed'
  return round.terminalStatus ?? (round.finished ? 'failed' : 'running')
}

function buildRoundModel(
  round: ChildSessionViewData,
  roundNumber: number,
  isLive: boolean,
): SubagentRoundModel {
  const prefix = `r${roundNumber}`
  const { entries, toolCount } = collectRoundEvents(round.events, prefix, isLive)
  finalizeRoundEntries(entries, round, prefix, isLive)

  return {
    key: `${prefix}:${round.lastSeq}`,
    roundNumber,
    taskText: round.taskText.trim(),
    entries,
    toolCount,
    status: resolveRoundStatus(round, isLive),
    hasQuestion: Boolean(round.question?.trim()),
    deferredAssistantId: round.deferredAssistantId,
    isLive,
  }
}

const NOTE_KIND_LABELS: Readonly<Record<string, string>> = {
  decision: bi("Decision", "决策"),
  finding: bi("Discovery", "发现"),
  progress: bi("Progress", "进度"),
  task: bi("Task", "任务"),
  warning: bi("Reminder", "提醒"),
  note: bi("Note", "备忘"),
}

function tryParseNoteJson(raw: string): Record<string, unknown> | null {
  if (!raw.startsWith('{') || !raw.endsWith('}')) return null
  try {
    const parsed: unknown = JSON.parse(raw)
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed)
      ? (parsed as Record<string, unknown>)
      : null
  } catch {
    return null
  }
}

function parseChildNote(note: ChildNote, idx: number): SubagentNoteView {
  const raw = note.content.trim()
  const json = tryParseNoteJson(raw)
  const title = (json ? strField(json, 'title') : '') || note.taskKey || ''
  const body =
    (json
      ? strField(json, 'summary') || strField(json, 'text') || strField(json, 'content')
      : '') || raw
  const status = (json ? strField(json, 'status') : '') || note.status
  const nextStep = (json ? strField(json, 'next_step') : '') || undefined
  const kindKey = (note.kind ?? 'note').toLowerCase()

  return {
    key: `note:${note.seq}:${idx}`,
    title: title || NOTE_KIND_LABELS[kindKey] || bi("Work notes", "工作备忘"),
    kindLabel: NOTE_KIND_LABELS[kindKey] ?? kindKey,
    status,
    body,
    nextStep,
  }
}

export function buildSubagentDetailModel(
  view: ChildSessionViewData,
  item: SubagentItem | undefined,
  running: boolean,
): SubagentDetailModel {
  const earlierRounds = view.earlier.map((round, idx) => buildRoundModel(round, idx + 1, false))
  const liveCurrent = running && !view.finished
  const currentRound = buildRoundModel(view, earlierRounds.length + 1, liveCurrent)

  const allRawNotes: ChildNote[] = [...view.earlier.flatMap((round) => round.notes), ...view.notes]
  const notes = allRawNotes.map((note, idx) => parseChildNote(note, idx))

  return {
    modelDisplay: formatSubagentModelDisplay(view.modelLabel, item, view.thinking),
    triggerLabel: formatSubagentTriggerLabel(item),
    earlierRounds,
    currentRound,
    notes,
  }
}
