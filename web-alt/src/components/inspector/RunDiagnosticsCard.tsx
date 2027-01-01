import { bi, locale } from '../../theme/i18n.ts'
import { createMemo, createSignal, For, type JSX, Show } from 'solid-js'
import type { RunReceipt } from '../../protocol/rpc/wire.ts'
import { Badge, Btn, SettingCard } from '../Primitives.tsx'
import { CLASSES, compareRuns, inspectRun, MARKS, METRICS } from './runDiagnosticsModel.ts'

type Baseline = { run: string; scope: string; result: ReturnType<typeof inspectRun> }
const baselines = new WeakMap<object, Baseline>()
export const clearRunBaseline = (client: object) => baselines.delete(client)
const count = (n: number | null | undefined) =>
  n == null || !Number.isFinite(n) ? bi("Unknown", "未知") : n.toLocaleString(locale)
const cost = (n: number | null) => (n == null ? bi("Unknown", "未知") : `$${n.toFixed(5)}`)
const ms = (n: number | null) =>
  n == null ? bi("Unknown", "未知") : `${(n / 1000).toLocaleString(locale, { maximumFractionDigits: 3 })} s`
const metricValue = (key: string, n: number | null) => (key === 'usd' ? cost(n) : count(n))

export function RunDiagnosticsCard(props: {
  receipt: RunReceipt
  client: object
  scope: string
}): JSX.Element {
  const current = createMemo(() => inspectRun(props.receipt))
  const [baseline, setBaseline] = createSignal(baselines.get(props.client))
  const [index, setIndex] = createSignal(0)
  const scopedBase = () => (baseline()?.scope === props.scope ? baseline() : undefined)
  const selected = () => current().cells[index()] ?? current().cells[0]
  const elapsed = (at: number) =>
    props.receipt.started_at_ms == null ? bi("Unknown", "未知") : `+${ms(at - props.receipt.started_at_ms)}`
  const pin = () => {
    const row = { run: props.receipt.run_id, scope: props.scope, result: current() }
    baselines.set(props.client, row)
    setBaseline(row)
  }
  return (
    <SettingCard title={bi("Turn diagnostics", "回合诊断")} testID="run-diagnostics">
      <div class="flex flex-wrap gap-1.5 py-2">
        <Btn
          label={bi("Set baseline", "设为基准")}
          size="sm"
          variant="ghost"
          surface="paper"
          disabled={props.receipt.ended_at_ms == null}
          onPress={pin}
        />
        <Show when={scopedBase()}>
          <Btn
            label={bi("Clear baseline", "清除基准")}
            size="sm"
            variant="ghost"
            surface="paper"
            onPress={() => {
              clearRunBaseline(props.client)
              setBaseline(undefined)
            }}
          />
        </Show>
      </div>
      <Show when={scopedBase()}>
        {(base) => (
          <Show
            when={base().run !== props.receipt.run_id}
            fallback={
              <p class="py-1 text-[11px] text-muted">{bi("This turn is the baseline. Open another turn to compare.", "本回合为基准；打开另一回合用量即可对比。")}</p>
            }
          >
            <details open class="border-t border-line py-2">
              <summary class="cursor-pointer text-[12px] font-medium text-title">
                {bi("Compare with baseline", "与基准比较")}</summary>
              <div class="overflow-x-auto">
                <table class="w-full text-left text-[11px] tabular-nums">
                  <thead class="text-muted">
                    <tr>
                      <th>{bi("Metric", "指标")}</th>
                      <th>{bi("Baseline", "基准")}</th>
                      <th>{bi("Current", "本次")}</th>
                      <th>{bi("Difference", "差值")}</th>
                    </tr>
                  </thead>
                  <tbody>
                    <For each={compareRuns(base().result, current())}>
                      {(row) => (
                        <tr class="border-t border-line">
                          <th class="py-1 text-muted font-normal">{METRICS[row.key]}</th>
                          <td>{metricValue(row.key, row.a)}</td>
                          <td>{metricValue(row.key, row.b)}</td>
                          <td>
                            {row.delta != null && row.delta > 0 ? '+' : ''}
                            {metricValue(row.key, row.delta)}
                          </td>
                        </tr>
                      )}
                    </For>
                  </tbody>
                </table>
              </div>
              <p class="text-[10px] text-muted">
                {bi("Differences are not calculated when pricing or timing bases differ or records are missing; differences do not imply causation.", "价格或计时依据不同、记录缺失时不计算差值；两个回合的差异不代表因果。")}</p>
            </details>
          </Show>
        )}
      </Show>
      <Show
        when={current().cells.length}
        fallback={
          <p class="py-2 text-[11px] text-muted">{bi("Response counts cannot be inferred from usage records without response IDs.", "没有响应 ID，不能从用量记录推断响应次数。")}</p>
        }
      >
        <div class="flex flex-wrap gap-1.5 border-t border-line py-2 text-[11px]">
          <Badge label={bi(`Responses ${current().cells.length}`, `响应 ${current().cells.length}`)} />
          <Badge label={bi(`Windows ${count(current().metrics.windows)}`, `换窗 ${count(current().metrics.windows)}`)} />
          <Badge label={bi(`Reference cost ${cost(current().metrics.usd)}`, `参考费用 ${cost(current().metrics.usd)}`)} />
        </div>
        <p class="text-[11px] text-muted">{bi(`Single ${current().batch.single} / Batched ${current().batch.multiple} / No tools ${current().batch.noTool} / Unknown ${current().batch.unknown} / Longest single streak ${current().batch.longest}`, `单次 ${current().batch.single} / 批量 ${current().batch.multiple} / 无工具 ${current().batch.noTool} / 未知 ${current().batch.unknown} / 最长连续单次 ${current().batch.longest}`)}</p>
        <p class="text-[10px] text-muted">
          {bi("Only counts tool calls made by the model, excluding internal script steps; not HTTP requests or billing counts.", "仅统计模型实际发起的工具调用，不含脚本内部步骤；不是 HTTP 请求或扣费次数。")}</p>
        <Show when={!current().balanced}>
          <p class="my-1 rounded-[6px] bg-attn-bg px-2 py-1 text-[11px] text-attn-text">
            {bi("Records are incomplete or this turn is still running; a complete turn estimate is unavailable.", "记录不完整，或本回合仍在运行，不能给出完整回合估算。")}</p>
        </Show>
        <fieldset class="flex flex-wrap items-center gap-1 py-2" aria-label={bi("Model response timeline", "模型响应时间线")}>
          <legend class="sr-only">{bi("Model response timeline", "模型响应时间线")}</legend>
          <For each={current().cells}>
            {(cell) => (
              <>
                <For each={cell.before}>
                  {(mark) => (
                    <span
                      class="rounded bg-hover-paper px-1 py-0.5 text-[10px] text-muted"
                      title={`${MARKS[mark.kind]} ${elapsed(mark.at_ms)}`}
                    >
                      {MARKS[mark.kind]}
                    </span>
                  )}
                </For>
                <button
                  type="button"
                  aria-label={`#${cell.index + 1} ${CLASSES[cell.kind]} ${elapsed(cell.sample.at_ms)}`}
                  aria-pressed={selected()?.index === cell.index}
                  title={`#${cell.index + 1} ${CLASSES[cell.kind]} ${elapsed(cell.sample.at_ms)}`}
                  onClick={() => setIndex(cell.index)}
                  class={`rounded-[4px] border px-1.5 py-1 text-[10px] text-ink ${selected()?.index === cell.index ? 'border-accent bg-hover-paper' : 'border-line'} ${cell.streak >= 2 ? 'border-attn-text' : ''}`}
                >
                  {cell.index + 1} {CLASSES[cell.kind]}
                </button>
              </>
            )}
          </For>
          <For each={current().trailing}>
            {(mark) => (
              <span class="text-[10px] text-muted">
                {MARKS[mark.kind]} {elapsed(mark.at_ms)}
              </span>
            )}
          </For>
        </fieldset>
        <Show when={selected()}>
          {(cell) => (
            <div
              class="rounded-[6px] bg-hover-paper px-2 py-1.5 text-[11px] text-ink"
              data-testid="run-diagnostics-selected"
            >
              <div>{bi(`#${cell().index + 1} / ${elapsed(cell().sample.at_ms)} / ${CLASSES[cell().kind]} / Tools ${count(cell().sample.batch)} / ${ms(cell().sample.duration_ms)} / ${cost(cell().sample.estimated_usd)}`, `#${cell().index + 1} / ${elapsed(cell().sample.at_ms)} / ${CLASSES[cell().kind]} / 工具 ${count(cell().sample.batch)} / ${ms(cell().sample.duration_ms)} / ${cost(cell().sample.estimated_usd)}`)}</div>
              <div class="mt-1 text-muted">{bi(`Uncached ${count(cell().sample.input)} / Read ${count(cell().sample.read)} / Write ${count(cell().sample.write)} / Output ${count(cell().sample.output)}`, `未缓存 ${count(cell().sample.input)} / 读取 ${count(cell().sample.read)} / 写入 ${count(cell().sample.write)} / 输出 ${count(cell().sample.output)}`)}</div>
            </div>
          )}
        </Show>
        <table class="mt-2 w-full text-left text-[11px] tabular-nums">
          <thead class="text-muted">
            <tr>
              <th>{bi("Category", "类别")}</th>
              <th>{bi("Responses", "响应")}</th>
              <th>{bi("Duration", "耗时")}</th>
              <th>{bi("Reference cost", "参考费用")}</th>
            </tr>
          </thead>
          <tbody>
            <For each={current().classes}>
              {(row) => (
                <tr class="border-t border-line">
                  <th class="py-1 text-ink font-normal">{CLASSES[row.kind]}</th>
                  <td>{row.count}</td>
                  <td>{ms(row.duration)}</td>
                  <td>{cost(row.cost)}</td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
        <details class="border-t border-line py-2 text-[11px]">
          <summary class="cursor-pointer font-medium text-muted">{bi(`Timing markers and count basis ${current().marks.length}`, `时间标记及计数依据 ${current().marks.length}`)}</summary>
          <For each={current().marks}>
            {(mark) => (
              <p class="py-0.5 text-muted">
                {elapsed(mark.at_ms)} / {MARKS[mark.kind]}
              </p>
            )}
          </For>
          <p class="text-[10px] text-muted">
            {bi("Direct-channel time starts at request, SDK time at first frame. Consecutive single-tool calls are marked; cost is a reference estimate, not a bill or subscription charge.", "直接通道从请求起计时，SDK\n            从首帧起计时。连续单次调用会标记；成本按参考价格估算，不是账单或订阅扣费。")}</p>
        </details>
      </Show>
    </SettingCard>
  )
}
