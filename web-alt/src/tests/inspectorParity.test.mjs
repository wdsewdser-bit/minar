import assert from 'node:assert/strict'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'
import {
  collectNoteCitations,
  groupChildNotes,
  groupLedgerNotes,
  parseNoteContent,
} from '../components/inspector/ledgerModel.ts'
import { compareRuns, inspectRun } from '../components/inspector/runDiagnosticsModel.ts'
import {
  teamUsageBuckets,
  teamUsageCost,
  teamUsageText,
} from '../components/inspector/teamUsageModel.ts'

const note = (id, content, extra = {}) => ({
  note_id: id,
  session_id: 's',
  kind: 'progress',
  content: typeof content === 'string' ? content : JSON.stringify(content),
  is_pinned: false,
  source: 'user_rpc',
  ...extra,
})
const ledger = [
  note(
    'a-old',
    {
      task_id: 'a',
      title: 'Active',
      status: 'in_progress',
      text: 'Decision: keep tests',
      standing: 'must test',
      work_style: 'small changes',
    },
    { kind: 'decision' },
  ),
  note('b-old', { task_id: 'b', title: 'Done', status: 'in_progress', text: 'old' }),
  note(
    'a-flag',
    { task_id: 'a', title: 'Active', status: 'in_progress', text: 'unverified info' },
    { evidence_status: 'unknown' },
  ),
  note(
    'a-latest',
    {
      task_id: 'a',
      title: 'Active',
      status: 'in_progress',
      text: 'latest',
      next_step: 'test',
      anchors: [{ path: 'src/a.ts', match: 'x' }],
      evidence: [9, 10],
    },
    { evidence_seq: '9' },
  ),
  note('b-done', { task_id: 'b', title: 'Done', status: 'done', text: 'done' }),
  note('loose', 'remember this', { kind: 'constraint' }),
]

test('ledger groups latest records and history without mixing closed or loose notes', () => {
  const grouped = groupLedgerNotes(ledger)
  assert.deepEqual(
    grouped.open.map((x) => x.id),
    ['a'],
  )
  assert.deepEqual(
    grouped.closed.map((x) => x.id),
    ['b'],
  )
  assert.deepEqual(
    grouped.loose.map((x) => x.note_id),
    ['loose'],
  )
  const active = grouped.open[0]
  assert.equal(active.latest.note_id, 'a-latest')
  assert.deepEqual(
    active.history.map((n) => n.note_id),
    ['a-flag', 'a-old'],
  )
  assert.equal(active.standing, 'must test')
  assert.equal(active.workStyle, 'small changes')
  assert.deepEqual(
    active.decisions.map((n) => n.note_id),
    ['a-old'],
  )
  assert.deepEqual(
    active.flagged.map((n) => n.note_id),
    ['a-flag'],
  )
  assert.equal(parseNoteContent(active.latest.content).anchors[0].path, 'src/a.ts')
})

test('citation chips use server evidence address rather than chronological index', () => {
  const content = JSON.stringify({
    title: 'Evidence',
    task_id: 'task',
    text: 'ok',
    evidence: [9, '10', 9, 'bad', '9223372036854775808'],
  })
  const parsed = parseNoteContent(content)
  assert.deepEqual(collectNoteCitations(note('n', content, { evidence_seq: '9' }), parsed), [
    { seq: '9', readable: true },
  ])
  assert.deepEqual(
    collectNoteCitations(note('bridge-ledger-record', content, { evidence_seq: '9' }), parsed),
    [
      { seq: '9', readable: true },
      { seq: '10', readable: true },
    ],
  )
  assert.deepEqual(
    collectNoteCitations(note('n', content, { evidence_status: 'unknown' }), parsed),
    [
      { seq: '9', readable: false },
      { seq: '10', readable: false },
    ],
  )
  const child = groupChildNotes([{ seq: '700', content, kind: 'progress', taskKey: 'task' }])
    .open[0].latest
  assert.equal(child.evidence_seq, undefined)
  assert.ok(collectNoteCitations(child, parsed).every((c) => !c.readable))
})

const bucket = (cost_usd = null, attempts = []) => ({
  input: 0,
  cache_read: 20,
  cache_write: null,
  output: 4,
  cost_usd,
  attempts,
})
test('team usage orders known tiers then custom and keeper; unknown is not zero', () => {
  const usage = {
    tiers: { custom: bucket(0.35), high: bucket(0), low: bucket(null) },
    keeper: bucket(),
  }
  assert.deepEqual(
    teamUsageBuckets(usage).map((x) => x.id),
    ['low', 'high', 'custom', 'keeper'],
  )
  assert.match(teamUsageText(usage.tiers.low), /未缓存 0/)
  assert.match(teamUsageText(usage.tiers.low), /写入 未报告/)
  assert.equal(teamUsageCost(0), '已报告 $0')
  assert.equal(teamUsageCost(null), '费用未报告')
})

