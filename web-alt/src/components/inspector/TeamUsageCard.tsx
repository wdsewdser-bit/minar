import { bi } from '../../theme/i18n.ts'
import { For, type JSX, Show } from 'solid-js'
import type { TeamBoard } from '../../protocol/types.ts'
import { Badge, SettingCard } from '../Primitives.tsx'
import { teamUsageBuckets, teamUsageCost, teamUsageText } from './teamUsageModel.ts'

export function TeamUsageCard(props: {
  readonly usage: NonNullable<TeamBoard['usage']>
}): JSX.Element {
  return (
    <SettingCard title={bi("Team usage", "团队用量")} testID="team-usage-card">
      <p class="py-1.5 text-[11px] text-muted">
        {bi("Totals include reported values only; running requests count usage so far. Unknown is not zero.", "合计仅含已报告值；运行中的请求计入目前已使用部分。未知不等于零。")}</p>
      <For each={teamUsageBuckets(props.usage)}>
        {(row) => (
          <details data-testid={`team-usage-${row.id}`} class="border-t border-line py-2">
            <summary class="cursor-pointer text-[12px] text-title">
              <span class="font-medium">{row.title}</span> / {row.bucket.attempts.length} {bi(" attempts", "次")}<span class="ml-1.5 text-[11px] text-muted">
                {teamUsageCost(row.bucket.cost_usd)}
              </span>
            </summary>
            <p class="mt-1 text-[11px] text-muted">{teamUsageText(row.bucket)}</p>
            <For
              each={row.bucket.attempts}
              fallback={<p class="mt-1 text-[11px] text-muted">{bi("No records", "暂无记录")}</p>}
            >
              {(attempt) => (
                <div class="mt-1.5 rounded-[6px] bg-hover-paper px-2 py-1.5 text-[11px]">
                  <div class="flex flex-wrap items-center gap-1.5">
                    <span class="font-medium text-title">{attempt.label || attempt.child}</span>
                    <span class="font-mono text-muted">
                      {[attempt.provider, attempt.model].filter(Boolean).join('/') || bi("Unreported route", "未报告路由")}
                    </span>
                    <Show when={attempt.partial}>
                      <Badge label={bi("Pending", "未结算")} tone="attn" />
                    </Show>
                  </div>
                  <div class="mt-1 text-muted">{teamUsageText(attempt)}</div>
                  <div class="mt-0.5 text-muted">{teamUsageCost(attempt.cost_usd)}</div>
                </div>
              )}
            </For>
          </details>
        )}
      </For>
    </SettingCard>
  )
}
