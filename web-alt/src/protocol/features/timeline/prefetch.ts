import { count, t } from "../../i18n/translate.ts";
import type { ToolData } from "./toolCalls.ts";
import { toolStateLabel } from "./toolText.ts";

/**
 * Labels of the known reason codes of a prefetch. An unknown code counts as skipped; the raw code is never
 * shown.
 */
export const PREFETCH_REASON_LABELS: Record<string, string> = {
  main_not_dearer: t("The main model costs no more than the subagent, so a prefetch saves nothing"),
  non_positive_net: t("Would probably save nothing"),
  positive_net: t("Will probably save money"),
  unknown_price: t("No prices known"),
  locating: t("Locating the code"),
  investigating: t("Searching, read only"),
  precise_local: t("Exact places found"),
  ranked_local: t("Likely places found"),
  subagent_disabled: t("The prefetch subagent is off"),
  no_evidence: t("No evidence was added"),
  agent_finished: t("Search finished, read only"),
  timeout: t("The prefetch took too long, the conversation goes on"),
  fallback: t("Left to the main model"),
  net_negative_auto_off: t("It cost more than it saved, so the decision API was switched off"),
  explicit_skip: t("No prefetch in this turn"),
  disabled: t("Prefetch is off"),
  no_source_workset: t("No source files to search"),
  classifier_failed: t("The prefetch decision failed"),
  slice_generation_failed: t("The places could not be worked out"),
  source_read_failed: t("The source could not be read"),
  slice_rejected: t("The places did not pass the check"),
  vision_failed: t("The picture could not be read"),
  vision_unsupported: t("The prefetch model takes no pictures"),
  not_needed: t("No prefetch needed"),
  evidence_ready: t("The evidence is ready"),
};

/** Why the prefetch did what it did. Raw reasons and unknown codes are shown as skipped. */
export function prefetchReasonLabel(data: Record<string, unknown> | undefined): string | null {
  const code = data?.reason_code ?? data?.reason;
  if (typeof code !== "string" || !code) return null;
  return PREFETCH_REASON_LABELS[code] ?? t("Skipped");
}

export const PATH_LABELS: Record<string, string> = {
  local: t("Search in the files"),
  subagent: t("Search by a subagent"),
  pass: t("Nothing added"),
  skipped: t("Skipped"),
  fallback: t("The main model goes on"),
};

const COST_SKIP_CODES = new Set(["main_not_dearer", "non_positive_net", "unknown_price"]);

const stagesFor = (tool: ToolData) =>
  ((tool.final as ToolData | undefined)?.stages ?? tool.stages) as ToolData | undefined;

const phaseMap = (tool: ToolData) => (tool.phases as Record<string, ToolData> | undefined) ?? {};

// Old events put a cost skip on the local phase. Treat it as an agent skip on replay.
function legacyCostSkip(tool: ToolData): ToolData | undefined {
  const local = phaseMap(tool).local;
  return local?.state === "skipped" && COST_SKIP_CODES.has(String(local.reason_code ?? local.reason))
    ? local
    : undefined;
}

const hitLabel = (hits: number) =>
  hits === 0 ? t("nothing found") : count(hits, "{n} place found", "{n} places found");

export function prefetchStages(tool: ToolData): { label: string; text: string }[] {
  const stages = stagesFor(tool),
    phases = phaseMap(tool),
    legacy = legacyCostSkip(tool);
  const rows: { label: string; text: string }[] = [];
  if (typeof stages?.exact_slices === "number" || legacy) {
    rows.push({
      label: t("Exact places"),
      text: hitLabel(typeof stages?.exact_slices === "number" ? stages.exact_slices : 0),
    });
  } else if (phases.exact || phases.local) {
    const p = phases.exact ?? phases.local;
    rows.push({
      label: t("Exact places"),
      text: [toolStateLabel(p.state), typeof p.duration_ms === "number" ? `${p.duration_ms} ms` : null]
        .filter(Boolean)
        .join(" · "),
    });
  }
  if (typeof stages?.ranked_slices === "number")
    rows.push({ label: t("Likely places"), text: hitLabel(stages.ranked_slices) });
  if (COST_SKIP_CODES.has(String(stages?.subagent_cost_reason))) {
    rows.push({
      label: t("Subagent"),
      text: t("skipped because of the cost ({reason})", { reason: String(stages!.subagent_cost_reason) }),
    });
  } else if (legacy) {
    rows.push({
      label: t("Subagent"),
      text: t("skipped because of the cost ({reason})", { reason: prefetchReasonLabel(legacy)! }),
    });
  } else if (phases.agent) {
    const p = phases.agent;
    rows.push({
      label: t("Subagent"),
      text: [
        toolStateLabel(p.state),
        prefetchReasonLabel(p),
        typeof p.duration_ms === "number" ? `${p.duration_ms} ms` : null,
      ]
        .filter(Boolean)
        .join(" · "),
    });
  }
  return rows;
}

/** The turn went on without a look into the code. */
function prefetchNotNeeded(tool: ToolData): boolean {
  const final = tool.final as ToolData | undefined;
  return (
    final?.action === "pass" &&
    !final.timeout &&
    typeof stagesFor(tool)?.exact_slices !== "number" &&
    !legacyCostSkip(tool) &&
    final.reason_code !== "no_evidence"
  );
}

/** Nothing was looked up or weighed and no model was asked, so there is nothing to tell. */
export const prefetchDidNothing = (tool: ToolData) =>
  tool.name === "prefetch" &&
  prefetchNotNeeded(tool) &&
  !(Number(tool.decision_api_ms) > 0) &&
  !tool.cost &&
  !tool.auto_off;

/** Authoritative outcome wins; phases only while running. */
export function prefetchSummary(tool: ToolData): string {
  const final = tool.final as ToolData | undefined;
  const ms =
    typeof tool.decision_api_ms === "number" && tool.decision_api_ms > 0
      ? t(" · decision {ms} ms", { ms: tool.decision_api_ms })
      : "";
  if (final) {
    const slices = Array.isArray(final.slices) ? final.slices.length : 0;
    if (final.timeout) return t("Took too long, the conversation goes on{time}", { time: ms });
    if (final.action === "prefetch")
      return (
        (slices ? count(slices, "{n} piece of code added", "{n} pieces of code added") : t("Evidence is ready")) + ms
      );
    if (final.action === "pass")
      return prefetchNotNeeded(tool)
        ? t("Not needed{time}", { time: ms })
        : t("No evidence was added{time}", { time: ms });
    return (prefetchReasonLabel(final) ?? t("Skipped")) + ms;
  }
  const stage = prefetchStages(tool).at(-1);
  return stage
    ? `${tool.phase === "agent" && tool.state === "running" ? t("Subagent is searching") : stage.label} · ${stage.text}`
    : t("Exact places · {state}", { state: toolStateLabel(tool.state) });
}
