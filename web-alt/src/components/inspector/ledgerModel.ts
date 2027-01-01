import type { ChildNote, LedgerNote } from '../../protocol/types.ts'

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

export function isClosedLedgerStatus(status: string | undefined): boolean {
  return (
    status === 'done' || status === 'completed' || status === 'superseded' || status === 'revoked'
  )
}

export interface ParsedNoteContent {
  readonly taskId?: string
  readonly standing?: string
  readonly workStyle?: string
  readonly anchors: readonly { path: string; detail?: string }[]
  readonly title?: string
  readonly status?: string
  readonly text: string
  readonly nextStep?: string
  readonly evidence: readonly string[]
}

export function decimalSeq(value: unknown): string | null {
  const raw = typeof value === 'number' && Number.isSafeInteger(value) ? String(value) : value
  if (typeof raw !== 'string' || !/^[1-9][0-9]{0,18}$/.test(raw)) return null
  return BigInt(raw) <= 9223372036854775807n ? raw : null
}

const textField = (value: unknown) =>
  typeof value === 'string' && value.trim() ? value.trim() : undefined

function parseAnchors(value: unknown): ParsedNoteContent['anchors'] {
  if (!Array.isArray(value)) return []
  return value.flatMap((a) =>
    isRecord(a) && typeof a.path === 'string'
      ? [
          {
            path: a.path,
            detail: [a.note, a.text ?? a.match].filter((x) => typeof x === 'string').join('\n'),
          },
        ]
      : [],
  )
}

function parseEvidence(value: unknown): string[] {
  if (!Array.isArray(value)) return []
  return [
    ...new Set(
      value
        .slice(0, 12)
        .map(decimalSeq)
        .filter((seq): seq is string => seq !== null),
    ),
  ]
}

export function parseNoteContent(content: string): ParsedNoteContent {
  try {
    const parsed: unknown = JSON.parse(content)
    if (!isRecord(parsed)) return { text: content, anchors: [], evidence: [] }
    const taskId = textField(parsed.task_id)
    const title = textField(parsed.title)
    const text = textField(parsed.text)
    const nextStep = textField(parsed.next_step)
    const anchors = parseAnchors(parsed.anchors)
    const evidence = parseEvidence(parsed.evidence)
    if (!title && !text && !nextStep && !taskId) return { text: content, anchors, evidence }
    return {
      taskId,
      standing: textField(parsed.standing),
      workStyle: textField(parsed.work_style),
      anchors,
      title,
      status: textField(parsed.status),
      text: text || nextStep || content,
      nextStep: text ? nextStep : undefined,
      evidence,
    }
  } catch {
    return { text: content, anchors: [], evidence: [] }
  }
}

/** UI sort index isn't evidence; follow the stock addressability rules. */
export function collectNoteCitations(
  note: LedgerNote,
  parsed: ParsedNoteContent,
): readonly {
  seq: string
  readable: boolean
}[] {
  const primary = decimalSeq(note.evidence_seq)
  const bridge =
    note.note_id.startsWith('bridge-ledger-') &&
    note.source === 'user_rpc' &&
    parsed.evidence[0] === primary
  const refs = primary && !bridge ? [primary] : parsed.evidence
  const readable = Boolean(primary && note.note_id && !note.evidence_status)
  return [...new Set(refs)].map((seq) => ({ seq, readable }))
}

export interface LedgerTaskGroup {
  readonly id: string
  readonly title: string
  readonly status: string
  readonly latest: LedgerNote
  readonly history: readonly LedgerNote[]
  readonly standing?: string
  readonly workStyle?: string
  readonly decisions: readonly LedgerNote[]
  readonly flagged: readonly LedgerNote[]
}

const statusRank = (status: string) => {
  const order = [
    ['in_progress', 'active'],
    ['blocked'],
    ['unverified_evidence'],
    ['todo'],
    ['done', 'completed'],
    ['superseded'],
    ['revoked'],
  ]
  const rank = order.findIndex((group) => group.includes(status))
  return rank < 0 ? order.length : rank
}
const isDecision = (note: LedgerNote) =>
  note.kind === 'decision' || /^\s*Decision\s*[:\uFF1A]/i.test(parseNoteContent(note.content).text)

/** The source list is server arrival order, as in the original ledger. */
export function groupLedgerNotes(notes: readonly LedgerNote[]): {
  open: LedgerTaskGroup[]
  closed: LedgerTaskGroup[]
  loose: LedgerNote[]
} {
  const groups = new Map<string, { note: LedgerNote; index: number }[]>()
  const loose: LedgerNote[] = []
  notes.forEach((note, index) => {
    const parsed = parseNoteContent(note.content)
    const id = parsed.taskId ?? note.task_key?.trim()
    if (!id) {
      loose.push(note)
      return
    }
    const group = groups.get(id) ?? []
    group.push({ note, index })
    groups.set(id, group)
  })
  const cards = Array.from(groups, ([id, rows]) => {
    const latest = rows[rows.length - 1]
    const history = rows
      .slice(0, -1)
      .reverse()
      .map((row) => row.note)
    const parsed = [latest.note, ...history].map((note) => parseNoteContent(note.content))
    const status = parsed[0].status ?? latest.note.status ?? ''
    const card: LedgerTaskGroup = {
      id,
      title: parsed.find((entry) => entry.title)?.title ?? id,
      status,
      latest: latest.note,
      history,
      standing: parsed.find((entry) => entry.standing)?.standing,
      workStyle: parsed.find((entry) => entry.workStyle)?.workStyle,
      decisions: history.filter(isDecision),
      flagged: history.filter(
        (note) => (note.is_pinned || note.evidence_status) && !isDecision(note),
      ),
    }
    return { card, index: latest.index }
  }).sort((a, b) => statusRank(a.card.status) - statusRank(b.card.status) || b.index - a.index)
  return {
    open: cards.filter(({ card }) => !isClosedLedgerStatus(card.status)).map(({ card }) => card),
    closed: cards.filter(({ card }) => isClosedLedgerStatus(card.status)).map(({ card }) => card),
    loose: loose.reverse(),
  }
}

// Child events provide reader-only notes, not writable server note IDs.
export function groupChildNotes(notes: readonly ChildNote[]) {
  const rows: LedgerNote[] = notes.map((note, index) => ({
    note_id: `child-note-${note.seq}-${index}`,
    session_id: '',
    kind: note.kind ?? 'progress',
    task_key: note.taskKey,
    status: note.status,
    content: note.content,
    is_pinned: false,
    source: 'child_event',
  }))
  return groupLedgerNotes(rows)
}
