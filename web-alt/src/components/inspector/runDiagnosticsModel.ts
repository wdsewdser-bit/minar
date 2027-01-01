import { bi } from '../../theme/i18n.ts'
import type { MarkKind, ResponseSample, RunReceipt, SampleClass } from '../../protocol/rpc/wire.ts'

function runElapsedMs(receipt: RunReceipt): number | null {
  const { started_at_ms: start, ended_at_ms: end } = receipt
  return typeof start === 'number' &&
    typeof end === 'number' &&
    Number.isFinite(start) &&
    Number.isFinite(end) &&
    end >= start
    ? end - start
    : null
}

export const CLASSES: Record<SampleClass, string> = {
  read: bi("Read", "读取"),
  edit: bi("Edit", "编辑"),
  execute: bi("Execute", "执行"),
  verify: bi("Verify", "验证"),
  ledger: bi("Ledger", "账本"),
  handoff: bi("Handoff", "交接"),
  other: bi("Other tools", "其他工具"),
  mixed: bi("Mixed", "混合"),
  no_tool: bi("No tools", "无工具"),
  unknown: bi("Unknown type", "类型未知"),
}

export const MARKS: Record<MarkKind, string> = {
  window: bi("New window", "新窗口"),
  advice: bi("Window-change hint", "换窗提示"),
  hint: bi("Large-context hint", "大上下文提示"),
  cooldown: bi("Cooldown rejected", "冷却拒绝"),
}

const known = (n: number | null): n is number =>
  typeof n === 'number' && Number.isFinite(n) && n >= 0

function sum(items: (number | null)[]) {
  return items.length && items.every(known) ? items.reduce((a, b) => a + b, 0) : null
}

const unique = <T>(values: (T | null)[]): T | null =>
  values.length && values.every((v) => v === values[0]) ? (values[0] ?? null) : null

export function inspectRun(receipt: RunReceipt) {
  const d = receipt.diagnostics?.version === 1 ? receipt.diagnostics : undefined
  const samples = d?.samples ?? []
  const marks = [...(d?.marks ?? [])].sort((a, b) => a.at_ms - b.at_ms)
  const timing = unique(samples.map((s) => s.timing))
  const basis = unique(samples.map((s) => s.basis))
  const balanced = Boolean(
    d &&
      !d.truncated &&
      !d.marks_truncated &&
      samples.length &&
      receipt.coverage.total > 0 &&
      d.balanced_rows === receipt.coverage.total &&
      receipt.ended_at_ms != null,
  )
  const byClass = new Map<SampleClass, ResponseSample[]>()
  const batch = { single: 0, multiple: 0, noTool: 0, unknown: 0, longest: 0 }
  let streak = 0
  let cursor = 0
  const cells = samples.map((sample, index) => {
    const from = cursor
    while (cursor < marks.length && (marks[cursor]?.at_ms ?? Infinity) <= sample.at_ms) cursor++
    const before = marks.slice(from, cursor)
    if (before.some((m) => m.kind === 'window')) streak = 0
    const kind = sample.class ?? 'unknown'
    const rows = byClass.get(kind) ?? []
    rows.push(sample)
    byClass.set(kind, rows)
    if (sample.batch === 1) {
      batch.single++
      batch.longest = Math.max(batch.longest, ++streak)
    } else {
      streak = 0
      if (sample.batch === 0) batch.noTool++
      else if (known(sample.batch) && sample.batch > 1) batch.multiple++
      else batch.unknown++
    }
    return { sample, index, kind, before, streak }
  })
  const classes = [...byClass].map(([kind, rows]) => ({
    kind,
    count: rows.length,
    duration: unique(rows.map((r) => r.timing)) ? sum(rows.map((r) => r.duration_ms)) : null,
    cost: sum(rows.map((r) => r.estimated_usd)),
  }))
  const markCount = (kind: MarkKind) =>
    d && !d.marks_truncated && samples.length ? marks.filter((m) => m.kind === kind).length : null
  const measured = (key: 'input_uncached' | 'cache_read' | 'cache_write' | 'output') => {
    const item = receipt.totals[key]
    return receipt.coverage.complete === receipt.coverage.total &&
      item?.reported_attempts === receipt.coverage.total
      ? (item?.tokens ?? null)
      : null
  }
  return {
    cells,
    classes,
    batch,
    marks,
    trailing: marks.slice(cursor),
    balanced,
    basis,
    timing,
    metrics: {
      responses: balanced ? samples.length : null,
      elapsed: runElapsedMs(receipt),
      model: balanced && timing ? sum(samples.map((r) => r.duration_ms)) : null,
      usd: balanced ? sum(samples.map((r) => r.estimated_usd)) : null,
      input: measured('input_uncached'),
      read: measured('cache_read'),
      write: measured('cache_write'),
      output: measured('output'),
      windows: markCount('window'),
      advice: markCount('advice'),
      hints: markCount('hint'),
      cooldown: markCount('cooldown'),
      single: balanced && !batch.unknown ? batch.single : null,
      multiple: balanced && !batch.unknown ? batch.multiple : null,
      longest: balanced && !batch.unknown ? batch.longest : null,
    },
  }
}

export const METRICS = {
  responses: bi("Responses", "响应数"),
  elapsed: bi("Turn duration (ms)", "回合耗时 (ms)"),
  model: bi("Response duration (ms)", "响应耗时 (ms)"),
  usd: bi("Estimated cost ($)", "估算费用 ($)"),
  input: bi("Uncached input", "未缓存输入"),
  read: bi("Cache read", "缓存读取"),
  write: bi("Cache write", "缓存写入"),
  output: bi("Output", "输出"),
  windows: bi("New window", "新窗口"),
  advice: bi("Window-change hint", "换窗提示"),
  hints: bi("Large-context hint", "大上下文提示"),
  cooldown: bi("Cooldown rejected", "冷却拒绝"),
  single: bi("Single tool calls", "单次工具调用"),
  multiple: bi("Batched tool calls", "批量工具调用"),
  longest: bi("Longest single-call streak", "最长连续单次调用"),
}

type Inspection = ReturnType<typeof inspectRun>

export function compareRuns(base: Inspection, current: Inspection) {
  return (Object.keys(METRICS) as (keyof typeof METRICS)[]).map((key) => {
    const a = base.metrics[key],
      b = current.metrics[key]
    const consistent =
      key === 'usd'
        ? Boolean(base.basis && base.basis === current.basis)
        : key === 'model'
          ? Boolean(base.timing && base.timing === current.timing)
          : true
    return { key, a, b, delta: consistent && a != null && b != null ? b - a : null }
  })
}
