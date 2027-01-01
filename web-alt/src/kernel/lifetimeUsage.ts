import { bi, locale } from '../theme/i18n.ts'
import type { LifetimeUsageBucket, LifetimeUsageCounter } from '../protocol/types.ts'

/** Missing observations are explicitly unknown, not zero. Partial sums are lower bounds. */
export function lifetimeNumber(counter: LifetimeUsageCounter, totalAttempts: number): string {
  if (counter.tokens === null || !Number.isFinite(counter.tokens)) return bi("Not reported", "未报告")
  const value = counter.tokens.toLocaleString(locale)
  return counter.reported_attempts < totalAttempts
    ? `≥${value}${bi(' (', '（')}${counter.reported_attempts}/${totalAttempts}${bi(')', '）')}`
    : value
}

export function lifetimeCost(bucket: LifetimeUsageBucket): string {
  const cost = bucket.cost
  if (cost.usd === null || !Number.isFinite(cost.usd)) return bi("Unknown", "未知")
  const value =
    '$' + cost.usd.toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 4 })
  return cost.reported_attempts < bucket.coverage.total
    ? `≥${value}${bi(' (', '（')}${cost.reported_attempts}/${bucket.coverage.total}${bi(')', '）')}`
    : value
}

export const LIFETIME_ROWS = [
  ['total_tokens', bi('Total tokens', '总消耗')],
  ['input_uncached', bi('Uncached input', '未缓存输入')],
  ['cache_read', bi('Cache read', '缓存读取')],
  ['cache_write', bi('Cache write', '缓存写入')],
  ['output', bi('Output', '输出')],
  ['reasoning', bi('Reasoning included', '其中思考')],
] as const
