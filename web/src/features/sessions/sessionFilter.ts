import { shortWorkspaceLabel } from "../../state/selectors.ts";
import type { SessionView } from "../../types.ts";

export type SessionFilter = "active" | "archived" | "all";

export const isAutomated = (s: SessionView) => s.origin === "auto_makefun" || s.origin === "automation";

/** The name of the project folder, or nothing for a session in the default folder. */
export const projectName = (s: SessionView | undefined) =>
  s?.workspaceId && s.workspaceId !== "default" ? shortWorkspaceLabel(s.workspacePath ?? s.workspaceId) : undefined;

/** Filter by archive state, then match title or workspace. */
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

/** The heading of a session by the day it was last active. */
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
