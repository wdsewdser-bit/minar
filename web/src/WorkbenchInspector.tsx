import { createEffect, createMemo, createSignal, For, type JSX, Show } from "solid-js";
import { type CacheKeepaliveStatus, cacheKeepaliveText } from "./cacheKeepaliveCore.ts";
import { InspectorTabs } from "./InspectorTabs.tsx";
import { contextRingInfo, formatTurnUsage, type SessionWindow } from "./turnCore.ts";
import type { ContextUsage, SessionView, TurnUsageSummary } from "./types.ts";
import { formatCacheDisplay, type PromptCacheState } from "./usageCore.ts";
import { displayAutomationName } from "./workbenchRpc.ts";
import type {
  AutomationInput,
  AutomationRecord,
  DaemonRecord,
  DiffFileSummary,
  JobRecord,
  WorkbenchTab,
} from "./workbenchTypes.ts";

export interface WorkbenchInspectorProps {
  open: boolean;
  docked: boolean;
  tab: WorkbenchTab;
  onTab: (tab: WorkbenchTab) => void;
  onClose: () => void;
  ready: boolean;
  session: SessionView | null;
  // Tab 1: Diff & 3-way revert
  diffFiles: DiffFileSummary[];
  onOpenRevertPreview?: () => void;
  revertPreviewAvailable: boolean;
  // Tab 2: Context & Cache
  contextUsage: ContextUsage | null;
  currentWindow: SessionWindow;
  lastRunUsage?: TurnUsageSummary;
  isLiveRunUsage?: boolean;
  /** Whole-session totals behind the cache hit rate. */
  sessionUsage?: TurnUsageSummary | null;
  cacheMs: number | null;
  cacheState?: PromptCacheState | null;
  cacheKeepalive?: CacheKeepaliveStatus | null;
  turnRunning: boolean;
  activeModelLabel?: string;
  /** Optional configurable handoff thresholds from machine settings. */
  handoffHintPercent?: number;
  handoffUrgePercent: number;
  handoffForcePercent: number;
  /** Optional real host telemetry from `system.health` RPC. */
  systemHealth?: import("./systemHealth.ts").SystemHealthInfo | null;
  // Tab 3: Jobs & Daemons & Subagents
  jobs: JobRecord[];
  daemons: DaemonRecord[];
  daemonLogs: { id: string; lines: string[] } | null;
  onCloseDaemonLogs: () => void;
  jobsLoading: boolean;
  jobsError?: string;
  onRefreshJobs: () => void;
  canCancelJob: boolean;
  onCancelJob: (jobId: string) => void;
  canControlDaemon: boolean;
  onControlDaemon: (daemon: DaemonRecord, action: "start" | "stop" | "restart" | "logs") => void;
  subagentCount: number;
  runningSubagents: number;
  subagentView: JSX.Element;
  showingAgentDetail?: boolean;
  agentDetailTitle?: string;
  onBackFromAgentDetail?: () => void;
  // Tab 4: Ledger & Pin
  ledgerCount: number;
  canUpdateLedger: boolean;
  onAddLedgerNote: (kind: string, content: string, isPinned?: boolean) => Promise<boolean>;
  ledgerView: JSX.Element;
  // Tab 5: Workflow Automations
  automations: AutomationRecord[];
  autoLoading: boolean;
  autoError?: string;
  canSaveAutomation: boolean;
  canDeleteAutomation: boolean;
  canRunAutomation: boolean;
  onRefreshAutomations: () => void;
  onSaveAutomation: (input: AutomationInput) => Promise<boolean>;
  onDeleteAutomation: (id: string) => void;
  onRunAutomation: (id: string) => void;
  onOpenAutomationSettings: () => void;
  busyAction: string;
}

const kNum = (n: number) =>
  n >= 1_000_000
    ? `${(n / 1_000_000).toFixed(1)}M`
    : n >= 1000
      ? `${(n / 1000).toFixed(n >= 100_000 ? 0 : 1)}k`
      : String(n);

const scheduleLabel = (a: AutomationRecord) => {
  if (a.schedule.kind === "hourly") return "每小时整点";
  if (a.schedule.kind === "interval") return `每 ${a.schedule.minutes ?? 60} 分钟`;
  if (a.schedule.kind === "cron") return `Cron: ${a.schedule.expr ?? "0 * * * *"}`;
  return "手动触发";
};

