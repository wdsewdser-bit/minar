import { createMemo, createSignal, For, Show } from "solid-js";
import type { RunReceipt } from "../../rpc/wire.ts";
import { CLASSES, compareRuns, inspectRun, MARKS, METRICS } from "./diagnostics.ts";
import { receiptTokens } from "./receipt.ts";

// Ephemeral, client-scoped numeric data only. Do not put comparison state in
// the account, the project, localStorage or the next logged-in client.
type Baseline = { run: string; result: ReturnType<typeof inspectRun> };
const pinned = new WeakMap<object, Baseline>();
const ms = (n: number | null) =>
  n == null ? "未知" : (n / 1e3).toLocaleString("zh-CN", { maximumFractionDigits: 3 }) + " 秒";
const usd = (n: number | null) => (n == null ? "未知" : "$" + n.toFixed(5));
const value = (key: string, n: number | null) =>
  n == null ? "未知" : key === "usd" ? n.toFixed(5) : n.toLocaleString("zh-CN");

export function RunDiagnostics(props: { receipt: RunReceipt; client: object }) {
  const current = createMemo(() => inspectRun(props.receipt));
  const [baseline, setBaseline] = createSignal(pinned.get(props.client));
  const [index, setIndex] = createSignal(0);
  const selected = () => current().cells[index()] ?? current().cells[0];
  const elapsed = (t: number) =>
    props.receipt.started_at_ms == null ? "未知" : "+" + ms(t - props.receipt.started_at_ms);
  const pin = () => {
    const row = { run: props.receipt.run_id, result: current() };
    pinned.set(props.client, row);
    setBaseline(row);
  };
  return (
    <section class="run-diagnostics" aria-label="运行体检">
      <div class="run-diag-head">
        <h4>运行体检</h4>
        <button type="button" class="btn-secondary" disabled={props.receipt.ended_at_ms == null} onClick={pin}>
          设为对比基准
        </button>
        <Show when={baseline()}>
          <button
            type="button"
            class="btn-secondary"
            onClick={() => {
              pinned.delete(props.client);
              setBaseline(undefined);
            }}
          >
            清除基准
          </button>
        </Show>
      </div>
      <Show when={baseline()}>
        {(base) => (
          <Show
            when={base().run !== props.receipt.run_id}
            fallback={<p class="muted">已选本轮。打开另一轮的用量明细即可对比。</p>}
          >
            <details open>
              <summary>与基准回合对比</summary>
              <table>
                <thead>
                  <tr>
                    <th>指标</th>
                    <th>基准</th>
                    <th>本轮</th>
                    <th>差值</th>
                  </tr>
                </thead>
                <tbody>
                  <For each={compareRuns(base().result, current())}>
                    {(row) => (
                      <tr>
                        <th>{METRICS[row.key]}</th>
                        <td>{value(row.key, row.a)}</td>
                        <td>{value(row.key, row.b)}</td>
                        <td>
                          {row.delta != null && row.delta > 0 ? "+" : ""}
                          {value(row.key, row.delta)}
                        </td>
                      </tr>
                    )}
                  </For>
                </tbody>
              </table>
              <small class="muted">
                本轮减基准。计价或计时口径不同、覆盖不足时不算对应差值。两轮差异不能证明因果。
              </small>
            </details>
          </Show>
        )}
      </Show>
      <Show
        when={current().cells.length}
        fallback={<p class="muted">暂无可核对的响应标识，响应数和分布未知。历史记录不会按计量行推算次数。</p>}
      >
        <p>
          观测到 {current().cells.length} 个独立响应 · 换窗 {receiptTokens(current().metrics.windows)} 次 · 折算{" "}
          {usd(current().metrics.usd)}
        </p>
        <p>
          单发 {current().batch.single} · 批量 {current().batch.multiple} · 无工具 {current().batch.noTool} · 未知{" "}
          {current().batch.unknown} · 最长连续单发 {current().batch.longest}
        </p>
        <small class="muted">
          仅统计模型显式工具调用，不拆分脚本内动作。响应按上游标识去重，不代表 HTTP 尝试或扣费笔数。
        </small>
        <Show when={!current().balanced}>
          <p class="warn-text">仅列已观测样本。回合未结束、明细截断或用量未对齐，不估算整轮费用。</p>
        </Show>
        <div class="diag-timeline" role="group" aria-label="按时间排列的模型响应">
          <For each={current().cells}>
            {(cell) => (
              <>
                <For each={cell.before}>
                  {(m) => (
                    <span class={"diag-mark mark-" + m.kind} title={MARKS[m.kind] + " " + elapsed(m.at_ms)}>
                      {MARKS[m.kind]}
                    </span>
                  )}
                </For>
                <button
                  type="button"
                  class={"diag-cell cell-" + cell.kind}
                  classList={{ streak: cell.streak >= 2 }}
                  aria-label={`第 ${cell.index + 1} 条 · ${CLASSES[cell.kind]} · ${elapsed(cell.sample.at_ms)}`}
                  aria-pressed={selected()?.index === cell.index}
                  onClick={() => setIndex(cell.index)}
                />
              </>
            )}
          </For>
          <For each={current().trailing}>
            {(m) => (
              <span class="diag-mark">
                {MARKS[m.kind]} {elapsed(m.at_ms)}
              </span>
            )}
          </For>
        </div>
        <Show when={selected()}>
          {(cell) => {
            const s = () => cell().sample;
            return (
              <p class="diag-focus">
                #{cell().index + 1} · {elapsed(s().at_ms)} · {CLASSES[cell().kind]} · 工具 {receiptTokens(s().batch)} 次
                ·{ms(s().duration_ms)} · {usd(s().estimated_usd)}
                <br />
                未缓存 {receiptTokens(s().input)} · 读 {receiptTokens(s().read)} · 写 {receiptTokens(s().write)} · 输出{" "}
                {receiptTokens(s().output)}
              </p>
            );
          }}
        </Show>
        <table>
          <thead>
            <tr>
              <th>类别</th>
              <th>响应</th>
              <th>耗时</th>
              <th>折算费用</th>
            </tr>
          </thead>
          <tbody>
            <For each={current().classes}>
              {(row) => (
                <tr>
                  <th>
                    <i class={"diag-key cell-" + row.kind} />
                    {CLASSES[row.kind]}
                  </th>
                  <td>{row.count}</td>
                  <td>{ms(row.duration)}</td>
                  <td>{usd(row.cost)}</td>
                </tr>
              )}
            </For>
          </tbody>
        </table>
        <details>
          <summary>标记与口径 · {current().marks.length} 条</summary>
          <For each={current().marks}>
            {(m) => (
              <p>
                {elapsed(m.at_ms)} · {MARKS[m.kind]}
              </p>
            )}
          </For>
          <small class="muted">
            橙线为连续单发。直连从派发计时，SDK 从首帧计时，不含首字等待。
            高上下文提示仅统计桥接批次实际保留的提醒。折算使用本地模型参考价，Claude 订阅按相同的短缓存写价折算两种
            TTL，API 分开计算。不代表账单或订阅扣额。
          </small>
        </details>
      </Show>
    </section>
  );
}
