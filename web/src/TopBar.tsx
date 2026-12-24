import { For, type JSX, Show } from "solid-js";
import { cacheKeepaliveText, latestCacheKeepaliveText } from "./cacheKeepaliveCore.ts";
import type { CurrentProvider, DurableEvent, QuotaBucketStatus } from "./types.ts";
import { Icon, Popover } from "./ui.tsx";
import { worstQuotaPercent } from "./uiCore.ts";
import { formatCacheDisplay, formatQuotaPool, type PromptCacheState, quotaWindowLabel } from "./usageCore.ts";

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
  cacheState?: PromptCacheState | null;
  cacheKeepalive?: import("./cacheKeepaliveCore.ts").CacheKeepaliveStatus | null;
  cacheEvents?: readonly DurableEvent[];
  connection: string;
  deviceId?: string;
  /** 主会话回合进行中 / A main-session turn is running. */
  turnRunning?: boolean;
  chatGptFast?: boolean;
  /** usage.get 的当前供应商归属；缺省时（旧后端）按全部额度显示 / Current provider attribution from usage.get. */
  current?: CurrentProvider | null;
  /** 马上重新读取额度；只有 AGY 需要，别家本来就跟着用量更新 / Read the quota again now. Only AGY needs it; the others update as they are used. */
  onRefresh?: () => void;
  refreshing?: boolean;
}

const CLASS_LABELS: Record<string, string> = {
  "claude-bridge": "Claude 订阅",
  gpt: "GPT 订阅",
  agy: "AGY",
  custom_api: "自定义 API",
};

/** 当前供应商的额度桶：只按 quota_bucket_ids 选，不猜 / Buckets of the current provider, chosen by id only. */
export function currentBucketIds(props: QuotaProps): string[] | null {
  if (!props.current) return null;
  return props.current.quota_bucket_ids;
}

function BucketRows(props: { id: string; qb?: QuotaBucketStatus }) {
  return (
    <Show
      when={props.qb?.windows.length}
      fallback={
        <div class="kv">
          <span>{props.qb?.label ?? props.id}</span>
          <small class="muted">{props.qb ? formatQuotaPool(props.qb) : "暂不可用：尚未取得额度数据"}</small>
        </div>
      }
    >
      <For each={props.qb?.windows ?? []}>
        {(window) => (
          <div class="kv">
            <span>
              {props.qb?.label ?? props.id} · {quotaWindowLabel(window)}
            </span>
            <span class="kv-v">
              <Show
                when={typeof window.used_percent === "number" && Number.isFinite(window.used_percent)}
                fallback={<small class="muted">已用额度未知</small>}
              >
                <span class="meter" aria-hidden="true">
                  <i style={{ width: `${Math.min(100, Math.max(0, window.used_percent!))}%` }} />
                </span>
                <b>{Math.round(window.used_percent!)}%</b>
              </Show>
              <Show when={window.reset_at_ms != null}>
                <small class="muted">
                  {new Date(window.reset_at_ms!).toLocaleString("zh-CN", {
                    month: "numeric",
                    day: "numeric",
                    hour: "2-digit",
                    minute: "2-digit",
                  })}{" "}
                  重置
                </small>
              </Show>
            </span>
          </div>
        )}
      </For>
      <Show when={props.qb?.stale && props.qb?.observed_at_ms}>
        <div class="kv">
          <small class="muted">
            更新于{" "}
            {new Date(props.qb!.observed_at_ms!).toLocaleString("zh-CN", {
              month: "numeric",
              day: "numeric",
              hour: "2-digit",
              minute: "2-digit",
            })}
            ，可能已过时
          </small>
        </div>
      </Show>
    </Show>
  );
}

