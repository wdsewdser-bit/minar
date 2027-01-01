import { bi, locale } from '../../theme/i18n.ts'
import type { TeamBoard, TeamUsageBucket, TeamUsageTokens } from '../../protocol/types.ts'

const tierLabels: Readonly<Record<string, string>> = {
  low: bi("Light (low)", "轻量 (low)"),
  med: bi("Standard (med)", "标准 (med)"),
  high: bi("Strong (high)", "强力 (high)"),
  xhigh: bi("Maximum (xhigh)", "最强 (xhigh)"),
}
export function teamUsageBuckets(usage: NonNullable<TeamBoard['usage']>): readonly {
  id: string
  title: string
  bucket: TeamUsageBucket
}[] {
  const known = Object.keys(tierLabels)
  const ids = Object.keys(usage.tiers)
  return [
    ...[...known.filter((id) => ids.includes(id)), ...ids.filter((id) => !known.includes(id))].map(
      (id) => ({ id, title: tierLabels[id] ?? id, bucket: usage.tiers[id] }),
    ),
    { id: 'keeper', title: bi("Cache keepalive", "缓存保活"), bucket: usage.keeper },
  ]
}
const number = (value: number | null | undefined) =>
  typeof value === 'number' && Number.isFinite(value) ? value.toLocaleString(locale) : bi("Unreported", "未报告")
export function teamUsageText(row: TeamUsageTokens): string {
  return bi(`Uncached ${number(row.input)} / Read ${number(row.cache_read)} / Write ${number(row.cache_write)} / Output ${number(row.output)}`, `未缓存 ${number(row.input)} / 读取 ${number(row.cache_read)} / 写入 ${number(row.cache_write)} / 输出 ${number(row.output)}`)
}
export function teamUsageCost(usd: number | null | undefined): string {
  return typeof usd === 'number' && Number.isFinite(usd)
    ? bi(`Reported $${usd.toLocaleString('en-US', { maximumFractionDigits: 6 })}`, `已报告 $${usd.toLocaleString('en-US', { maximumFractionDigits: 6 })}`)
    : bi("Cost unreported", "费用未报告")
}
