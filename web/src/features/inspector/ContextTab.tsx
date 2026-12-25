import { createMemo, For, Show } from "solid-js";
import { formatTokens } from "../../lib/format/tokens.ts";
import type { CacheKeepaliveStatus, ContextUsage, SessionView, TurnUsageSummary } from "../../types.ts";
import { cacheKeepaliveText } from "../usage/cacheKeepalive.ts";
import { contextRingInfo, type SessionWindow } from "../usage/contextUsage.ts";
import type { PromptCacheState } from "../usage/promptCache.ts";
import type { SystemHealthInfo } from "../usage/systemHealth.ts";
import { formatTurnUsage } from "../usage/turnUsage.ts";

/** How full the context window is, how long the prompt cache lives, and the health of the host. */
export function ContextTab(props: {
  session: SessionView | null;
  changedFiles: number;
  contextUsage: ContextUsage | null;
  currentWindow: SessionWindow;
  lastRunUsage?: TurnUsageSummary;
  isLiveRunUsage?: boolean;
  /** Whole-session totals behind the cache hit rate. */
  sessionUsage?: TurnUsageSummary | null;
  cacheState: PromptCacheState;
  cacheKeepalive?: CacheKeepaliveStatus | null;
  turnRunning: boolean;
  activeModelLabel?: string;
  /** Handoff thresholds from the machine settings. */
  handoffUrgePercent: number;
  handoffForcePercent: number;
  /** Missing when the server does not tell. */
  systemHealth?: SystemHealthInfo | null;
}) {
  const ctxInfo = createMemo(() => contextRingInfo(props.contextUsage));
  const ctxPct = createMemo(() => {
    const p = ctxInfo()?.percent;
    return typeof p === "number" && Number.isFinite(p) ? Math.min(100, Math.max(0, Math.round(p))) : 0;
  });
  const ctxTotal = createMemo(() => {
    const used = props.contextUsage?.context_tokens ?? null,
      limit = props.contextUsage?.context_window ?? null;
    if (used !== null) return `${formatTokens(used)} / ${limit ? formatTokens(limit) : "未知"} tokens`;
    return limit ? `上限 ${formatTokens(limit)} tokens` : "还没有用量数据";
  });
  const lastUsageFmt = createMemo(() => (props.lastRunUsage ? formatTurnUsage(props.lastRunUsage) : null));
  return (
    <>
      <div class="sec-head">
        <span>
          上下文用量 · 窗 {props.currentWindow.number}
          {props.currentWindow.fromStart ? "" : "+"}
        </span>
        <span class="mono" style={{ color: "var(--ac-text)" }}>
          {ctxInfo()?.percent !== null && ctxInfo()?.percent !== undefined ? `${ctxPct()}%` : "—"}
        </span>
      </div>

      <div class="panel-card">
        <div class="ctx-donut-row">
          <svg width="68" height="68" viewBox="0 0 36 36" class="ctx-donut" aria-hidden="true">
            <circle cx="18" cy="18" r="15" fill="none" stroke="var(--bg-elevated-2, var(--hover))" stroke-width="3.4" />
            <circle
              cx="18"
              cy="18"
              r="15"
              fill="none"
              stroke="var(--ac)"
              stroke-width="3.4"
              stroke-dasharray={`${Math.round((ctxPct() / 100) * 94.2)} 100`}
              stroke-linecap="round"
              transform="rotate(-90 18 18)"
            />
            <text x="18" y="20.5" text-anchor="middle" fill="var(--text)" font-size="7.5" font-weight="700">
              {ctxInfo()?.percent !== null && ctxInfo()?.percent !== undefined ? `${ctxPct()}%` : "—"}
            </text>
          </svg>
          <div class="ctx-donut-meta">
            <div class="ctx-donut-tok mono">{ctxTotal()}</div>
            <div class="muted">{`${props.handoffUrgePercent}% 软提醒 · ${props.handoffForcePercent}% 自动换窗`}</div>
            <Show when={props.sessionUsage}>
              {(u) => (
                <div class="ok-text">KV-Cache 命中率 {Math.round(u().cache_hit_rate * 1000) / 10}%（本会话累计）</div>
              )}
            </Show>
          </div>
        </div>

        <div class="kv-row">
          <span class="k">账本记录</span>
          <span class="v mono">{props.session?.ledgerNotes.length ?? 0} 条</span>
        </div>
        <div class="kv-row">
          <span class="k">变更文件</span>
          <span class="v mono">{props.changedFiles} 个</span>
        </div>
        <div class="kv-row">
          <span class="k">对话消息</span>
          <span class="v mono">{props.session?.messages.length ?? 0} 条</span>
        </div>
      </div>

      <div class="panel-card">
        <div class="sec-head">
          <span>保活与缓存守卫</span>
          <span
            class={`micro-badge${props.cacheState.tone === "ok" ? " ok" : props.cacheState.tone === "warn" ? " warn" : ""}`}
          >
            {props.cacheState.status === "active_turn"
              ? "运行维持"
              : props.cacheState.status === "warm"
                ? "热缓存"
                : props.cacheState.status === "expired"
                  ? "已过期"
                  : "待基线"}
          </span>
        </div>
        <div class="kv-row">
          <span class="k">提示缓存剩余</span>
          <span
            class={`v mono${props.cacheState.tone === "ok" ? " ok-text" : props.cacheState.tone === "warn" ? " warn-text" : " muted"}`}
            data-cache-remaining
          >
            {props.cacheState.detailLabel}
          </span>
        </div>
        <div class="kv-row">
          <span class="k">空闲前缀保活</span>
          <span class="v wrap" style={{ "text-align": "right", "font-size": "11.5px" }}>
            {cacheKeepaliveText(props.cacheKeepalive, { turnRunning: props.turnRunning })}
          </span>
        </div>
        <Show when={props.activeModelLabel}>
          <div class="kv-row">
            <span class="k">当前生效模型</span>
            <span class="v mono">{props.activeModelLabel}</span>
          </div>
        </Show>
        <Show when={lastUsageFmt()}>
          {(fmt) => (
            <div class="kv-row">
              <span class="k">{props.isLiveRunUsage ? "当前回合用量（实时）" : "最近回合用量"}</span>
              <span class="v mono" style={{ "font-size": "11.5px" }}>
                {fmt().text}
              </span>
            </div>
          )}
        </Show>
      </div>

      <Show when={props.systemHealth}>
        {(health) => (
          <div class="panel-card system-health-card">
            <div class="sec-head">
              <span>宿主运行与磁盘健康</span>
              <span class={`micro-badge${health().hotDeployReady ? " ok" : " warn"}`}>
                {health().hotDeployReady ? "热更新就绪" : "热更新等待"}
              </span>
            </div>
            <For each={health().volumes}>
              {(vol) => (
                <div class="kv-row">
                  <span class="k">{vol.label}</span>
                  <span
                    class={`v mono${vol.severity === "critical" ? " danger-text" : vol.severity === "warn" ? " warn-text" : ""}`}
                  >
                    剩余 {vol.freeLabel}
                    {vol.totalLabel ? ` / ${vol.totalLabel}` : ""}
                  </span>
                </div>
              )}
            </For>
            <Show when={health().dbLabel}>
              <div class="kv-row">
                <span class="k">SQLite · WAL</span>
                <span class="v mono">{health().dbLabel}</span>
              </div>
            </Show>
            <div class="kv-row">
              <span class="k">架构 · 提交</span>
              <span class="v mono">
                {health().schemaVersion ? `v${health().schemaVersion}` : "—"}
                {health().backendCommit ? ` · ${health().backendCommit!.slice(0, 8)}` : ""}
              </span>
            </div>
            <Show when={health().blockingReason}>
              {(reason) => (
                <div class="warn-text" style={{ "font-size": "11.5px" }}>
                  {reason()}
                </div>
              )}
            </Show>
          </div>
        )}
      </Show>
    </>
  );
}
