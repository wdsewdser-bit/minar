import { cacheKeepaliveText } from "./cacheKeepaliveCore.ts";
import { For, Show, type JSX } from "solid-js";
import { formatCountdown, formatQuotaPool, quotaWindowLabel } from "./usageCore.ts";
import type { QuotaBucketStatus } from "./types.ts";
import { worstQuotaPercent } from "./uiCore.ts";
import { Icon, Popover } from "./ui.tsx";

export const CONNECTION_LABELS: Record<string, string> = {
  connected: "已连接",
  connecting: "正在连接",
  disconnected: "已断开",
  reconnecting: "正在重连",
  error: "连接出错",
  idle: "未连接",
};
export const connectionLabel = (status: string) => CONNECTION_LABELS[status] ?? status;

export interface QuotaProps {
  order: string[];
  buckets: Record<string, QuotaBucketStatus>;
  cacheMs: number | null;
  cacheKeepalive?: import("./cacheKeepaliveCore.ts").CacheKeepaliveStatus|null;
  connection: string;
  deviceId?: string;
}

/** 额度明细：逐池显示，不相加；缓存倒计时与连接详情同处 / Per-pool quota, cache TTL and connection detail. */
export function QuotaDetails(props: QuotaProps) {
  return (
    <div class="quota-details">
      <div class="pop-h">额度</div>
      <For each={props.order}>
        {(id) => {
          const qb = () => props.buckets[id];
          return (
            <Show when={qb()?.windows.length} fallback={<div class="kv"><span>{qb()?.label ?? id}</span><small class="muted">{qb() ? formatQuotaPool(qb()!) : "暂不可用：尚未取得额度数据"}</small></div>}>
              <For each={qb()?.windows ?? []}>{(window) => (
                <div class="kv">
                  <span>{qb()?.label ?? id} · {quotaWindowLabel(window)}</span>
                  <span class="kv-v">
                    <Show when={typeof window.used_percent === "number" && Number.isFinite(window.used_percent)} fallback={<small class="muted">已用额度未知</small>}>
                      <span class="meter" aria-hidden="true"><i style={{ width: `${Math.min(100, Math.max(0, window.used_percent!))}%` }} /></span>
                      <b>{Math.round(window.used_percent!)}%</b>
                    </Show>
                    <Show when={window.reset_at_ms != null}><small class="muted">{new Date(window.reset_at_ms!).toLocaleString("zh-CN", { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit" })} 重置</small></Show>
                  </span>
                </div>
              )}</For>
            </Show>
          );
        }}
      </For>
      <div class="pop-h">缓存</div>
      <div class="kv"><span>提示缓存剩余</span><b class="mono">{formatCountdown(props.cacheMs)}</b></div>
      <div class="kv"><span>{cacheKeepaliveText(props.cacheKeepalive)}</span></div>
      <div class="pop-h">连接</div>
      <div class="kv">
        <span>服务端</span>
        <b>{connectionLabel(props.connection)}<Show when={props.deviceId}> · <span class="mono">{props.deviceId!.slice(0, 8)}</span></Show></b>
      </div>
    </div>
  );
}

/** 顶栏唯一的额度指示：最紧张的池 + 缓存剩余，点开看明细 / One resident indicator; details on click. */
export function QuotaIndicator(props: QuotaProps) {
  const worst = () => worstQuotaPercent(props.order.map((id) => props.buckets[id]));
  const cacheShort = () => {
    const ms = props.cacheMs;
    if (ms === null) return "—";
    if (ms <= 0) return "已过期";
    return formatCountdown(ms);
  };
  return (
    <Popover
      ariaLabel="额度、缓存与连接详情"
      title="额度、缓存与连接"
      triggerClass="quota-pill"
      placement="bottom-end"
      width={300}
      label={
        <>
          <span class={`status-dot status-${props.connection}`} aria-label={connectionLabel(props.connection)} />
          <span>额度</span>
          <span class="meter" aria-hidden="true"><i style={{ width: `${worst() ?? 0}%` }} /></span>
          <span class="mono">{worst() === null ? "—" : `${Math.round(worst()!)}%`}</span>
          <span class="sep" aria-hidden="true" />
          <span>缓存</span>
          <span class="mono">{cacheShort()}</span>
        </>
      }
    >
      {() => <QuotaDetails {...props} />}
    </Popover>
  );
}

/** 顶栏标题；点开看工作区、生效档位与模型等会话详情 / Title opens a session detail popover. */
export function TitleButton(props: { title: string; details?: Array<[string, JSX.Element]>; workspace?: string }) {
  return (
    <Show when={props.details && props.details.length > 0} fallback={<span class="top-title">{props.title}</span>}>
      <Popover ariaLabel="会话详情" title="会话详情" triggerClass="top-title as-button" placement="bottom-start" width={340} label={<><span class="truncate">{props.title}</span><Icon name="down" size={13} class="muted" /></>}>
        {() => (
          <div class="quota-details">
            <div class="pop-h">会话详情</div>
            <For each={props.details}>{([k, v]) => <div class="kv"><span>{k}</span><b class="kv-v wrap">{v}</b></div>}</For>
          </div>
        )}
      </Popover>
    </Show>
  );
}