export function WorkbenchInspector(props: WorkbenchInspectorProps) {
  const [selectedFile, setSelectedFile] = createSignal<string>("");
  const [addingNote, setAddingNote] = createSignal(false);
  const [noteKind, setNoteKind] = createSignal("constraint");
  const [noteText, setNoteText] = createSignal("");
  const [notePin, setNotePin] = createSignal(true);
  const [addingAuto, setAddingAuto] = createSignal(false);
  const [autoName, setAutoName] = createSignal("");
  const [autoScheduleKind, setAutoScheduleKind] = createSignal<"hourly" | "interval" | "cron" | "manual">("hourly");
  const [autoMinutes, setAutoMinutes] = createSignal("60");
  const [autoExpr, setAutoExpr] = createSignal("0 * * * *");
  const [autoLimit, setAutoLimit] = createSignal("2");
  const [autoRoot, setAutoRoot] = createSignal("");
  const [autoPrompt, setAutoPrompt] = createSignal("");

  createEffect(() => {
    const files = props.diffFiles;
    if (!files.length) {
      setSelectedFile("");
    } else if (!files.some((f) => f.path === selectedFile())) {
      setSelectedFile(files[0].path);
    }
  });

  const activeFile = createMemo(() => props.diffFiles.find((f) => f.path === selectedFile()) ?? props.diffFiles[0]);

  const runningJobCount = createMemo(
    () => props.jobs.filter((j) => j.state === "running" || j.state === "queued").length,
  );

  const ctxInfo = createMemo(() => contextRingInfo(props.contextUsage));
  const ctxPct = createMemo(() => {
    const p = ctxInfo()?.percent;
    return typeof p === "number" && Number.isFinite(p) ? Math.min(100, Math.max(0, Math.round(p))) : 0;
  });
  const ctxTotal = createMemo(() => {
    const used = props.contextUsage?.context_tokens ?? null,
      limit = props.contextUsage?.context_window ?? null;
    if (used !== null) return `${kNum(used)} / ${limit ? kNum(limit) : "未知"} tokens`;
    return limit ? `上限 ${kNum(limit)} tokens` : "还没有用量数据";
  });
  const lastUsageFmt = createMemo(() => (props.lastRunUsage ? formatTurnUsage(props.lastRunUsage) : null));
  const cacheDisplay = createMemo(() =>
    formatCacheDisplay({
      cacheMs: props.cacheMs,
      turnRunning: props.turnRunning,
      cacheState: props.cacheState,
      cacheKeepalive: props.cacheKeepalive,
    }),
  );
  const revertState = () =>
    !props.revertPreviewAvailable ? "当前服务不支持" : props.session?.checkpoints.length ? "就绪" : "还没有检查点";

  const submitNote = async (e: Event) => {
    e.preventDefault();
    if (!noteText().trim()) return;
    const ok = await props.onAddLedgerNote(noteKind(), noteText(), notePin());
    if (ok) {
      setNoteText("");
      setAddingNote(false);
    }
  };

  const submitAuto = async (e: Event) => {
    e.preventDefault();
    if (!autoName().trim() || !autoPrompt().trim()) return;
    const kind = autoScheduleKind();
    const ok = await props.onSaveAutomation({
      name: autoName().trim(),
      template: "generic",
      enabled: true,
      schedule: {
        kind,
        ...(kind === "interval" ? { minutes: Math.max(1, Number(autoMinutes()) || 60) } : {}),
        ...(kind === "cron" ? { expr: autoExpr().trim() || "0 * * * *" } : {}),
      },
      concurrency_limit: Math.max(1, Math.min(10, Number(autoLimit()) || 2)),
      workspace_root: autoRoot().trim() || props.session?.workspacePath || null,
      prompt_template: autoPrompt().trim(),
      completion_markers: [],
    });
    if (ok) {
      setAutoName("");
      setAutoPrompt("");
      setAddingAuto(false);
    }
  };

  const tabCounts = () => ({
    diff: props.diffFiles.length,
    jobs: runningJobCount(),
    agents: props.runningSubagents || props.subagentCount,
    ledger: props.ledgerCount,
    auto: props.automations.filter((a) => a.enabled).length,
  });

  return (
    <Show when={props.open}>
      <>
        <Show when={!props.docked}>
          <div class="panel-scrim" aria-hidden="true" onClick={props.onClose} />
        </Show>
        <aside class={`wb-inspector${props.docked ? " docked" : " drawer"}`} aria-label="工作台检查器">
          <InspectorTabs active={props.tab} counts={tabCounts()} onTab={props.onTab} onClose={props.onClose} />

          <div class="insp-body" role="tabpanel">
            {/* ==================== TAB 1: DIFF & 3-WAY REVERT ==================== */}
            <Show when={props.tab === "diff"}>
              <div class="sec-head">
                <span>BLAKE3 文件快照 ({props.diffFiles.length})</span>
                <Show when={props.onOpenRevertPreview}>
                  <button type="button" class="usage-link warn" onClick={() => props.onOpenRevertPreview?.()}>
                    三向回退预览
                  </button>
                </Show>
              </div>

              <Show
                when={props.diffFiles.length > 0}
                fallback={
                  <div class="panel-card">
                    <div class="muted" style={{ "font-size": "12.5px" }}>
                      当前会话尚未产生文件修改快照。助手使用 <code>edit</code> / <code>write</code>{" "}
                      修改文件后，这里会自动展示变更列表与统一 Diff。
                    </div>
                  </div>
                }
              >
                <div class="panel-card file-list-card">
                  <For each={props.diffFiles}>
                    {(file) => (
                      <button
                        type="button"
                        class={`file-row${activeFile()?.path === file.path ? " active" : ""}`}
                        onClick={() => setSelectedFile(file.path)}
                      >
                        <span class="mono truncate" title={file.path}>
                          {file.path}
                        </span>
                        <span class="mono diff-stat">
                          <span class="diff-add-num">+{file.add}</span>
                          <span class="diff-del-num">-{file.del}</span>
                        </span>
                      </button>
                    )}
                  </For>
                </div>

                <Show when={activeFile()}>
                  {(cur) => (
                    <div class="diff-box mono">
                      <div class="diff-head">
                        <span class="truncate" title={cur().path}>
                          {cur().path}
                        </span>
                        <span>{cur().rev ? `rev ${cur().rev}` : (cur().status ?? "modified")}</span>
                      </div>
                      <Show
                        when={cur().lines.length > 0}
                        fallback={
                          <div class="diff-empty">
                            已记录变更（+{cur().add} / -{cur().del} 行）
                          </div>
                        }
                      >
                        <div class="diff-lines">
                          <For each={cur().lines}>
                            {(line) => (
                              <div class={`diff-line ${line.kind}`}>
                                <span class="diff-ln">{line.lineNo}</span>
                                <span>{line.kind === "add" ? "+" : line.kind === "del" ? "-" : " "}</span>
                                <span>{line.text}</span>
                              </div>
                            )}
                          </For>
                        </div>
                      </Show>
                    </div>
                  )}
                </Show>
              </Show>

              <div class="panel-card">
                <div class="sec-head">
                  <span>三向回退安全状态</span>
                  <span class={`micro-badge${revertState() === "就绪" ? " ok" : ""}`}>{revertState()}</span>
                </div>
                <div class="kv-row">
                  <span class="k">已密封检查点</span>
                  <span class="v mono">{props.session?.checkpoints.length ?? 0}</span>
                </div>
                <div class="kv-row">
                  <span class="k">最近检查点</span>
                  <span class="v mono">{props.session?.checkpoints.at(-1)?.slice(0, 14) ?? "—"}</span>
                </div>
                <div class="kv-row">
                  <span class="k">工作区路径</span>
                  <span class="v mono truncate" title={props.session?.workspacePath ?? props.session?.workspaceId}>
                    {props.session?.workspacePath ?? props.session?.workspaceId ?? "default"}
                  </span>
                </div>
              </div>
            </Show>

            {/* ==================== TAB 2: CONTEXT & CACHE ==================== */}
            <Show when={props.tab === "context"}>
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
                    <circle
                      cx="18"
                      cy="18"
                      r="15"
                      fill="none"
                      stroke="var(--bg-elevated-2, var(--hover))"
                      stroke-width="3.4"
                    />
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
                        <div class="ok-text">
                          KV-Cache 命中率 {Math.round(u().cache_hit_rate * 1000) / 10}%（本会话累计）
                        </div>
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
                  <span class="v mono">{props.diffFiles.length} 个</span>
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
                    class={`micro-badge${cacheDisplay().tone === "ok" ? " ok" : cacheDisplay().tone === "warn" ? " warn" : ""}`}
                  >
                    {cacheDisplay().status === "active_turn"
                      ? "运行维持"
                      : cacheDisplay().status === "warm"
                        ? "热缓存"
                        : cacheDisplay().status === "expired"
                          ? "已过期"
                          : "待基线"}
                  </span>
                </div>
                <div class="kv-row">
                  <span class="k">提示缓存剩余</span>
                  <span
                    class={`v mono${cacheDisplay().tone === "ok" ? " ok-text" : cacheDisplay().tone === "warn" ? " warn-text" : " muted"}`}
                    data-cache-remaining
                  >
                    {cacheDisplay().detailLabel}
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
            </Show>

            {/* ==================== TAB 3: JOBS & DAEMONS ==================== */}
            <Show when={props.tab === "jobs"}>
              <div class="sec-head">
                <span>后台作业 & 守护进程</span>
                <button
                  type="button"
                  class="usage-link"
                  disabled={props.jobsLoading || !props.ready}
                  onClick={props.onRefreshJobs}
                >
                  {props.jobsLoading ? "刷新中…" : "刷新"}
                </button>
              </div>

              <Show when={props.jobsError}>
                <p class="inline-note" role="alert">
                  作业列表读取失败：{props.jobsError}
                </p>
              </Show>
              <Show
                when={props.jobs.length > 0 || props.daemons.length > 0}
                fallback={
                  <Show when={!props.jobsError}>
                    <div class="panel-card">
                      <div class="muted" style={{ "font-size": "12px" }}>
                        当前没有运行中或托管的后台作业与守护进程。
                      </div>
                    </div>
                  </Show>
                }
              >
                <For each={props.jobs}>
                  {(job) => {
                    const active = () => job.state === "running" || job.state === "queued";
                    return (
                      <div class="panel-card">
                        <div class="kv-row">
                          <span class="k" style={{ color: "var(--text)", "font-weight": 600 }}>
                            <span class={`s-dot${active() ? " run-dot dot-live" : ""}`} />
                            <span>{job.kind}</span>
                          </span>
                          <span class={`micro-badge${active() ? " accent" : job.state === "failed" ? " warn" : ""}`}>
                            {job.state}
                          </span>
                        </div>
                        <Show when={job.command || job.summary}>
                          <div class="mono job-cmd">{job.command ?? job.summary}</div>
                        </Show>
                        <div class="kv-row">
                          <span class="mono muted" style={{ "font-size": "11px" }}>
                            {job.job_id.slice(0, 14)}
                          </span>
                          <Show when={active() && props.canCancelJob}>
                            <button
                              type="button"
                              class="op-link danger"
                              disabled={props.busyAction === `job:${job.job_id}`}
                              onClick={() => props.onCancelJob(job.job_id)}
                            >
                              停止
                            </button>
                          </Show>
                        </div>
                      </div>
                    );
                  }}
                </For>

                <For each={props.daemons}>
                  {(dm) => (
                    <div class="panel-card">
                      <div class="kv-row">
                        <span class="k" style={{ color: "var(--text)", "font-weight": 600 }}>
                          <span class={`s-dot${dm.state === "running" ? " run-dot dot-live" : ""}`} />
                          <span>daemon · {dm.daemon_id}</span>
                        </span>
                        <span class="micro-badge ok">
                          {dm.state}
                          {dm.port ? ` :${dm.port}` : ""}
                        </span>
                      </div>
                      <div class="mono job-cmd">{dm.cmd}</div>
                      <Show when={props.canControlDaemon}>
                        <div class="daemon-ops">
                          <button type="button" class="op-link" onClick={() => props.onControlDaemon(dm, "logs")}>
                            日志
                          </button>
                          <button type="button" class="op-link" onClick={() => props.onControlDaemon(dm, "restart")}>
                            重启
                          </button>
                          <button
                            type="button"
                            class="op-link danger"
                            onClick={() => props.onControlDaemon(dm, dm.state === "running" ? "stop" : "start")}
                          >
                            {dm.state === "running" ? "停止" : "启动"}
                          </button>
                        </div>
                      </Show>
                    </div>
                  )}
                </For>
              </Show>

              <Show when={props.daemonLogs}>
                {(logs) => (
                  <div class="panel-card">
                    <div class="sec-head">
                      <span class="mono">日志 · {logs().id}</span>
                      <button type="button" class="op-link" onClick={props.onCloseDaemonLogs}>
                        关闭
                      </button>
                    </div>
                    <pre class="trace-pre mono">{logs().lines.join("\n") || "(无输出)"}</pre>
                  </div>
                )}
              </Show>
            </Show>

            {/* ==================== TAB 3b: SUBAGENTS & TEAM ==================== */}
            <Show when={props.tab === "agents"}>
              <Show
                when={!props.showingAgentDetail}
                fallback={
                  <div class="insp-agent-detail">
                    <div class="sec-head">
                      <button type="button" class="usage-link" onClick={props.onBackFromAgentDetail}>
                        ← 返回子代理列表
                      </button>
                      <span class="truncate" style={{ "font-weight": 600 }}>
                        {props.agentDetailTitle || "子代理详情"}
                      </span>
                    </div>
                    {props.subagentView}
                  </div>
                }
              >
                <div class="sec-head">
                  <span>子代理与团队树</span>
                  <span class="mono">{props.subagentCount}</span>
                </div>
                <div class="insp-subagents-host">{props.subagentView}</div>
              </Show>
            </Show>

            {/* ==================== TAB 4: LEDGER & PIN ==================== */}
            <Show when={props.tab === "ledger"}>
              <div class="sec-head">
                <span>记忆账本 & Pin（跨换窗）</span>
                <Show when={props.canUpdateLedger}>
                  <button type="button" class="usage-link" onClick={() => setAddingNote((v) => !v)}>
                    {addingNote() ? "收起" : "+ 新增约束"}
                  </button>
                </Show>
              </div>

              <Show when={addingNote() && props.canUpdateLedger}>
                <form class="panel-card insp-form" onSubmit={(e) => void submitNote(e)}>
                  <div class="insp-form-row">
                    <select
                      aria-label="记录类型"
                      value={noteKind()}
                      onChange={(e) => setNoteKind(e.currentTarget.value)}
                    >
                      <option value="constraint">约束 (constraint)</option>
                      <option value="progress">进展 (progress)</option>
                      <option value="decision">决策 (decision)</option>
                      <option value="reasoning">推理 (reasoning)</option>
                    </select>
                    <label class="inline-check">
                      <input
                        type="checkbox"
                        checked={notePin()}
                        onChange={(e) => setNotePin(e.currentTarget.checked)}
                      />
                      <span>钉住</span>
                    </label>
                  </div>
                  <textarea
                    rows={2}
                    placeholder="输入需要跨上下文换窗保留的约束、目标或结论…"
                    value={noteText()}
                    onInput={(e) => setNoteText(e.currentTarget.value)}
                  />
                  <div class="insp-form-actions">
                    <button type="button" class="btn-secondary btn-sm" onClick={() => setAddingNote(false)}>
                      取消
                    </button>
                    <button
                      type="submit"
                      class="btn-primary btn-sm"
                      disabled={!noteText().trim() || props.busyAction === "ledger:add"}
                    >
                      保存记录
                    </button>
                  </div>
                </form>
              </Show>

              <div class="insp-ledger-host">{props.ledgerView}</div>
            </Show>

            {/* ==================== TAB 5: WORKFLOW AUTOMATIONS ==================== */}
            <Show when={props.tab === "auto"}>
              <div class="sec-head">
                <span>定时自动化</span>
                <div style={{ display: "flex", gap: "8px", "align-items": "center" }}>
                  <Show when={props.canSaveAutomation}>
                    <button type="button" class="usage-link" onClick={() => setAddingAuto((v) => !v)}>
                      {addingAuto() ? "收起" : "+ 新建"}
                    </button>
                  </Show>
                  <button type="button" class="op-link" onClick={props.onOpenAutomationSettings}>
                    设置
                  </button>
                </div>
              </div>

              <div class="muted" style={{ "font-size": "12px", "line-height": 1.55 }}>
                定时运行 · 并发上限 · 独立模型覆盖 · 完成后自动归档。
              </div>

              <Show when={addingAuto() && props.canSaveAutomation}>
                <form class="panel-card insp-form" onSubmit={(e) => void submitAuto(e)}>
                  <input
                    type="text"
                    placeholder="工作流名称（如 夜间回归巡检）"
                    value={autoName()}
                    onInput={(e) => setAutoName(e.currentTarget.value)}
                  />
                  <div class="insp-form-row">
                    <select
                      aria-label="调度类型"
                      value={autoScheduleKind()}
                      onChange={(e) =>
                        setAutoScheduleKind(e.currentTarget.value as "hourly" | "interval" | "cron" | "manual")
                      }
                    >
                      <option value="hourly">每小时整点</option>
                      <option value="interval">固定间隔(分)</option>
                      <option value="cron">Cron 表达式</option>
                      <option value="manual">仅手动运行</option>
                    </select>
                    <Show when={autoScheduleKind() === "interval"}>
                      <input
                        type="number"
                        min="1"
                        style={{ width: "76px" }}
                        value={autoMinutes()}
                        onInput={(e) => setAutoMinutes(e.currentTarget.value)}
                      />
                    </Show>
                    <Show when={autoScheduleKind() === "cron"}>
                      <input
                        type="text"
                        placeholder="0 3 * * *"
                        value={autoExpr()}
                        onInput={(e) => setAutoExpr(e.currentTarget.value)}
                      />
                    </Show>
                    <input
                      type="number"
                      min="1"
                      max="10"
                      style={{ width: "64px" }}
                      title="并发上限"
                      value={autoLimit()}
                      onInput={(e) => setAutoLimit(e.currentTarget.value)}
                    />
                  </div>
                  <input
                    type="text"
                    placeholder="工作目录（留空沿用当前工作区）"
                    value={autoRoot()}
                    onInput={(e) => setAutoRoot(e.currentTarget.value)}
                  />
                  <textarea
                    rows={3}
                    placeholder="提示词模板（触发时自动创建会话并发送）"
                    value={autoPrompt()}
                    onInput={(e) => setAutoPrompt(e.currentTarget.value)}
                  />
                  <div class="insp-form-actions">
                    <button type="button" class="btn-secondary btn-sm" onClick={() => setAddingAuto(false)}>
                      取消
                    </button>
                    <button
                      type="submit"
                      class="btn-primary btn-sm"
                      disabled={!autoName().trim() || !autoPrompt().trim()}
                    >
                      保存模板
                    </button>
                  </div>
                </form>
              </Show>

              <Show when={props.autoError}>
                <p class="inline-note" role="alert">
                  自动化任务读取失败：{props.autoError}
                </p>
              </Show>
              <Show
                when={props.automations.length > 0}
                fallback={
                  <Show when={!props.autoError}>
                    <div class="panel-card">
                      <div class="muted" style={{ "font-size": "12px" }}>
                        {props.autoLoading ? "正在加载自动化任务…" : "暂无自动化工作流模板。"}
                      </div>
                    </div>
                  </Show>
                }
              >
                <For each={props.automations}>
                  {(auto) => (
                    <div class="panel-card">
                      <div class="kv-row">
                        <span style={{ "font-weight": 600, "font-size": "12.5px" }}>{displayAutomationName(auto)}</span>
                        <button
                          type="button"
                          role="switch"
                          aria-checked={auto.enabled}
                          aria-label={`切换 ${displayAutomationName(auto)}`}
                          class={`toggle-sw${auto.enabled ? " on" : ""}`}
                          disabled={!props.canSaveAutomation}
                          onClick={() => void props.onSaveAutomation({ ...auto, enabled: !auto.enabled })}
                        >
                          <i />
                        </button>
                      </div>
                      <div class="muted" style={{ "font-size": "12px" }}>
                        {scheduleLabel(auto)} · 并发 {auto.concurrency_limit}
                      </div>
                      <Show when={auto.main_model || auto.workspace_root}>
                        <div class="mono muted" style={{ "font-size": "11px" }}>
                          {auto.main_model ? `模型 ${auto.main_model}` : auto.workspace_root}
                        </div>
                      </Show>
                      <Show when={auto.status?.last_error}>
                        <div class="warn-text" style={{ "font-size": "11.5px" }}>
                          {auto.status!.last_error}
                        </div>
                      </Show>
                      <div class="kv-row">
                        <span class="mono muted" style={{ "font-size": "11px" }}>
                          {auto.status?.running ? `运行中 ${auto.status.running}` : auto.enabled ? "已开启" : "未开启"}
                        </span>
                        <div style={{ display: "flex", gap: "8px" }}>
                          <Show when={props.canRunAutomation}>
                            <button
                              type="button"
                              class="usage-link"
                              disabled={props.busyAction === `auto:run:${auto.id}`}
                              onClick={() => props.onRunAutomation(auto.id)}
                            >
                              ▶ 运行
                            </button>
                          </Show>
                          <Show when={props.canDeleteAutomation}>
                            <button
                              type="button"
                              class="op-link danger"
                              onClick={() => props.onDeleteAutomation(auto.id)}
                            >
                              删除
                            </button>
                          </Show>
                        </div>
                      </div>
                    </div>
                  )}
                </For>
              </Show>
            </Show>
          </div>
        </aside>
      </>
    </Show>
  );
}
