import { createSignal, For, onCleanup, onMount, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { errorText } from "../../lib/errors.ts";
import { formatTime } from "../../lib/format/time.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { ReceiptAttempt, RunReceipt } from "../../rpc/wire.ts";
import { RunDiagnostics } from "./RunDiagnostics.tsx";
import { RECEIPT_TOKEN_FIELDS, readRunReceipt, receiptBillingProfile, receiptTokens, runElapsedMs } from "./receipt.ts";
import "./run-receipt.css";

const STATUS = { complete: "完整记录", partial: "部分记录", unknown: "未知" } as const;

const RUN_STATE: Record<string, string> = {
  starting: "启动中",
  running: "运行中",
  gated: "等待审批",
  stopping: "正在停止",
  succeeded: "执行完成",
  failed: "失败",
  cancelled: "已停止",
  uncertain: "未确认",
  interrupted: "已中断",
  quota_ended: "额度耗尽",
};

function Attempt(props: { row: ReceiptAttempt }) {
  const row = () => props.row;
  return (
    <details class="fold receipt-attempt">
      <summary>
        <span>{row().effective_route ? row().effective_route!.model_id : "实际模型未知"}</span>
        <span class="muted"> · {STATUS[row().status]}</span>
        <Show when={row().observed_at_ms != null}>
          <span class="muted"> · {formatTime(row().observed_at_ms!)}</span>
        </Show>
      </summary>
      <dl>
        <dt>请求</dt>
        <dd class="mono wrap">{row().request_key}</dd>
        <dt>所选供应商 / 模型</dt>
        <dd>
          {row().requested_route
            ? `${row().requested_route!.provider_id} / ${row().requested_route!.model_id}`
            : "未知"}
        </dd>
        <dt>实际供应商 / 模型</dt>
        <dd>
          {row().effective_route
            ? `${row().effective_route!.provider_id} / ${row().effective_route!.model_id}`
            : "未知"}
        </dd>
        <dt>计费口径</dt>
        <dd>{receiptBillingProfile(row().effective_route?.billing_profile)}</dd>
        <Show when={row().requested_service_tier || row().service_tier}>
          <dt>服务档（请求 / 实际）</dt>
          <dd>
            {row().requested_service_tier ?? "未知"} / {row().service_tier ?? "未知"}
          </dd>
        </Show>
        <For each={RECEIPT_TOKEN_FIELDS}>
          {([key, label]) => (
            <>
              <dt>{label}</dt>
              <dd>{receiptTokens(row().tokens[key])}</dd>
            </>
          )}
        </For>
      </dl>
    </details>
  );
}

export function RunReceiptDialog(props: {
  sessionId: string;
  runId: string;
  client: Pick<HarnessRpcClient, "call">;
  onClose: () => void;
}) {
  const [receipt, setReceipt] = createSignal<RunReceipt>();
  const [busy, setBusy] = createSignal(true);
  const [error, setError] = createSignal("");
  let generation = 0;
  onCleanup(() => {
    generation++;
  });
  const load = async () => {
    const request = ++generation;
    setBusy(true);
    setError("");
    try {
      const reply = await readRunReceipt(props.client, props.sessionId, props.runId);
      if (generation === request) setReceipt(reply);
    } catch (err) {
      if (generation === request) setError(errorText(err));
    } finally {
      if (generation === request) setBusy(false);
    }
  };
  onMount(() => void load());

  return (
    <Dialog
      title="本轮用量明细"
      wide
      onClose={props.onClose}
      footer={
        <>
          <button type="button" class="btn-secondary" disabled={busy()} onClick={() => void load()}>
            刷新明细
          </button>
          <button type="button" class="btn-secondary" onClick={props.onClose}>
            关闭
          </button>
        </>
      }
    >
      <p class="muted">
        仅统计主模型计量记录，不含子代理、预取和保活。订阅桥接的一条记录可能合并多次模型调用。实际扣费与订阅扣额尚未对账；未知不等于零。
      </p>
      <Show when={busy()}>
        <p role="status">正在读取用量明细…</p>
      </Show>
      <Show when={error()}>
        <p class="warn-text" role="alert">
          {error()}
        </p>
      </Show>
      <Show when={receipt()}>
        {(snapshot) => {
          const elapsed = () => runElapsedMs(snapshot());
          return (
            <div class="receipt-content">
              <p>
                回合状态：{RUN_STATE[snapshot().state] ?? "未知"}
                <Show when={elapsed() != null}>
                  {" "}
                  · 回合共 {(elapsed()! / 1000).toLocaleString("zh-CN", { maximumFractionDigits: 2 })} 秒
                </Show>
              </p>
              <p>
                共 {snapshot().coverage.total} 条计量记录 · 完整记录 {snapshot().coverage.complete} · 部分记录{" "}
                {snapshot().coverage.partial} · 未知 {snapshot().coverage.unknown}
              </p>
              <RunDiagnostics receipt={snapshot()} client={props.client} />
              <h4>已记录的 token</h4>
              <dl class="receipt-totals">
                <For each={RECEIPT_TOKEN_FIELDS}>
                  {([key, label]) => {
                    const amount = () => snapshot().totals[key];
                    return (
                      <>
                        <dt>{label}</dt>
                        <dd>
                          {receiptTokens(amount()?.tokens)}
                          <small class="muted">
                            {" "}
                            · {amount()?.reported_attempts ?? 0}/{snapshot().coverage.total} 条有记录
                          </small>
                        </dd>
                      </>
                    );
                  }}
                </For>
              </dl>
              <h4>计量记录</h4>
              <Show when={snapshot().attempts_truncated}>
                <p class="muted">下方仅列最近 100 条；上方统计覆盖本轮全部主模型计量记录。</p>
              </Show>
              <For each={snapshot().attempts} fallback={<p class="muted">此回合没有主模型计量记录。</p>}>
                {(row) => <Attempt row={row} />}
              </For>
            </div>
          );
        }}
      </Show>
    </Dialog>
  );
}
