import assert from 'node:assert/strict'
import { test } from 'node:test'
import { formatSubagentModelDisplay } from '../components/inspector/subagentDetailModel.ts'
import { lifetimeCost, lifetimeNumber } from '../kernel/lifetimeUsage.ts'

test('lifetime numbers preserve absent and partial reports', () => {
  assert.equal(lifetimeNumber({ tokens: null, reported_attempts: 0 }, 3), '未报告')
  assert.equal(lifetimeNumber({ tokens: 0, reported_attempts: 3 }, 3), '0')
  assert.equal(lifetimeNumber({ tokens: 1, reported_attempts: 1 }, 3), '≥1（1/3）')
})

test('lifetime costs distinguish unknown, zero, and lower-bound estimates', () => {
  const bucket = { coverage: { total: 3 }, cost: { usd: null, reported_attempts: 0 } }
  assert.equal(lifetimeCost(bucket), '未知')
  assert.equal(lifetimeCost({ ...bucket, cost: { usd: 0, reported_attempts: 3 } }), '$0.00')
  assert.equal(
    lifetimeCost({ ...bucket, cost: { usd: 0.125, reported_attempts: 2 } }),
    '≥$0.125（2/3）',
  )
})

test('alternate subagent display uses actual model and distinct effort, no guessed effort', () => {
  const item = { tier: 'med', model: 'stale', actual_model: 'actual', thinking: 'medium' }
  assert.match(formatSubagentModelDisplay(undefined, item), /^med \/ actual \/ 思考：/)
  assert.equal(
    formatSubagentModelDisplay(undefined, { ...item, thinking: undefined }),
    'med / actual',
  )
  assert.match(formatSubagentModelDisplay('med', undefined, 'high'), /^med \/ 思考：/)
})