function receipt({
  basis = 'reference-a',
  timing = 'stream',
  ended = true,
  truncated = false,
} = {}) {
  const sample = (key, at_ms, batch, kind) => ({
    key,
    at_ms,
    class: kind,
    batch,
    timing,
    duration_ms: 20,
    input: 5,
    read: 10,
    write: 2,
    output: 3,
    estimated_usd: 0.01,
    basis,
  })
  const totals = Object.fromEntries(
    ['input_uncached', 'cache_read', 'cache_write', 'output', 'reasoning'].map((k) => [
      k,
      { tokens: 20, reported_attempts: 3 },
    ]),
  )
  return {
    run_id: 'r',
    state: 'completed',
    started_at_ms: 100,
    ended_at_ms: ended ? 220 : null,
    coverage: { total: 3, complete: 3, partial: 0, unknown: 0 },
    totals,
    diagnostics: {
      version: 1,
      rows_with_ids: 3,
      balanced_rows: 3,
      truncated,
      marks_truncated: false,
      samples: [
        sample('a', 120, 1, 'read'),
        sample('b', 140, 1, 'execute'),
        sample('c', 160, 2, 'mixed'),
      ],
      marks: [{ kind: 'window', at_ms: 135 }],
    },
  }
}
test('receipt diagnostics use provider response samples and reset tool streak at new window', () => {
  const result = inspectRun(receipt())
  assert.equal(result.balanced, true)
  assert.equal(result.cells.length, 3)
  assert.deepEqual(result.batch, { single: 2, multiple: 1, noTool: 0, unknown: 0, longest: 1 })
  assert.equal(result.metrics.windows, 1)
  assert.ok(Math.abs(result.metrics.usd - 0.03) < 1e-9)
  assert.equal(result.metrics.model, 60)
  assert.equal(inspectRun(receipt({ truncated: true })).metrics.usd, null)
  assert.equal(inspectRun(receipt({ ended: false })).metrics.responses, null)
  const delta = compareRuns(result, inspectRun(receipt({ basis: 'other', timing: 'dispatch' })))
  assert.equal(delta.find((x) => x.key === 'usd').delta, null)
  assert.equal(delta.find((x) => x.key === 'model').delta, null)
  assert.equal(delta.find((x) => x.key === 'responses').delta, 0)
})

test('mock inspector rendering shows active and closed folds, team totals and receipt diagnostics', async () => {
  const { createServer } = await import('vite')
  const { default: solid } = await import('vite-plugin-solid')
  const { renderToString } = await import('solid-js/web')
  const server = await createServer({
    configFile: false,
    root: fileURLToPath(new URL('../../', import.meta.url)),
    plugins: [solid({ ssr: true })],
    server: { middlewareMode: true, hmr: false },
    appType: 'custom',
    logLevel: 'silent',
  })
  try {
    const { LedgerTab } = await server.ssrLoadModule('/src/components/inspector/LedgerTab.tsx')
    const { TeamUsageCard } = await server.ssrLoadModule(
      '/src/components/inspector/TeamUsageCard.tsx',
    )
    const { RunDiagnosticsCard } = await server.ssrLoadModule(
      '/src/components/inspector/RunDiagnosticsCard.tsx',
    )
    const controller = {
      store: {
        activeSessionId: () => 's',
        session: () => ({ ledgerNotes: () => ledger, pinnedItems: () => [], messages: () => [] }),
        connection: () => ({ status: 'connected', unsupportedMethods: {} }),
      },
      getSessionDetails: async () => {
        throw new Error('SSR must not call real API')
      },
    }
    const html = renderToString(() => LedgerTab({ controller }))
    const detail = (id) =>
      html.match(new RegExp(`<details[^>]*data-testid="${id}"[^>]*>`))?.[0] ?? ''
    assert.match(detail('ledger-task-a'), /\bopen(?:=|\s|>)/)
    assert.doesNotMatch(detail('ledger-closed-fold'), /\bopen(?:=|\s|>)/)
    assert.doesNotMatch(detail('ledger-task-b'), /\bopen(?:=|\s|>)/)
    assert.match(html, /ledger-history-a/)
    assert.match(html, /remember this/)
    assert.match(html, /must test/)
    const team = renderToString(() =>
      TeamUsageCard({ usage: { tiers: { high: bucket(0) }, keeper: bucket(null) } }),
    )
    assert.match(team, /team-usage-high/)
    assert.match(team, /team-usage-keeper/)
    assert.match(team, /费用未报告/)
    const diagnostics = renderToString(() =>
      RunDiagnosticsCard({ receipt: receipt(), client: {}, scope: 'device' }),
    )
    assert.match(diagnostics, /run-diagnostics-selected/)
    assert.match(diagnostics, /参考费用 \$0\.03000/)
    assert.match(diagnostics, /设为基准/)
  } finally {
    await server.close()
  }
})
