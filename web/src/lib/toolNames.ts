import { t } from "../i18n/translate.ts";
export function toolDisplayName(name: string): string {
  // These names were persisted before the bridge/catalog agreed on a canonical name.
  const unwrapped = name.replace(/^(?:mcp_harness_|mcp__harness__)(?=mcp__)/, "");
  if (/^mcp__.+?__.+$/.test(unwrapped)) return unwrapped;
  const anode = /^mcp__anode_(.+)$/.exec(unwrapped);
  return anode ? `mcp__anode__${anode[1]}` : unwrapped;
}

/**
 * The short verb at the start of an activity row. Unknown tools share one word; the tooltip has their real
 * name.
 */
export function toolVerb(name: string): string {
  const shown = toolDisplayName(name).toLowerCase();
  if (shown.startsWith("mcp__")) return t("Tool");
  const base = shown.replace(/^.*[.:/]/, "");
  if (/(^|_)(read|view|cat|open)(_|$)/.test(base)) return t("Read");
  if (/(edit|patch|replace)/.test(base)) return t("Edit");
  if (/(write|create)/.test(base)) return t("Write");
  if (/(grep|glob|search|find)/.test(base) || /^(ls|list)(_|$)/.test(base)) return t("Search");
  if (/(fetch|browser|http|web)/.test(base)) return t("Web");
  if (/(bash|shell|exec|run|command|powershell|terminal)/.test(base)) return t("Shell");
  return t("Tool");
}
