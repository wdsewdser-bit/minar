import type { TeamBoard, TeamUsageBucket, TeamUsageTokens } from '../../protocol/types.ts'

const tierLabels: Readonly<Record<string, string>> = {
  low: '轻量 (low)',
  med: '标准 (med)',
  high: '强力 (high)',
  xhigh: '最强 (xhigh)',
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
    { id: 'keeper', title: '缓存保活', bucket: usage.keeper },
  ]
}
const number = (value: number | null | undefined) =>
  typeof value === 'number' && Number.isFinite(value) ? value.toLocaleString('zh-CN') : '未报告'
export function teamUsageText(row: TeamUsageTokens): string {
  return `未缓存 ${number(row.input)} / 读取 ${number(row.cache_read)} / 写入 ${number(row.cache_write)} / 输出 ${number(row.output)}`
}
export function teamUsageCost(usd: number | null | undefined): string {
  return typeof usd === 'number' && Number.isFinite(usd)
    ? `已报告 $${usd.toLocaleString('en-US', { maximumFractionDigits: 6 })}`
    : '费用未报告'
}
