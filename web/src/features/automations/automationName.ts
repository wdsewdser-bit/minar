import { t } from "../../i18n/translate.ts";
import type { AutomationRecord } from "../../rpc/wire.ts";

/** The name of a task on screen. Old servers gave some tasks an internal default name. */
export function displayAutomationName(a: Pick<AutomationRecord, "name" | "template">): string {
  const raw = (a.name ?? "").trim();
  if (!raw || /^(auto[\s_-]*make\.?fun|make\.?fun.*)$/i.test(raw)) return t("Scheduled automation");
  return raw;
}
