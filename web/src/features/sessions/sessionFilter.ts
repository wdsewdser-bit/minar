import type { SessionView } from "../../types.ts";

export type SessionFilter = "active" | "archived" | "all";

/** 会话筛选与搜索：标题、工作区路径都参与匹配 / Filter by archive state, then match title or workspace. */
export function filterSessions(
  parts: { active: SessionView[]; archived: SessionView[] },
  filter: SessionFilter,
  query: string,
): SessionView[] {
  const base =
    filter === "active" ? parts.active : filter === "archived" ? parts.archived : [...parts.active, ...parts.archived];
  const q = query.trim().toLowerCase();
  if (!q) return base;
  return base.filter((s) =>
    [s.title, s.workspacePath ?? "", s.workspaceId ?? ""].some((field) => field.toLowerCase().includes(q)),
  );
}

/** 按最近活跃分组：今天 / 昨天 / 七天内 / 更早 / Group by last activity day. */
export function activityGroup(atMs: number | undefined, nowMs: number): string {
  if (!atMs) return "更早";
  const day = (ms: number) => {
    const d = new Date(ms);
    return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  };
  const diffDays = Math.round((day(nowMs) - day(atMs)) / 86_400_000);
  if (diffDays <= 0) return "今天";
  if (diffDays === 1) return "昨天";
  if (diffDays < 7) return "七天内";
  return "更早";
}
