import type { HarnessRpcClient } from "./rpcCore.ts";

export interface SystemHealthVolumeRaw {
  label: string;
  role: string;
  path?: string;
  free_bytes: number;
  total_bytes: number;
  used_bytes?: number;
  used_percent?: number;
  status: "ok" | "warning" | "critical" | string;
}

export interface SystemHealthDisksRaw {
  warn_threshold_bytes?: number;
  fail_closed_threshold_bytes?: number;
  warning_below_threshold?: boolean;
  fail_closed?: boolean;
  volumes?: SystemHealthVolumeRaw[];
}

export interface SystemHealthDatabaseRaw {
  db_bytes?: number;
  wal_bytes?: number;
  shm_bytes?: number;
  schema_version?: number;
  read_pool_size?: number;
  rpc_read_slots_available?: number;
}

export interface SystemHealthResponse {
  ok: boolean;
  observed_at_ms?: number;
  backend_commit?: string | null;
  frontend_commit?: string | null;
  server_instance_id?: string | null;
  disks?: SystemHealthDisksRaw | null;
  database?: SystemHealthDatabaseRaw | null;
  hot_deploy_ready?: boolean;
  hot_draining?: boolean;
  hot_deploy_blockers?: string[];
  running_background_jobs?: number;
  running_daemons?: number;
  running_subagents?: number;
  active_turns?: number;
  active_sessions?: number;
}

export interface SystemHealthVolumeView {
  label: string;
  role: string;
  roleLabel: string;
  freeBytes: number;
  totalBytes: number;
  freeLabel: string;
  totalLabel: string;
  usedPercent: number | null;
  severity: "ok" | "warn" | "critical";
}

export interface SystemHealthInfo {
  ok: boolean;
  observedAtMs: number | null;
  backendCommit: string | null;
  frontendCommit: string | null;
  volumes: SystemHealthVolumeView[];
  warningBelowThreshold: boolean;
  failClosed: boolean;
  dbBytes: number | null;
  walBytes: number | null;
  dbLabel: string | null;
  schemaVersion: number | null;
  readPoolSize: number | null;
  rpcReadSlotsAvailable: number | null;
  hotDeployReady: boolean;
  hotDraining: boolean;
  hotDeployBlockers: string[];
  blockingReason: string | null;
  runningBackgroundJobs: number;
  runningDaemons: number;
  runningSubagents: number;
  activeTurns: number;
  activeSessions: number;
  /** Compact summary line for the sidebar dock. */
  dockSummary: string;
  dockSeverity: "ok" | "warn" | "critical";
}

export function formatBytes(bytes: number | null | undefined): string {
  if (typeof bytes !== "number" || !Number.isFinite(bytes) || bytes < 0) return "—";
  if (bytes >= 1024 ** 4) return `${(bytes / 1024 ** 4).toFixed(1)} TB`;
  if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(bytes >= 10 * 1024 ** 3 ? 1 : 2)} GB`;
  if (bytes >= 1024 ** 2) return `${(bytes / 1024 ** 2).toFixed(bytes >= 100 * 1024 ** 2 ? 0 : 1)} MB`;
  if (bytes >= 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${Math.round(bytes)} B`;
}

const ROLE_LABELS: Record<string, string> = {
  data: "数据盘",
  release: "程序盘",
  workspace: "工作区",
};

function formatRoleLabel(role: string): string {
  if (!role) return "磁盘";
  return role
    .split("+")
    .map((part) => ROLE_LABELS[part.trim()] ?? part.trim())
    .join(" / ");
}

function mapSeverity(status: string): "ok" | "warn" | "critical" {
  if (status === "critical") return "critical";
  if (status === "warning" || status === "warn") return "warn";
  return "ok";
}

