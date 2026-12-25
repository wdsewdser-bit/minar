import { t } from "../../i18n/translate.ts";
import { formatBytes } from "../../lib/format/bytes.ts";
import type { SystemHealthResponse } from "../../rpc/wire.ts";

export interface SystemHealthVolumeView {
  label: string;
  freeLabel: string;
  totalLabel: string;
  usedPercent: number | null;
  severity: "ok" | "warn" | "critical";
}

const ROLE_LABELS: Record<string, string> = {
  data: t("Data"),
  release: t("Program"),
  workspace: t("Workspace"),
};

function formatRoleLabel(role: string): string {
  if (!role) return t("Disk");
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
    ? t("The server is changing to a new version and will be back in a moment")
    : hotDeployBlockers.length > 0
      ? t("The update is waiting for: {reasons}", { reasons: hotDeployBlockers.join(t(", ")) })
      : failClosed
        ? t("The disk is almost full, so nothing more is saved. Free some space now.")
        : warningBelowThreshold
          ? t("The disk is getting full. Free some space soon.")
          : null;

  const dockSeverity: "ok" | "warn" | "critical" = failClosed
    ? "critical"
    : warningBelowThreshold || !hotDeployReady
      ? "warn"
      : "ok";

  const primaryVol = volumes[0];
  const volPart = primaryVol
    ? t("{disk} {free} free", { disk: primaryVol.label.split(" ")[0], free: primaryVol.freeLabel })
    : "";
  const schemaPart = schemaVersion ? `v${schemaVersion}` : "";
  const hotPart = hotDeployReady ? t("Ready") : hotDraining ? t("Switching") : t("Waiting");
  const dockSummary = [volPart, schemaPart, hotPart].filter(Boolean).join(" · ") || t("The system is fine");

  return {
    backendCommit: typeof raw.backend_commit === "string" && raw.backend_commit ? raw.backend_commit : null,
    volumes,
    dbLabel,
    schemaVersion,
    readPoolSize,
    rpcReadSlotsAvailable,
    hotDeployReady,
    hotDraining,
    blockingReason,
    runningBackgroundJobs: Number(raw.running_background_jobs ?? 0) || 0,
    runningDaemons: Number(raw.running_daemons ?? 0) || 0,
    runningSubagents: Number(raw.running_subagents ?? 0) || 0,
    activeTurns: Number(raw.active_turns ?? 0) || 0,
    dockSummary,
    dockSeverity,
  };
}

export interface SystemHealthInfo {
  backendCommit: string | null;
  volumes: SystemHealthVolumeView[];
  dbLabel: string | null;
  schemaVersion: number | null;
  readPoolSize: number | null;
  rpcReadSlotsAvailable: number | null;
  hotDeployReady: boolean;
  hotDraining: boolean;
  blockingReason: string | null;
  runningBackgroundJobs: number;
  runningDaemons: number;
  runningSubagents: number;
  activeTurns: number;
  /** Compact summary line for the sidebar dock. */
  dockSummary: string;
  dockSeverity: "ok" | "warn" | "critical";
}