/** 额度明细：当前供应商在上，“全部额度”可展开；缓存与保活、连接同处 / Current provider first, all buckets on expand. */
export function QuotaDetails(props: QuotaProps) {
  const ids = () => currentBucketIds(props);
  const others = () => props.order.filter((id) => !(ids() ?? []).includes(id));
  const cacheDisplay = () =>
    formatCacheDisplay({
      cacheMs: props.cacheMs,
      turnRunning: props.turnRunning,
      cacheState: props.cacheState,
      cacheKeepalive: props.cacheKeepalive,
    });
  return (
    <div class="quota-details">
      <Show
        when={props.current}
        fallback={
          <>
            <div class="pop-h">额度</div>
            <For each={props.order}>{(id) => <BucketRows id={id} qb={props.buckets[id]} />}</For>
          </>
        }
      >
        {(cur) => (
          <>
            <div class="pop-h">
              当前供应商 · {cur().provider_id}
              <Show when={cur().selection_status === "provider_deleted"}> · 已失效</Show>
            </div>
            <Show
              when={!cur().cache_only}
              fallback={
                <div class="kv">
                  <small class="muted">
                    {CLASS_LABELS[cur().provider_class] ?? "自定义 API"}不提供订阅额度，只显示缓存状态
                  </small>
                </div>
              }
            >
              <For
                each={ids() ?? []}
                fallback={
                  <div class="kv">
                    <small class="muted">尚未取得 {CLASS_LABELS[cur().provider_class] ?? cur().provider_id} 额度</small>
                  </div>
                }
              >
                {(id) => <BucketRows id={id} qb={props.buckets[id]} />}
              </For>
            </Show>
            <Show when={props.onRefresh && cur().provider_class === "agy"}>
              <div class="kv">
                <button type="button" class="btn-link" disabled={props.refreshing} onClick={() => props.onRefresh!()}>
                  {props.refreshing ? "正在读取…" : "刷新额度"}
                </button>
              </div>
            </Show>
            <Show when={others().length > 0}>
              <details class="quota-all">
                <summary>查看全部额度</summary>
                <For each={others()}>{(id) => <BucketRows id={id} qb={props.buckets[id]} />}</For>
              </details>
            </Show>
          </>
        )}
      </Show>
      <div class="pop-h">缓存</div>
      <div class="kv">
        <span>提示缓存剩余</span>
        <b
          class={`mono${cacheDisplay().tone === "ok" ? " ok-text" : cacheDisplay().tone === "warn" ? " warn-text" : " muted"}`}
        >
          {cacheDisplay().detailLabel}
        </b>
      </div>
      <div class="kv">
        <span class="wrap">{cacheKeepaliveText(props.cacheKeepalive, { turnRunning: props.turnRunning })}</span>
      </div>
      <Show when={!props.turnRunning && latestCacheKeepaliveText(props.cacheEvents ?? [])}>
        {(label) => (
          <div class="kv">
            <small class="muted wrap">{label()}</small>
          </div>
        )}
      </Show>
      <div class="pop-h">连接</div>
      <div class="kv">
        <span>服务端</span>
        <b>
          {connectionLabel(props.connection)}
          <Show when={props.deviceId}>
            {" "}
            · <span class="mono">{props.deviceId!.slice(0, 8)}</span>
          </Show>
        </b>
      </div>
    </div>
  );
}

/** 侧栏底部的额度条：只显示当前供应商那一项（自定义 API 只显示缓存），点开看明细 / One resident indicator for the current provider. */
export function QuotaIndicator(props: QuotaProps) {
  const ids = () => currentBucketIds(props);
  const worst = () => worstQuotaPercent((ids() ?? props.order).map((id) => props.buckets[id]));
  const showQuota = () => !props.current || !props.current.cache_only;
  const label = () => {
    const cur = props.current;
    if (!cur) return "额度";
    const first = cur.quota_bucket_ids.map((id) => props.buckets[id]?.label).find(Boolean);
    return first ?? CLASS_LABELS[cur.provider_class] ?? "额度";
  };
  const cacheDisplay = () =>
    formatCacheDisplay({
      cacheMs: props.cacheMs,
      turnRunning: props.turnRunning,
      cacheState: props.cacheState,
      cacheKeepalive: props.cacheKeepalive,
    });
  const cacheShort = () => cacheDisplay().shortLabel;
  return (
    <Popover
      ariaLabel="额度、缓存与连接详情"
      title="额度、缓存与连接"
      triggerClass="quota-pill"
      placement="top-start"
      width={320}
      label={
        <>
          <span class={`status-dot status-${props.connection}`} aria-label={connectionLabel(props.connection)} />
          <Show when={showQuota()}>
            <span>{label()}</span>
            <Show when={props.current?.provider_id === "chatgpt" && props.chatGptFast}>
              <small>Fast</small>
            </Show>
            <span class="meter" aria-hidden="true">
              <i style={{ width: `${worst() ?? 0}%` }} />
            </span>
            <span class="mono">{worst() === null ? "—" : `${Math.round(worst()!)}%`}</span>
            <span class="sep" aria-hidden="true" />
          </Show>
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
      <Popover
        ariaLabel="会话详情"
        title="会话详情"
        triggerClass="top-title as-button"
        placement="bottom-start"
        width={340}
        label={
          <>
            <span class="truncate">{props.title}</span>
            <Icon name="down" size={13} class="muted" />
          </>
        }
      >
        {() => (
          <div class="quota-details">
            <div class="pop-h">会话详情</div>
            <For each={props.details}>
              {([k, v]) => (
                <div class="kv">
                  <span>{k}</span>
                  <b class="kv-v wrap">{v}</b>
                </div>
              )}
            </For>
          </div>
        )}
      </Popover>
    </Show>
  );
}