export function normalizeSystemHealth(raw: SystemHealthResponse | null | undefined): SystemHealthInfo | null {
  if (!raw || typeof raw !== "object") return null;
  const rawVolumes = Array.isArray(raw.disks?.volumes) ? raw.disks!.volumes! : [];
  const volumes: SystemHealthVolumeView[] = rawVolumes.map((v) => {
    const freeBytes = typeof v.free_bytes === "number" && Number.isFinite(v.free_bytes) ? v.free_bytes : 0;
    const totalBytes = typeof v.total_bytes === "number" && Number.isFinite(v.total_bytes) ? v.total_bytes : 0;
    const pct =
      typeof v.used_percent === "number" && Number.isFinite(v.used_percent)
        ? Math.min(100, Math.max(0, Math.round(v.used_percent * 10) / 10))
        : totalBytes > 0
          ? Math.min(100, Math.max(0, Math.round(((totalBytes - freeBytes) / totalBytes) * 1000) / 10))
          : null;
    const roleLabel = formatRoleLabel(v.role ?? "");
    return {
      label: v.label ? `${v.label} (${roleLabel})` : roleLabel,
      role: v.role ?? "",
      roleLabel,
      freeBytes,
      totalBytes,
      freeLabel: formatBytes(freeBytes),
      totalLabel: totalBytes > 0 ? formatBytes(totalBytes) : "",
      usedPercent: pct,
      severity: mapSeverity(v.status),
    };
  });

  const warningBelowThreshold = Boolean(
    raw.disks?.warning_below_threshold || volumes.some((v) => v.severity === "warn"),
  );
  const failClosed = Boolean(raw.disks?.fail_closed || volumes.some((v) => v.severity === "critical"));
  const dbBytes = typeof raw.database?.db_bytes === "number" ? raw.database.db_bytes : null;
  const walBytes = typeof raw.database?.wal_bytes === "number" ? raw.database.wal_bytes : null;
  const dbLabel =
    dbBytes !== null ? `${formatBytes(dbBytes)}${walBytes !== null ? ` · WAL ${formatBytes(walBytes)}` : ""}` : null;
  const schemaVersion = typeof raw.database?.schema_version === "number" ? raw.database.schema_version : null;
  const readPoolSize = typeof raw.database?.read_pool_size === "number" ? raw.database.read_pool_size : null;
  const rpcReadSlotsAvailable =
    typeof raw.database?.rpc_read_slots_available === "number" ? raw.database.rpc_read_slots_available : null;

  const hotDeployBlockers = Array.isArray(raw.hot_deploy_blockers)
    ? raw.hot_deploy_blockers.filter((x): x is string => typeof x === "string" && x.trim().length > 0)
    : [];
  const hotDraining = Boolean(raw.hot_draining);
  const hotDeployReady = raw.hot_deploy_ready !== false && !hotDraining && hotDeployBlockers.length === 0;
  const blockingReason = hotDraining
    ? "服务正在热切换排空，稍后自动恢复"
    : hotDeployBlockers.length > 0
      ? `热更新等待：${hotDeployBlockers.join("、")}`
      : failClosed
        ? "磁盘剩余空间已触发保护阈值，请尽快清理空间"
        : warningBelowThreshold
          ? "磁盘剩余空间偏低，建议及时清理"
          : null;

  const dockSeverity: "ok" | "warn" | "critical" = failClosed
    ? "critical"
    : warningBelowThreshold || !hotDeployReady
      ? "warn"
      : "ok";

  const primaryVol = volumes[0];
  const volPart = primaryVol ? `${primaryVol.label.split(" ")[0]} 剩 ${primaryVol.freeLabel}` : "";
  const schemaPart = schemaVersion ? `v${schemaVersion}` : "";
  const hotPart = hotDeployReady ? "就绪" : hotDraining ? "切换中" : "等待中";
  const dockSummary = [volPart, schemaPart, hotPart].filter(Boolean).join(" · ") || "系统状态正常";

  return {
    ok: raw.ok !== false && !failClosed,
    observedAtMs: typeof raw.observed_at_ms === "number" ? raw.observed_at_ms : null,
    backendCommit: typeof raw.backend_commit === "string" && raw.backend_commit ? raw.backend_commit : null,
    frontendCommit: typeof raw.frontend_commit === "string" && raw.frontend_commit ? raw.frontend_commit : null,
    volumes,
    warningBelowThreshold,
    failClosed,
    dbBytes,
    walBytes,
    dbLabel,
    schemaVersion,
    readPoolSize,
    rpcReadSlotsAvailable,
    hotDeployReady,
    hotDraining,
    hotDeployBlockers,
    blockingReason,
    runningBackgroundJobs: Number(raw.running_background_jobs ?? 0) || 0,
    runningDaemons: Number(raw.running_daemons ?? 0) || 0,
    runningSubagents: Number(raw.running_subagents ?? 0) || 0,
    activeTurns: Number(raw.active_turns ?? 0) || 0,
    activeSessions: Number(raw.active_sessions ?? 0) || 0,
    dockSummary,
    dockSeverity,
  };
}

export function fetchSystemHealthRpc(client: Pick<HarnessRpcClient, "call">): Promise<SystemHealthResponse> {
  return client.call<SystemHealthResponse>("system.health", {});
}
