import { bi } from '../theme/i18n.ts'
import { createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import {
  type ParsedDiffFile,
  type ParsedDiffLine,
  parseUnifiedPatch,
  resolveDiffEntries,
} from '../kernel/diffPatch.ts'
import type { DiffFileSummary } from '../protocol/features/inspector/types.ts'
import { Icon } from './Icon.tsx'

export type { ParsedDiffFile, ParsedDiffLine }
export { parseUnifiedPatch, resolveDiffEntries }
export type DiffLayoutMode = 'unified' | 'split'

interface SplitRow {
  readonly left: ParsedDiffLine | null
  readonly right: ParsedDiffLine | null
  readonly isHunk?: boolean
  readonly hunkText?: string
}

function buildSplitRows(lines: readonly ParsedDiffLine[]): readonly SplitRow[] {
  const rows: SplitRow[] = []
  let i = 0
  while (i < lines.length) {
    const line = lines[i]
    if (line.kind === 'hunk') {
      rows.push({ left: null, right: null, isHunk: true, hunkText: line.text })
      i += 1
      continue
    }
    if (line.kind === 'ctx') {
      rows.push({ left: line, right: line })
      i += 1
      continue
    }
    const dels: ParsedDiffLine[] = []
    const adds: ParsedDiffLine[] = []
    while (i < lines.length && lines[i].kind === 'del') {
      dels.push(lines[i])
      i += 1
    }
    while (i < lines.length && lines[i].kind === 'add') {
      adds.push(lines[i])
      i += 1
    }
    const maxLen = Math.max(dels.length, adds.length)
    for (let j = 0; j < maxLen; j++) {
      rows.push({ left: dels[j] ?? null, right: adds[j] ?? null })
    }
  }
  return rows
}

function UnifiedLines(props: { readonly lines: readonly ParsedDiffLine[] }): JSX.Element {
  return (
    <div class="overflow-x-auto font-mono text-[12px] leading-[19px]">
      <table class="w-full border-collapse">
        <tbody>
          <For each={props.lines}>
            {(line) => (
              <Show
                when={line.kind !== 'hunk'}
                fallback={
                  <tr class="bg-hover-paper text-muted">
                    <td colspan="3" class="px-3 py-0.5 text-[11px] select-none">
                      {line.text}
                    </td>
                  </tr>
                }
              >
                <tr
                  class={
                    line.kind === 'add'
                      ? 'bg-diff-add-bg'
                      : line.kind === 'del'
                        ? 'bg-diff-del-bg'
                        : 'bg-transparent'
                  }
                >
                  <td class="w-9 px-1.5 text-right text-[11px] text-muted tabular-nums select-none">
                    {line.oldNo ?? ''}
                  </td>
                  <td class="w-9 px-1.5 text-right text-[11px] text-muted tabular-nums select-none">
                    {line.newNo ?? ''}
                  </td>
                  <td class="whitespace-pre-wrap break-all pr-3 pl-1 text-ink">
                    <span
                      class={`mr-1 inline-block w-2.5 select-none ${
                        line.kind === 'add'
                          ? 'text-diff-add'
                          : line.kind === 'del'
                            ? 'text-diff-del'
                            : 'text-muted'
                      }`}
                    >
                      {line.kind === 'add' ? '+' : line.kind === 'del' ? '-' : ' '}
                    </span>
                    {line.text}
                  </td>
                </tr>
              </Show>
            )}
          </For>
        </tbody>
      </table>
    </div>
  )
}

function SplitLines(props: { readonly lines: readonly ParsedDiffLine[] }): JSX.Element {
  const rows = createMemo(() => buildSplitRows(props.lines))
  return (
    <div class="overflow-x-auto font-mono text-[12px] leading-[19px]">
      <table class="w-full table-fixed border-collapse">
        <tbody>
          <For each={rows()}>
            {(row) => (
              <Show
                when={!row.isHunk}
                fallback={
                  <tr class="bg-hover-paper text-muted">
                    <td colspan="4" class="px-3 py-0.5 text-[11px] select-none">
                      {row.hunkText}
                    </td>
                  </tr>
                }
              >
                <tr>
                  <td
                    class={`w-8 px-1 text-right text-[11px] text-muted tabular-nums select-none ${
                      row.left?.kind === 'del' ? 'bg-diff-del-bg text-diff-del' : 'bg-transparent'
                    }`}
                  >
                    {row.left?.oldNo ?? ''}
                  </td>
                  <td
                    class={`w-1/2 border-r border-line px-1.5 whitespace-pre-wrap break-all text-ink ${
                      row.left?.kind === 'del'
                        ? 'bg-diff-del-bg'
                        : row.left
                          ? 'bg-transparent'
                          : 'bg-hover-paper'
                    }`}
                  >
                    {row.left?.text ?? ''}
                  </td>
                  <td
                    class={`w-8 px-1 text-right text-[11px] text-muted tabular-nums select-none ${
                      row.right?.kind === 'add' ? 'bg-diff-add-bg text-diff-add' : 'bg-transparent'
                    }`}
                  >
                    {row.right?.newNo ?? ''}
                  </td>
                  <td
                    class={`w-1/2 px-1.5 whitespace-pre-wrap break-all text-ink ${
                      row.right?.kind === 'add'
                        ? 'bg-diff-add-bg'
                        : row.right
                          ? 'bg-transparent'
                          : 'bg-hover-paper'
                    }`}
                  >
                    {row.right?.text ?? ''}
                  </td>
                </tr>
              </Show>
            )}
          </For>
        </tbody>
      </table>
    </div>
  )
}

export interface DiffViewerProps {
  readonly patch: string
  readonly files?: readonly DiffFileSummary[]
  readonly patchByPath?: ReadonlyMap<string, string>
  readonly layout: DiffLayoutMode
}

function statusBadgeLabel(status: DiffFileSummary['status']): string | null {
  if (status === 'added') return bi('Added', '新增')
  if (status === 'deleted') return bi('Deleted', '删除')
  return null
}

export function DiffViewer(props: DiffViewerProps): JSX.Element {
  const files = createMemo(() => resolveDiffEntries(props.patch, props.files, props.patchByPath))
  const [collapsed, setCollapsed] = createSignal<Record<string, boolean>>({})

  const toggleFile = (filePath: string): void => {
    setCollapsed((prev) => ({ ...prev, [filePath]: !prev[filePath] }))
  }

  return (
    <div data-testid="diff-viewer" class="h-full overflow-y-auto">
      <For each={files()}>
        {(file) => {
          const isCollapsed = (): boolean => Boolean(collapsed()[file.path])
          const badge = (): string | null => statusBadgeLabel(file.status)
          return (
            <div data-testid="diff-file-card" class="border-b border-line">
              <button
                type="button"
                aria-expanded={!isCollapsed()}
                onClick={() => toggleFile(file.path)}
                class="flex h-7 w-full cursor-pointer items-center justify-between gap-2 border-b border-line bg-hover-paper px-3 text-left transition-colors hover:bg-press-paper"
              >
                <span class="flex min-w-0 flex-1 items-center gap-1.5">
                  <Icon name={isCollapsed() ? 'chevron' : 'down'} size={12} class="text-muted" />
                  <span class="truncate font-mono text-[11px] font-medium text-title">
                    {file.path}
                  </span>
                  <Show when={badge()}>
                    {(label) => (
                      <span class="shrink-0 rounded-[4px] border border-line bg-paper px-1 text-[10px] text-muted">
                        {label()}
                      </span>
                    )}
                  </Show>
                  <Show when={file.rev}>
                    {(rev) => (
                      <span class="shrink-0 font-mono text-[10px] text-muted">{rev()}</span>
                    )}
                  </Show>
                </span>
                <span class="flex shrink-0 items-center gap-1.5 font-mono text-[11px] font-medium tabular-nums">
                  <Show when={file.added > 0}>
                    <span class="text-diff-add">{`+${file.added}`}</span>
                  </Show>
                  <Show when={file.deleted > 0}>
                    <span class="text-diff-del">{`−${file.deleted}`}</span>
                  </Show>
                </span>
              </button>
              <Show when={!isCollapsed()}>
                <Show
                  when={file.lines.length > 0}
                  fallback={
                    <div
                      data-testid="diff-file-summary-only"
                      class="bg-transparent px-3 py-2.5 text-[12px] text-muted"
                    >
                      {bi(`File changes recorded (+${file.added} / −${file.deleted} lines); line details were not retained in this session`, `已记录文件变更（+${file.added} / −${file.deleted} 行），当前会话事件未保留逐行明细`)}
                    </div>
                  }
                >
                  <Show
                    when={props.layout === 'split'}
                    fallback={<UnifiedLines lines={file.lines} />}
                  >
                    <SplitLines lines={file.lines} />
                  </Show>
                  <Show when={(file.hiddenLines ?? 0) > 0}>
                    <div class="border-t border-line bg-hover-paper px-3 py-1 text-[11px] text-muted">
                      {bi(`${file.hiddenLines} remaining changed lines collapsed`, `其余 ${file.hiddenLines} 行变更已折叠`)}
                    </div>
                  </Show>
                </Show>
              </Show>
            </div>
          )
        }}
      </For>
    </div>
  )
}
