import { extractDiffFilesFromEvents } from '../protocol/features/inspector/diffFiles.ts'
import type { DiffFileSummary } from '../protocol/features/inspector/types.ts'
import { createFoldCache, foldEvents } from '../protocol/state/foldEvents.ts'
import type { DurableEvent } from '../protocol/types.ts'

const FILE_TOOLS = new Set(['edit', 'write', 'apply_patch', 'run_code'])

interface RawFileDiffRecord {
  path: string
  operation?: 'create' | 'replace' | 'delete'
  unifiedDiff: string
}

interface RawDiffScan {
  /** Latest raw unified diff per normalized path key (preserving original spelling on lookup). */
  byPath: Map<string, RawFileDiffRecord>
  byLowerPath: Map<string, string>
  dirty: boolean
  cachedModel: SessionDiffModel | null
}

export interface SessionDiffModel {
  readonly files: readonly DiffFileSummary[]
  /** Multi-file git unified diff ready for NSH `<DiffView patch={patch} />`. */
  readonly patch: string
  readonly totalAdd: number
  readonly totalDel: number
  /** Per-file git unified diff keyed by `DiffFileSummary.path`. */
  readonly patchByPath: ReadonlyMap<string, string>
}

const rawDiffCache = createFoldCache<RawDiffScan>()

