import type { LifetimeUsageBucket, LifetimeUsageCounter } from '../protocol/types.ts'

/** Missing observations are explicitly unknown, not zero. Partial sums are lower bounds. */
export function lifetimeNumber(counter: LifetimeUsageCounter, totalAttempts: number): string {
  if (counter.tokens === null || !Number.isFinite(counter.tokens)) return '未报告'
  const value = counter.tokens.toLocaleString()
  return counter.reported_attempts < totalAttempts
    ? `≥${value}（${counter.reported_attempts}/${totalAttempts}）`
    : value
}

export function lifetimeCost(bucket: LifetimeUsageBucket): string {
  const cost = bucket.cost
  if (cost.usd === null || !Number.isFinite(cost.usd)) return '未知'
  const value =
    '$' + cost.usd.toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 4 })
  return cost.reported_attempts < bucket.coverage.total
    ? `≥${value}（${cost.reported_attempts}/${bucket.coverage.total}）`
    : value
}

export const LIFETIME_ROWS = [
  ['total_tokens', '总消耗'],
  ['input_uncached', '未缓存输入'],
  ['cache_read', '缓存读取'],
  ['cache_write', '缓存写入'],
  ['output', '输出'],
  ['reasoning', '其中思考'],
] as const
