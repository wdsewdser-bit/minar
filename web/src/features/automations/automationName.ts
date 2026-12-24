import type { AutomationRecord } from "../../workbenchTypes.ts";

/** The name of a task on screen. Old servers gave some tasks an internal default name. */
export function displayAutomationName(a: Pick<AutomationRecord, "name" | "template">): string {
  const raw = (a.name ?? "").trim();
  if (!raw || /^(auto[\s_-]*make\.?fun|make\.?fun.*)$/i.test(raw)) return "定时自动化任务";
  return raw;
}