function normalizeGitPath(rawPath: string): string {
  return rawPath.trim().replace(/\\/g, '/').replace(/^\.\//, '')
}

function normalizeNewlines(text: string): string {
  return text.replace(/\r\n/g, '\n').replace(/\r/g, '\n')
}

function statusFromOperation(
  operation: RawFileDiffRecord['operation'],
  fallbackStatus?: DiffFileSummary['status'],
): DiffFileSummary['status'] {
  if (operation === 'create') return 'added'
  if (operation === 'delete') return 'deleted'
  if (operation === 'replace') return 'modified'
  return fallbackStatus ?? 'modified'
}

function gitModeLine(status: DiffFileSummary['status']): string | null {
  if (status === 'added') return 'new file mode 100644'
  if (status === 'deleted') return 'deleted file mode 100644'
  return null
}

/**
 * Normalizes a single tool's `unified_diff` payload into a complete `diff --git ...` section
 * so NSH `<DiffView patch={patch} />` parses file paths, status, language, and collapsible headers cleanly.
 */
function formatRawUnifiedDiff(
  path: string,
  rawDiff: string,
  status: DiffFileSummary['status'],
): string {
  const cleanPath = normalizeGitPath(path)
  const body = normalizeNewlines(rawDiff).trimEnd()
  if (!body) return ''

  const lines = body.split('\n')
  const hasGitHeader = lines.some((line) => line.startsWith('diff --git '))
  const hasFileHeaders =
    lines.some((line) => line.startsWith('--- ')) && lines.some((line) => line.startsWith('+++ '))
  const hasHunk = lines.some((line) => line.startsWith('@@ '))

  if (!hasHunk && !hasGitHeader) {
    return ''
  }
  if (hasGitHeader) {
    return body
  }

  const modeLine = gitModeLine(status)
  const headerLines = [`diff --git a/${cleanPath} b/${cleanPath}`]
  if (modeLine) headerLines.push(modeLine)

  if (hasFileHeaders) {
    return `${headerLines.join('\n')}\n${body}`
  }

  const oldPath = status === 'added' ? '/dev/null' : `a/${cleanPath}`
  const newPath = status === 'deleted' ? '/dev/null' : `b/${cleanPath}`
  headerLines.push(`--- ${oldPath}`, `+++ ${newPath}`)
  return `${headerLines.join('\n')}\n${body}`
}

/**
 * Fallback synthesizer when only `DiffFileSummary.lines` (and no raw `unified_diff`) is available.
 * Produces a valid single-hunk `diff --git` section compatible with NSH `<DiffView patch={...} />`.
 */
export function synthesizeUnifiedPatch(file: DiffFileSummary): string {
  if (!file.lines.length) return ''
  const cleanPath = normalizeGitPath(file.path)
  const status = file.status ?? 'modified'

  let oldCount = 0
  let newCount = 0
  const hunkLines: string[] = []

  for (const line of file.lines) {
    if (line.kind === 'add') {
      newCount += 1
      hunkLines.push(`+${line.text}`)
    } else if (line.kind === 'del') {
      oldCount += 1
      hunkLines.push(`-${line.text}`)
    } else {
      oldCount += 1
      newCount += 1
      hunkLines.push(` ${line.text}`)
    }
  }

  const firstNumericLine = Number.parseInt(file.lines[0]?.lineNo ?? '1', 10)
  const startLine = Number.isFinite(firstNumericLine) && firstNumericLine > 0 ? firstNumericLine : 1
  const oldStart = status === 'added' || oldCount === 0 ? 0 : startLine
  const newStart = status === 'deleted' || newCount === 0 ? 0 : startLine

  const headerLines = [`diff --git a/${cleanPath} b/${cleanPath}`]
  const modeLine = gitModeLine(status)
  if (modeLine) headerLines.push(modeLine)
  headerLines.push(
    `--- ${status === 'added' ? '/dev/null' : `a/${cleanPath}`}`,
    `+++ ${status === 'deleted' ? '/dev/null' : `b/${cleanPath}`}`,
    `@@ -${oldStart},${oldCount} +${newStart},${newCount} @@`,
  )

  return `${headerLines.join('\n')}\n${hunkLines.join('\n')}`
}

function parseRawChangeRecord(item: unknown): RawFileDiffRecord | null {
  if (!item || typeof item !== 'object') return null
  const rec = item as Record<string, unknown>
  if (typeof rec.unified_diff !== 'string' || !rec.unified_diff.trim()) return null
  const path = typeof rec.path === 'string' ? rec.path : ''
  if (!path) return null
  const op =
    rec.operation === 'create' || rec.operation === 'replace' || rec.operation === 'delete'
      ? rec.operation
      : undefined
  return { path, operation: op, unifiedDiff: rec.unified_diff }
}

function unwrapToolChangeItems(name: string, parsed: unknown): readonly unknown[] {
  const isObj = Boolean(parsed && typeof parsed === 'object' && !Array.isArray(parsed))
  const rawList =
    name === 'run_code' && isObj ? (parsed as Record<string, unknown>).applied_changes : parsed
  return Array.isArray(rawList) ? rawList : [rawList]
}

function extractRawChangesFromToolEvent(data: Record<string, unknown>): RawFileDiffRecord[] {
  const name = typeof data.name === 'string' ? data.name : ''
  const output = typeof data.output === 'string' ? data.output : ''
  if (!FILE_TOOLS.has(name) || !output.includes('"unified_diff"')) return []

  let parsed: unknown
  try {
    parsed = JSON.parse(output)
  } catch {
    return []
  }

  const out: RawFileDiffRecord[] = []
  for (const item of unwrapToolChangeItems(name, parsed)) {
    const record = parseRawChangeRecord(item)
    if (record) out.push(record)
  }
  return out
}

function stepRawDiffScan(scan: RawDiffScan, event: DurableEvent): void {
  const data = (event.data ?? {}) as Record<string, unknown>
  if (event.type === 'file.change' && data.phase === 'applied') {
    scan.dirty = true
    return
  }
  if (event.type === 'tool.state' && data.state === 'completed') {
    const changes = extractRawChangesFromToolEvent(data)
    if (changes.length === 0) return
    for (const change of changes) {
      const lower = change.path.toLowerCase()
      const prevSpelling = scan.byLowerPath.get(lower)
      if (prevSpelling && prevSpelling !== change.path) {
        scan.byPath.delete(prevSpelling)
      }
      scan.byPath.set(change.path, change)
      scan.byLowerPath.set(lower, change.path)
    }
    scan.dirty = true
  }
}

/**
 * Extracts changed file summaries (via `extractDiffFilesFromEvents`) and builds a clean multi-file
 * git unified `patch: string` suitable for NSH `<DiffView patch={patch} />`.
 * Cached incrementally via `foldEvents` for O(1) appends on long sessions.
 */
export function buildSessionDiff(events: readonly DurableEvent[]): SessionDiffModel {
  const scan = foldEvents(
    rawDiffCache,
    4,
    events,
    (): RawDiffScan => ({
      byPath: new Map(),
      byLowerPath: new Map(),
      dirty: true,
      cachedModel: null,
    }),
    stepRawDiffScan,
  )

  if (!scan.dirty && scan.cachedModel) {
    return scan.cachedModel
  }

  const files = extractDiffFilesFromEvents(events)
  const patchByPath = new Map<string, string>()
  const sections: string[] = []
  let totalAdd = 0
  let totalDel = 0

  for (const file of files) {
    totalAdd += file.add
    totalDel += file.del
    const raw =
      scan.byPath.get(file.path) ??
      (() => {
        const spelling = scan.byLowerPath.get(file.path.toLowerCase())
        return spelling ? scan.byPath.get(spelling) : undefined
      })()

    const rawSection = raw
      ? formatRawUnifiedDiff(
          file.path,
          raw.unifiedDiff,
          statusFromOperation(raw.operation, file.status),
        )
      : ''
    const section = rawSection || synthesizeUnifiedPatch(file)

    if (section) {
      patchByPath.set(file.path, section)
      sections.push(section)
    }
  }

  const model: SessionDiffModel = {
    files,
    patch: sections.length ? `${sections.join('\n')}\n` : '',
    totalAdd,
    totalDel,
    patchByPath,
  }
  scan.dirty = false
  scan.cachedModel = model
  return model
}

export interface ParsedDiffLine {
  readonly kind: 'add' | 'del' | 'ctx' | 'hunk'
  readonly oldNo: number | null
  readonly newNo: number | null
  readonly text: string
}

export interface ParsedDiffFile {
  readonly path: string
  readonly added: number
  readonly deleted: number
  readonly lines: readonly ParsedDiffLine[]
  readonly status?: DiffFileSummary['status']
  readonly rev?: string
  readonly hiddenLines?: number
}

const HUNK_RE = /^@@\s+-(\d+)(?:,\d+)?\s+\+(\d+)(?:,\d+)?\s+@@/

export function parseUnifiedPatch(patch: string): readonly ParsedDiffFile[] {
  if (!patch.trim()) return []
  const rawLines = patch.replace(/\r\n/g, '\n').split('\n')
  const files: ParsedDiffFile[] = []

  let currentPath = ''
  let currentLines: ParsedDiffLine[] = []
  let added = 0
  let deleted = 0
  let oldLine = 0
  let newLine = 0

  const flush = (): void => {
    if (!currentPath) return
    files.push({ path: currentPath, added, deleted, lines: currentLines })
    currentPath = ''
    currentLines = []
    added = 0
    deleted = 0
  }

  for (const raw of rawLines) {
    if (raw.startsWith('diff --git ')) {
      flush()
      const parts = raw.slice('diff --git '.length).split(' b/')
      currentPath = (parts[1] ?? parts[0] ?? '').replace(/^a\//, '').trim()
      continue
    }
    if (!currentPath) continue
    if (
      raw.startsWith('index ') ||
      raw.startsWith('new file mode') ||
      raw.startsWith('deleted file mode') ||
      raw.startsWith('--- ') ||
      raw.startsWith('+++ ') ||
      raw === '\\ No newline at end of file'
    ) {
      continue
    }
    const hunk = HUNK_RE.exec(raw)
    if (hunk) {
      oldLine = Number.parseInt(hunk[1], 10)
      newLine = Number.parseInt(hunk[2], 10)
      currentLines.push({ kind: 'hunk', oldNo: null, newNo: null, text: raw })
      continue
    }
    if (raw.startsWith('+')) {
      added += 1
      currentLines.push({ kind: 'add', oldNo: null, newNo: newLine, text: raw.slice(1) })
      newLine += 1
    } else if (raw.startsWith('-')) {
      deleted += 1
      currentLines.push({ kind: 'del', oldNo: oldLine, newNo: null, text: raw.slice(1) })
      oldLine += 1
    } else if (raw.startsWith(' ')) {
      currentLines.push({ kind: 'ctx', oldNo: oldLine, newNo: newLine, text: raw.slice(1) })
      oldLine += 1
      newLine += 1
    }
  }
  flush()
  return files
}

/**
 * Resolves the render list from authoritative `DiffFileSummary[]` first so files with only
 * `file.change` counts (e.g. truncated tool output or `run_code` writes) never vanish into
 * a blank Diff pane, while still using parsed unified hunks whenever available.
 */
export function resolveDiffEntries(
  patch: string,
  files?: readonly DiffFileSummary[],
  patchByPath?: ReadonlyMap<string, string>,
): readonly ParsedDiffFile[] {
  if (!files || files.length === 0) {
    return parseUnifiedPatch(patch)
  }

  let parsedByNormPath: Map<string, ParsedDiffFile> | null = null
  const getParsedFromPatch = (filePath: string): ParsedDiffFile | undefined => {
    if (!parsedByNormPath) {
      parsedByNormPath = new Map()
      for (const parsed of parseUnifiedPatch(patch)) {
        parsedByNormPath.set(normalizeGitPath(parsed.path), parsed)
      }
    }
    return parsedByNormPath.get(normalizeGitPath(filePath))
  }

  return files.map((file): ParsedDiffFile => {
    const filePatch = patchByPath?.get(file.path)
    const parsed = filePatch ? parseUnifiedPatch(filePatch)[0] : getParsedFromPatch(file.path)
    const added = file.add > 0 || file.del > 0 ? file.add : (parsed?.added ?? 0)
    const deleted = file.add > 0 || file.del > 0 ? file.del : (parsed?.deleted ?? 0)
    return {
      path: file.path,
      added,
      deleted,
      lines: parsed?.lines ?? [],
      status: file.status,
      rev: file.rev,
      hiddenLines: file.hiddenLines > 0 && !filePatch ? file.hiddenLines : undefined,
    }
  })
}
