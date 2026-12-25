import { serverText } from "../../i18n/serverText.ts";
import { t } from "../../i18n/translate.ts";
import type { ToolData } from "./toolCalls.ts";

const advice = (tool: ToolData) => tool.advice as ToolData | undefined;

function reason(tool: ToolData): string {
  if (String(tool.reason).startsWith("api_unavailable")) return t("API not available, back to the base tier");
  if (tool.reason === "downgrade_wait_cache_preserved")
    return t("waiting for a second vote for a lower tier, cache kept");
  if (tool.reason === "upgrade_only") return t("only goes up, cache kept");
  return tool.adopted ? serverText(String(advice(tool)?.reason ?? tool.reason)) : t("careful, tier kept");
}

/** What the automatic choice took for this turn, and why. */
export function AutoTierLine(props: { tool: ToolData }) {
  const choice = () =>
    advice(props.tool)?.mode === "effort"
      ? t("effort {effort}", { effort: String(props.tool.selected_effort) })
      : String(props.tool.selected);
  return (
    <p class="fold-line auto-tier">
      {t("Automatic · {choice} ({reason})", { choice: choice(), reason: reason(props.tool) })}
    </p>
  );
}
