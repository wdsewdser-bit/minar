import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'
import { buildSubagentDetailModel } from '../components/inspector/subagentDetailModel.ts'
import {
  ensureAuthenticated,
  interruptTurnWeb,
  isLoopbackOrigin,
  pairWithCode,
  resolveRpcWsUrl,
} from '../kernel/auth.ts'
import { buildSessionDiff, resolveDiffEntries } from '../kernel/diffPatch.ts'
import { createMinarStore } from '../kernel/store.ts'
import { deriveStatuslineSnapshot, latestContextEpoch } from '../kernel/telemetry.ts'
import { buildTimelineRows, sliceLiveTail } from '../kernel/timelineModel.ts'
import { buildChildSessionView } from '../protocol/features/subagents/childView.ts'
import { PALETTE_TOKENS } from '../theme/tokens.ts'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const APP_CSS = fs.readFileSync(path.resolve(__dirname, '../styles/app.css'), 'utf8')

test('auth helpers resolve WS URLs and loopback auto-login cleanly', async () => {
  assert.equal(resolveRpcWsUrl('http://127.0.0.1:8787'), 'ws://127.0.0.1:8787/rpc')
  assert.equal(resolveRpcWsUrl('https://minar.example.com'), 'wss://minar.example.com/rpc')
  assert.equal(isLoopbackOrigin('http://127.0.0.1:8787'), true)
  assert.equal(isLoopbackOrigin('http://localhost:8787'), true)
  assert.equal(isLoopbackOrigin('http://192.168.1.20:8787'), false)

  let sessionCalls = 0
  let localCalls = 0
  const mockFetch = async (input) => {
    const url = String(input)
    if (url.endsWith('/auth/session')) {
      sessionCalls += 1
      if (sessionCalls === 1) return new Response('unauthorized', { status: 401 })
      return new Response(
        JSON.stringify({
          csrf_token: 'csrf-1',
          device_id: 'dev-1',
          scopes: ['read', 'send', 'manage'],
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      )
    }
    if (url.endsWith('/auth/local/browser')) {
      localCalls += 1
      return new Response('{}', { status: 200, headers: { 'Content-Type': 'application/json' } })
    }
    throw new Error(`Unexpected URL: ${url}`)
  }

  const auth = await ensureAuthenticated('http://127.0.0.1:8787', mockFetch)
  assert.equal(localCalls, 1)
  assert.equal(auth.mode, 'web')
  assert.equal(auth.csrfToken, 'csrf-1')
})

test('pairWithCode and interruptTurnWeb forward CSRF header and same-origin credentials', async () => {
  const seen = []
  const mockFetch = async (input, init) => {
    const url = String(input)
    seen.push({ url, credentials: init?.credentials, headers: init?.headers })
    if (url.endsWith('/auth/pair/consume')) {
      return new Response(JSON.stringify({ device_id: 'd2', scopes: ['read', 'send'] }), {
        status: 200,
      })
    }
    if (url.endsWith('/auth/session')) {
      return new Response(
        JSON.stringify({ csrf_token: 'csrf-pair', device_id: 'd2', scopes: ['read', 'send'] }),
        { status: 200 },
      )
    }
    if (url.endsWith('/api/turn/interrupt')) {
      return new Response(JSON.stringify({ status: 'requested' }), { status: 200 })
    }
    return new Response('not found', { status: 404 })
  }

  const auth = await pairWithCode('http://127.0.0.1:8787', 'ABCD-1234', 'web', mockFetch)
  assert.equal(auth.mode, 'web')
  const stopRes = await interruptTurnWeb(auth, 'http://127.0.0.1:8787', 's1', 'r1', mockFetch)
  assert.equal(stopRes.status, 'requested')
  const interruptCall = seen.find((c) => c.url.endsWith('/api/turn/interrupt'))
  assert.ok(interruptCall)
  assert.equal(interruptCall.credentials, 'same-origin')
  assert.equal(interruptCall.headers['X-Harness-CSRF'], 'csrf-pair')
})

test('SolidJS store handles stream.snapshot on fast path without mutating unrelated session state', () => {
  const store = createMinarStore()
  store.dispatch({
    type: 'session.directory_synced',
    items: [
      {
        session_id: 's1',
        title: 'Test Session',
        workspace_id: 'w1',
        workspace_path: 'C:/Dev/demo',
        archived: false,
        pending_count: 0,
        last_seq: '1',
        policy_id: 'default',
        baseline_tier: 'high',
        active_tier: 'high',
        ultra: false,
      },
    ],
    workspaces: [
      { workspace_id: 'w1', path_display: 'C:/Dev/demo', exists: true, session_count: 1 },
    ],
  })
  store.dispatch({ type: 'session.select', sessionId: 's1' })

  const liveAccessor = store.liveBlock('s1', 'm-live')
  assert.equal(liveAccessor(), undefined)

  store.dispatch({
    type: 'stream.snapshot',
    block: {
      session_id: 's1',
      message_id: 'm-live',
      rev: 1,
      role: 'assistant',
      text: 'Hello world',
      reasoning: 'Checking...',
      updated_at_ms: Date.now(),
    },
  })

  const block = liveAccessor()
  assert.ok(block)
  assert.equal(block.text, 'Hello world')

  const tail = sliceLiveTail(block, { text: 6, reasoning: 0 })
  assert.equal(tail?.text, 'world')

  const raw = store.getRawSession('s1')
  const rows = buildTimelineRows({
    sessionId: 's1',
    events: raw.events,
    messages: raw.messages,
    activeRunId: 'run-1',
    liveBlockIds: ['m-live'],
  })
  assert.equal(
    rows.rows.some((r) => r.kind === 'live' && r.messageId === 'm-live'),
    true,
  )

  const emptyDiff = buildSessionDiff(raw.events)
  assert.equal(emptyDiff.files.length, 0)
})

test('app.css CSS custom properties stay strictly synchronized with tokens.ts across all 4 themes', () => {
  const checkedKeys = [
    ['frame', '--ui-frame'],
    ['paper', '--ui-paper'],
    ['raised', '--ui-raised'],
    ['userBubble', '--ui-user-bubble'],
    ['title', '--ui-title'],
    ['ink', '--ui-ink'],
    ['muted', '--ui-muted'],
    ['line', '--ui-line'],
    ['edge', '--ui-edge'],
    ['accent', '--ui-accent'],
    ['solid', '--ui-solid'],
    ['onSolid', '--ui-on-solid'],
    ['bad', '--ui-bad'],
    ['attn', '--ui-attn'],
    ['attnBg', '--ui-attn-bg'],
    ['diffAdd', '--ui-diff-add'],
    ['diffDel', '--ui-diff-del'],
    ['hudModel', '--ui-hud-model'],
    ['hudContext', '--ui-hud-context'],
    ['hudCache', '--ui-hud-cache'],
    ['hudCacheBg', '--ui-hud-cache-bg'],
    ['hudQuota', '--ui-hud-quota'],
  ]

  for (const palette of ['claude', 'chatgpt']) {
    for (const appearance of ['light', 'dark']) {
      const selector = `:root[data-palette="${palette}"][data-appearance="${appearance}"]`
      const start = APP_CSS.indexOf(selector)
      assert.ok(start >= 0, `Missing selector ${selector} in src/styles/app.css`)
      const blockEnd = APP_CSS.indexOf('}', start)
      const block = APP_CSS.slice(start, blockEnd)
      const expected = PALETTE_TOKENS[palette][appearance]
      for (const [tokenKey, cssVar] of checkedKeys) {
        const expectedHex = expected[tokenKey].toLowerCase()
        const re = new RegExp(`${cssVar}:\\s*(#[0-9a-f]{6,8})`, 'i')
        const match = block.match(re)
        assert.ok(match, `Missing ${cssVar} in ${selector}`)
        assert.equal(
          match[1].toLowerCase(),
          expectedHex,
          `${selector} ${cssVar} drifted: css=${match[1]} tokens.ts=${expectedHex}`,
        )
      }
    }
  }
})

test('deriveStatuslineSnapshot projects real backend telemetry without fabricating absent metrics', () => {
  const now = 1_700_000_000_000
  const snap = deriveStatuslineSnapshot({
    meta: {
      session_id: 's1',
      title: 'Telemetry Test',
      workspaceId: 'w1',
      workspacePath: 'C:/Dev/demo',
      archived: false,
      activeRunId: null,
      pendingCount: 0,
      historyBeforeSeq: undefined,
      lastUserAtMs: now - 10_000,
      lastEventGseq: '10',
      lastActivityAtMs: now - 5_000,
      origin: undefined,
      policyId: 'default',
      baselineTier: 'high',
      activeTier: 'high',
      model: 'claude-opus-4-6',
      thinking: 'high',
      explicitModel: null,
      autoTierSelection: undefined,
      ultra: false,
      subagentCount: 2,
      contextUsage: {
        context_tokens: 180_000,
        context_window: 256_000,
        used_percent: 70.3,
        source: 'reported_canonical',
        provider_id: 'claude-bridge',
        model_id: 'claude-opus-4-6',
        observed_at_ms: now - 2000,
      },
      checkpointCount: 0,
      latestCheckpointHash: undefined,
      ledgerCount: 0,
      pinnedCount: 0,
      hasSessionConstraint: false,
    },
    liveContextUsage: undefined,
    usageSnapshot: {
      context_usage: { epoch_no: 26, observed_at_ms: now - 5000 },
      cache_status: 'warm',
      cache_expires_at_ms: now + 185_000,
      session_usage: {
        input_tokens: 12_400,
        uncached_input_tokens: 2_400,
        output_tokens: 1_850,
        cache_read_tokens: 10_000,
        cache_hit_rate: 0.806,
      },
      current_provider: {
        provider_id: 'claude-bridge',
        provider_class: 'subscription',
        quota_bucket_ids: ['bucket-claude'],
        cache_only: false,
        selection_status: 'ready',
      },
    },
    cacheTtl: { remainingMs: null, observedAtMs: null },
    quotaBuckets: [
      {
        quota_bucket_id: 'bucket-claude',
        provider_id: 'claude-bridge',
        label: 'Claude',
        windows: [],
        five_hour: { used_percent: 82, reset_at_ms: now + 90 * 60_000, observed_at_ms: now },
        weekly: { used_percent: 34, reset_at_ms: now + 50 * 3600_000, observed_at_ms: now },
      },
    ],
    features: { handoff_soft_remind_percent: 65, handoff_force_percent: 85 },
    tiers: [],
    globalContextWindow: 256_000,
    systemHealth: null,
    isClaudeProvider: true,
    nowMs: now,
  })

  assert.equal(snap.context.windowNumber, 26)
  assert.equal(snap.context.percent, 70)
  assert.equal(snap.context.tone, 'attn')
  assert.equal(snap.context.compactReadout, '180k / 256k')
  assert.equal(snap.context.sourceLabel, '接口实测')
  assert.equal(snap.cache.status, 'warm')
  assert.equal(snap.cache.statusLabel, '缓存就绪')
  assert.equal(snap.cache.hitRatePercent, 81)
  assert.equal(snap.cache.remainingLabel, '03:05')
  assert.equal(snap.tokens?.compactLabel, '↑12.4k ↓1.9k')
  assert.equal(snap.tokens?.compactLabel.includes('·'), false)
  assert.equal(snap.tokens?.compactLabel.includes('('), false)
  assert.equal(snap.quotas.length, 2)
  assert.equal(snap.quotas[0].shortLabel, '5h')
  assert.equal(snap.quotas[0].usedPercent, 82)
  assert.equal(snap.quotas[0].tone, 'attn')
  assert.equal(snap.quotas[0].resetLabel, '1h30m')
  assert.equal(snap.quotas[1].shortLabel, '周')
  assert.equal(snap.quotas[1].resetLabel, '2d2h')
  assert.equal(snap.subagentCount, 2)

  // Empty backend state must not fabricate tokens or quota rows
  const emptySnap = deriveStatuslineSnapshot({
    meta: null,
    liveContextUsage: undefined,
    usageSnapshot: null,
    cacheTtl: { remainingMs: null, observedAtMs: null },
    quotaBuckets: [],
    features: {},
    tiers: [],
    globalContextWindow: 256_000,
    systemHealth: null,
    isClaudeProvider: false,
    nowMs: now,
  })
  assert.equal(emptySnap.tokens, null)
  assert.equal(emptySnap.quotas.length, 0)
  assert.equal(emptySnap.cache.visible, false)
  assert.equal(emptySnap.context.windowNumber, null)
})
test('bounded context history uses the absolute epoch, not the visible count', () => {
  assert.equal(latestContextEpoch([{type:'context.activated',data:{epoch_id:'epoch-26',reason:'skeletal_handoff'}}]),26)
  assert.equal(latestContextEpoch([{type:'session.created',data:{}}]),1)
  assert.equal(latestContextEpoch([{type:'context.activated',data:{epoch_id:'unknown'}}]),null)
  assert.equal(latestContextEpoch([{type:'context.activated',data:{epoch_id:'epoch-26'}},{type:'context.activated',data:{epoch_id:'epoch-27'}}]),27)
})

test('HUD never reports a completed or archived session running from stale usage receipts', () => {
  const now = 1700000000000
  const input = {
    meta: { session_id: 's1', archived: false, activeRunId: null, subagentCount: 0 },
    liveContextUsage: undefined,
    usageSnapshot: {
      turn_running: true,
      cache_status: 'active_turn',
      cache_expires_at_ms: now + 60000,
      cache_keepalive: { turn_running: true, reason: 'turn_running', cache_status: 'active_turn' },
    },
    cacheTtl: { remainingMs: null, observedAtMs: null },
    quotaBuckets: [], features: {}, tiers: [], globalContextWindow: 128000,
    systemHealth: null, isClaudeProvider: false, nowMs: now,
  }
  for (const meta of [input.meta, { ...input.meta, archived: true, activeRunId: 'stale' }]) {
    const snap = deriveStatuslineSnapshot({ ...input, meta })
    assert.equal(snap.running, false)
    assert.equal(snap.cache.status, 'warm')
  }
  const running = deriveStatuslineSnapshot({ ...input, meta: { ...input.meta, activeRunId: 'live' }, usageSnapshot: null })
  assert.equal(running.running, true)
  assert.equal(running.cache.status, 'active')
  // A missing preferred quota isn't permission to show an unrelated account.
  const otherBucket = { quota_bucket_id: 'other', provider_id: 'other', five_hour: { used_percent: 99 }, windows: [] }
  const mismatched = deriveStatuslineSnapshot({ ...input, quotaBuckets: [otherBucket], usageSnapshot: {
    current_provider: { provider_id: 'selected', quota_bucket_ids: ['selected-bucket'] },
  } })
  assert.equal(mismatched.quotas.length, 0)
})

test('buildTimelineRows emits stable message-anchored thinking fold keys across live and settled phases', () => {
  const events = [
    {
      seq: '1',
      event_id: 'ev-1',
      stream_id: 's1',
      type: 'input.enqueued',
      at_ms: 1000,
      data: { input_id: 'in1', message_id: 'u1', text: 'Explain 1+1' },
    },
    {
      seq: '2',
      event_id: 'ev-2',
      stream_id: 's1',
      run_id: 'r1',
      type: 'run.started',
      at_ms: 1050,
      data: { input_ids: ['in1'], model: 'mock-model' },
    },
    {
      seq: '3',
      event_id: 'ev-3',
      stream_id: 's1',
      run_id: 'r1',
      type: 'message.part',
      at_ms: 1100,
      data: {
        message_id: 'a1',
        kind: 'reasoning',
        text: '**Plan**\nCompute 1+1.',
      },
    },
    {
      seq: '4',
      event_id: 'ev-4',
      stream_id: 's1',
      run_id: 'r1',
      type: 'message.part',
      at_ms: 1200,
      data: { message_id: 'a1', kind: 'text', text: '1+1 = 2.' },
    },
  ]
  const snap = buildTimelineRows({
    sessionId: 's1',
    events,
    messages: [{ message_id: 'u1', role: 'user', text: 'Explain 1+1', status: 'done', seq: '1' }],
    activeRunId: null,
  })
  const turn = snap.rows.find((r) => r.kind === 'turn')
  assert.ok(turn && turn.kind === 'turn')
  const reasoning = turn.segments.find((s) => s.kind === 'reasoning')
  assert.ok(reasoning && reasoning.kind === 'reasoning')
  assert.equal(reasoning.foldKey, 'thinking:a1')
})

test('buildSubagentDetailModel preserves model display, earlier rounds, tools, result anchor, and ledger notes', () => {
  const childEvents = [
    {
      seq: '1',
      event_id: 'c1',
      stream_id: 'child-1',
      type: 'session.created',
      at_ms: 1000,
      data: { tier: 'med', model: 'workbuddy-ai/deepseek-v4.1-flash' },
    },
    {
      seq: '2',
      event_id: 'c2',
      stream_id: 'child-1',
      type: 'message.finalized',
      at_ms: 1010,
      data: {
        message_id: 'cu1',
        role: 'user',
        text: '用一句简体中文回答：1+1 等于几？\n\n自动换窗前请用 ledger_append 保存关键发现与下一步。',
      },
    },
    {
      seq: '3',
      event_id: 'c3',
      stream_id: 'child-1',
      type: 'message.part',
      at_ms: 1020,
      data: {
        message_id: 'ca1',
        kind: 'reasoning',
        text: '**Step 1**\nThe user asks what 1+1 is.',
      },
    },
    {
      seq: '4',
      event_id: 'c4',
      stream_id: 'child-1',
      type: 'tool.state',
      at_ms: 1030,
      data: {
        call_id: 'tc1',
        name: 'read',
        state: 'completed',
        rationale: 'Read formula notes',
        arguments: { path: 'notes.md' },
        output: '1+1 = 2',
        duration_ms: 42,
      },
    },
    {
      seq: '5',
      event_id: 'c5',
      stream_id: 'child-1',
      type: 'note.recorded',
      at_ms: 1040,
      data: {
        task_key: 'verify-sum',
        kind: 'finding',
        status: 'completed',
        content: JSON.stringify({
          title: '核验算式',
          summary: '已确认 1+1 = 2',
          next_step: '直接提交结论',
        }),
      },
    },
    {
      seq: '6',
      event_id: 'c6',
      stream_id: 'child-1',
      type: 'message.part',
      at_ms: 1050,
      data: { message_id: 'ca1', kind: 'text', text: '1+1 等于 2。' },
    },
    {
      seq: '7',
      event_id: 'c7',
      stream_id: 'child-1',
      type: 'run.finished',
      at_ms: 1060,
      data: { status: 'succeeded' },
    },
  ]

  const view = buildChildSessionView(childEvents)
  const model = buildSubagentDetailModel(
    view,
    {
      child_id: 'child-1',
      name: 'math-helper',
      state: 'completed',
      tier: 'med',
      model: 'workbuddy-ai/deepseek-v4.1-flash',
      duration_ms: 1300,
      readonly: true,
    },
    false,
  )

  assert.equal(model.modelDisplay, 'med / workbuddy-ai/deepseek-v4.1-flash')
  assert.equal(model.modelDisplay.includes('·'), false)
  assert.equal(model.currentRound.toolCount, 1)
  assert.ok(model.currentRound.entries.some((e) => e.kind === 'reasoning' && !e.streaming))
  const toolEntry = model.currentRound.entries.find((e) => e.kind === 'tool')
  assert.ok(toolEntry && toolEntry.kind === 'tool')
  assert.ok(toolEntry.argsPreview.includes('notes.md'))
  assert.equal(toolEntry.outputPreview, '1+1 = 2')
  const resultEntry = model.currentRound.entries.find((e) => e.kind === 'result')
  assert.ok(resultEntry && resultEntry.kind === 'result')
  assert.equal(resultEntry.text, '1+1 等于 2。')
  assert.equal(model.notes.length, 1)
  assert.equal(model.notes[0].title, '核验算式')
  assert.equal(model.notes[0].body, '已确认 1+1 = 2')
  assert.equal(model.notes[0].nextStep, '直接提交结论')
})

test('resolveDiffEntries preserves file.change-only records without unified_diff so Diff pane is never blank', () => {
  const events = [
    {
      seq: '1',
      event_id: 'fc1',
      stream_id: 's1',
      type: 'file.change',
      at_ms: 1000,
      data: {
        phase: 'applied',
        change_id: 'ch-1',
        path: 'src/alpha.ts',
        before_blake3: '',
        after_blake3: 'abcdef1234567890',
        lines_added: 10,
        lines_removed: 0,
      },
    },
    {
      seq: '2',
      event_id: 'fc2',
      stream_id: 's1',
      type: 'file.change',
      at_ms: 1010,
      data: {
        phase: 'applied',
        change_id: 'ch-2',
        path: 'src/beta.ts',
        before_blake3: '11112222',
        after_blake3: '3333444455556666',
        lines_added: 7,
        lines_removed: 0,
      },
    },
    {
      seq: '3',
      event_id: 'fc3',
      stream_id: 's1',
      type: 'file.change',
      at_ms: 1020,
      data: {
        phase: 'applied',
        change_id: 'ch-3',
        path: 'src/gamma.ts',
        before_blake3: '',
        after_blake3: '9999888877776666',
        lines_added: 5,
        lines_removed: 0,
      },
    },
  ]

  const model = buildSessionDiff(events)
  assert.equal(model.files.length, 3)
  assert.equal(model.totalAdd, 22)
  assert.equal(model.totalDel, 0)
  assert.equal(model.patch, '')

  const entries = resolveDiffEntries(model.patch, model.files, model.patchByPath)
  assert.equal(entries.length, 3)
  assert.equal(entries[0].path, 'src/alpha.ts')
  assert.equal(entries[0].status, 'added')
  assert.equal(entries[0].added, 10)
  assert.equal(entries[0].lines.length, 0)
  assert.equal(entries[1].path, 'src/beta.ts')
  assert.equal(entries[1].status, 'modified')
  assert.equal(entries[1].added, 7)
  assert.equal(entries[2].path, 'src/gamma.ts')
  assert.equal(entries[2].added, 5)
})

test('opening a long session keeps its sidebar row in place before the next directory refresh', () => {
  const store = createMinarStore()
  store.dispatch({
    type: 'session.directory_synced',
    items: [
      { session_id: 'newer', last_user_at_ms: 4000, last_active_at_ms: 4000, last_event_gseq: '4' },
      { session_id: 'long', last_user_at_ms: 1000, last_active_at_ms: 9000, last_event_gseq: '9' },
    ],
  })
  const evt = (n, type, data) => ({
    event_id: 'e' + n, stream_id: 'long', seq: String(n), gseq: String(n),
    type, event_version: 1, at_ms: n * 1000, data,
  })
  assert.deepEqual(store.orderedSessionIds(), ['newer', 'long'])
  store.dispatch({ type: 'session.select', sessionId: 'long' })
  store.dispatch({
    type: 'baseline.commit', logEpoch: 'epoch',
    baseline: {
      subscriptionKey: 'long', cutGseq: '9', sessionIds: ['long'], historyBeforeSeq: '7', liveBlocks: [],
      timeline: [evt(9, 'message.finalized', { message_id: 'm', role: 'assistant', text: 'late progress' })],
    },
  })
  assert.equal(store.activeSessionId(), 'long')
  assert.deepEqual(store.orderedSessionIds(), ['newer', 'long'])
  assert.equal(store.session('long').meta().lastUserAtMs, 1000)
  store.dispatch({ type: 'event.received', event: evt(10, 'input.enqueued', { message_id: 'next', role: 'user', text: 'continue' }) })
  assert.deepEqual(store.orderedSessionIds(), ['long', 'newer'])
})
