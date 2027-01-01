import { bi } from '../../theme/i18n.ts'
import { For, type JSX, Show } from 'solid-js'
import { LIFETIME_ROWS, lifetimeCost, lifetimeNumber } from '../../kernel/lifetimeUsage.ts'
import type { LifetimeUsage } from '../../protocol/types.ts'
import { SettingCard, SettingRow } from '../Primitives.tsx'

export function LifetimeUsageCard(props: { readonly usage: LifetimeUsage | null }): JSX.Element {
  return (
    <SettingCard title={bi("Lifetime session usage (including subagents)", "会话累计消耗（含子代理）")} testID="context-lifetime-usage-card">
      <Show
        when={props.usage}
        fallback={<p class="text-[12px] text-muted">{bi("No usage receipts, or lifetime statistics are unsupported by the old server.", "暂无用量凭据，或旧版服务器不支持累计统计。")}</p>}
      >
        {(u) => (
          <>
            <For each={LIFETIME_ROWS}>
              {([key, label], index) => (
                <SettingRow label={label} divider={index() > 0}>
                  <span class="font-mono text-[12px] font-medium text-title tabular-nums">
                    {lifetimeNumber(u().totals[key], u().coverage.total)}
                  </span>
                </SettingRow>
              )}
            </For>
            <SettingRow label={bi("Estimated cost (not actual bill)", "估算费用（非实际账单）")} divider>
              <span class="font-mono text-[12px] font-medium text-title tabular-nums">
                {lifetimeCost(u())}
              </span>
            </SettingRow>
            <p class="py-2 text-[11px] text-muted">
              {u().coverage.total} {bi(" requests / Complete", "次请求 / 完整")}{u().coverage.complete} {bi("/ Partial", "/ 部分")}{' '}
              {u().coverage.partial} {bi("/ Unknown", "/ 未知")}{u().coverage.unknown}
              <br />
              {bi("Incomplete statistics sum known values only; cache and reasoning are not counted twice.", "有缺失的统计仅累加已知值；缓存及思考不重复计入总消耗。")}<br />
              {bi("Amounts combine recorded amounts and local API-equivalent estimates; they do not represent subscription credits or cash charged.", "金额是已记录金额及本地 API 等价估算，不代表订阅额度或实扣现金。")}</p>
            <Show when={u().by_model.length > 0}>
              <details class="border-t border-line pt-2">
                <summary class="cursor-pointer text-[12px] font-medium text-title">
                  {bi("By model", "按模型查看")}</summary>
                <For each={u().by_model}>
                  {(row) => (
                    <div class="border-t border-line py-2 text-[11px] text-muted">
                      <div class="break-all font-medium text-title">
                        {[row.provider_id, row.model_id].filter(Boolean).join(' / ') || bi("Unknown model", "未知模型")}
                      </div>
                      <div class="font-mono tabular-nums">
                        {bi("Total usage", "总消耗")}{lifetimeNumber(row.totals.total_tokens, row.coverage.total)}
                        <br />
                        {bi("Read", "读取")}{lifetimeNumber(row.totals.cache_read, row.coverage.total)}
                        <br />
                        {bi("Write", "写入")}{lifetimeNumber(row.totals.cache_write, row.coverage.total)}
                        <br />
                        {bi("Output", "输出")}{lifetimeNumber(row.totals.output, row.coverage.total)}
                        <br />
                        {bi("Estimated cost", "估算费用")}{lifetimeCost(row)}
                      </div>
                    </div>
                  )}
                </For>
              </details>
            </Show>
          </>
        )}
      </Show>
    </SettingCard>
  )
}
