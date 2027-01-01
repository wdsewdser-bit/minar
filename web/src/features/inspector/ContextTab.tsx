import { createMemo, For, Show } from "solid-js";
import { count, t } from "../../i18n/translate.ts";
import { formatTokens } from "../../lib/format/tokens.ts";
import type { CacheKeepaliveStatus, ContextUsage, LifetimeUsage, SessionView, TurnUsageSummary } from "../../types.ts";
import { cacheKeepaliveText } from "../usage/cacheKeepalive.ts";
import { contextRingInfo, type SessionWindow, tokenizerLabel } from "../usage/contextUsage.ts";
import type { PromptCacheState } from "../usage/promptCache.ts";
import { SessionLifetimeUsage } from "../usage/SessionLifetimeUsage.tsx";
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
  lifetimeUsage?: LifetimeUsage | null;
  lifetimeLoading?: boolean;
  refreshLifetime?: () => void;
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
    if (used !== null) return `${formatTokens(used)} / ${limit ? formatTokens(limit) : t("Unknown")} tokens`;
    return limit ? t("Limit {limit} tokens", { limit: formatTokens(limit) }) : t("No usage yet");
  });
  const lastUsageFmt = createMemo(() => (props.lastRunUsage ? formatTurnUsage(props.lastRunUsage) : null));
  return (
    <>
      <div class="sec-head">
        <span>
          {t("Context · window {window}", { window: props.currentWindow.number })}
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
            <Show
              when={
                props.contextUsage?.source === "local_estimated" &&
                tokenizerLabel(props.contextUsage.text_tokenizer_source)
              }
            >
              {(label) => <div class="muted">{label()}</div>}
            </Show>
            <div class="muted">
              {t("Reminder at {soft}% · new window at {force}%", {
                soft: props.handoffUrgePercent,
                force: props.handoffForcePercent,
              })}
            </div>
            <Show when={props.sessionUsage}>
              {(u) => (
                <div class="ok-text">
                  {t("Cache hit rate {percent}% (whole session)", {
                    percent: Math.round(u().cache_hit_rate * 1000) / 10,
                  })}
                </div>
              )}
            </Show>
          </div>
        </div>

        <div class="kv-row">
          <span class="k">{t("In the ledger")}</span>
          <span class="v mono">{count(props.session?.ledgerNotes.length ?? 0, "{n} entry", "{n} entries")}</span>
        </div>
        <div class="kv-row">
          <span class="k">{t("Changed files")}</span>
          <span class="v mono">{count(props.changedFiles, "{n} file", "{n} files")}</span>
        </div>
        <div class="kv-row">
          <span class="k">{t("Messages")}</span>
          <span class="v mono">{count(props.session?.messages.length ?? 0, "{n} message", "{n} messages")}</span>
        </div>
      </div>

      <SessionLifetimeUsage
        usage={props.lifetimeUsage}
        loading={props.lifetimeLoading}
        onRefresh={props.refreshLifetime}
      />
      <div class="panel-card">
        <div class="sec-head">
          <span>{t("Prompt cache")}</span>
          <span
            class={`micro-badge${props.cacheState.tone === "ok" ? " ok" : props.cacheState.tone === "warn" ? " warn" : ""}`}
          >
            {props.cacheState.status === "active_turn"
              ? t("Kept by the turn")
              : props.cacheState.status === "warm"
                ? t("Warm")
                : props.cacheState.status === "expired"
                  ? t("Expired")
                  : t("No baseline yet")}
          </span>
        </div>
        <div class="kv-row">
          <span class="k">{t("Cache time left")}</span>
          <span
            class={`v mono${props.cacheState.tone === "ok" ? " ok-text" : props.cacheState.tone === "warn" ? " warn-text" : " muted"}`}
            data-cache-remaining
          >
            {props.cacheState.detailLabel}
          </span>
        </div>
        <div class="kv-row">
          <span class="k">{t("Kept warm while idle")}</span>
          <span class="v wrap" style={{ "text-align": "right", "font-size": "11.5px" }}>
            {cacheKeepaliveText(props.cacheKeepalive, { turnRunning: props.turnRunning })}
          </span>
        </div>
        <Show when={props.activeModelLabel}>
          <div class="kv-row">
            <span class="k">{t("Model in use")}</span>
            <span class="v mono">{props.activeModelLabel}</span>
          </div>
        </Show>
        <Show when={lastUsageFmt()}>
          {(fmt) => (
            <div class="kv-row">
              <span class="k">
                {props.isLiveRunUsage ? t("Usage of this turn (live)") : t("Usage of the last turn")}
              </span>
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
              <span>{t("Server and disks")}</span>
              <span class={`micro-badge${health().hotDeployReady ? " ok" : " warn"}`}>
                {health().hotDeployReady ? t("Ready for a hot update") : t("Hot update waits")}
              </span>
            </div>
            <For each={health().volumes}>
              {(vol) => (
                <div class="kv-row">
                  <span class="k">{vol.label}</span>
                  <span
                    class={`v mono${vol.severity === "critical" ? " danger-text" : vol.severity === "warn" ? " warn-text" : ""}`}
                  >
                    {t("{free} free", { free: vol.freeLabel })}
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
              <span class="k">{t("Schema · commit")}</span>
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
