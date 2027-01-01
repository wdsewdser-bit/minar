import { count, t } from "../../i18n/translate.ts";
import { formatDuration } from "../../lib/format/time.ts";
import { stateLabel } from "../../lib/labels.ts";
import { subagentThinkingText } from "../subagents/subagents.ts";
import { isToolRunning, type ToolData } from "./toolCalls.ts";

/** A tool that did not report a state yet is at work. */
export const toolStateLabel = (state: unknown) => {
  const name = String(state ?? "running");
  return name === "running" ? t("In progress") : stateLabel(name);
};

// Only the host receipt is authoritative. Scripts may return arbitrary look-alike JSON.
export function runCodeHint(tool: ToolData): string {
  if (tool.name !== "run_code" || (tool.state !== "completed" && tool.state !== "failed")) return "";
  const receipt = (tool.h_summary as ToolData | undefined)?.receipt as ToolData | undefined;
  if (!receipt) return "";
  const parts: string[] = [];
  for (const step of Array.isArray(receipt.steps) ? receipt.steps : []) {
    const name = step?.tool === "bash" ? t("Command") : step?.tool === "verify_targets" ? t("Check") : "";
    if (!name) continue;
    switch (step.status) {
      case "failed":
        parts.push(
          t("{name} failed{code}", {
            name,
            code: Number.isInteger(step.exit_code) ? t(" (exit code {code})", { code: step.exit_code }) : "",
          }),
        );
        break;
      case "timed_out":
        parts.push(t("{name} timed out", { name }));
        break;
      case "cancelled":
        parts.push(t("{name} was cancelled", { name }));
        break;
      case "host_error":
        parts.push(t("{name} could not be run", { name }));
        break;
      case "no_match":
        parts.push(t("{name} matched nothing", { name }));
        break;
      case "incomplete":
        parts.push(t("{name} is incomplete", { name }));
        break;
      default:
        continue;
    }
    break;
  }
  if (receipt.preflight === "failed") parts.push(t("Preflight failed"));
  const writes = receipt.applied_writes;
  if (
    (tool.state === "failed" || parts.length > 0) &&
    typeof writes === "number" &&
    Number.isSafeInteger(writes) &&
    writes > 0
  ) {
    parts.push(count(writes, "{n} write done", "{n} writes done"));
  }
  return parts.join(" · ");
}

export function subagentSummary(tool: Record<string, unknown>): string {
  const parts: string[] = [];
  if (typeof tool.tier === "string") parts.push(tool.tier);
  if (typeof tool.model === "string" && tool.model.length > 0) parts.push(tool.model);
  if (typeof tool.thinking === "string" && tool.thinking) parts.push(subagentThinkingText(tool.thinking));
  if (tool.automatic === true)
    parts.push(
      tool.trigger === "prefetch" || String(tool.trigger_reason ?? "").includes("预取")
        ? t("Prefetch search")
        : t("Help for the low tier"),
    );
  return parts.join(" · ");
}

export function usageLabel(usage: unknown): string | null {
  if (!usage || typeof usage !== "object") return null;
  const u = usage as Record<string, unknown>;
  const input = typeof u.input_tokens === "number" ? u.input_tokens : null;
  const output = typeof u.output_tokens === "number" ? u.output_tokens : null;
  if (input === null && output === null) return null;
  return t("Usage: input {input} · output {output} tokens", { input: input ?? 0, output: output ?? 0 });
}

/** How long a call has been at work, or took. Empty while nothing says so. */
export function toolTime(tool: ToolData, now: number): string {
  const running = isToolRunning(tool);
  const began = running && typeof tool.started_at_ms === "number" ? tool.started_at_ms : undefined;
  if (began === undefined && typeof tool.duration_ms !== "number") return "";
  const ms = Math.max(Number(tool.duration_ms ?? 0), began === undefined ? 0 : now - began);
  return running && ms >= 60_000 ? t("{n} min so far", { n: Math.floor(ms / 60_000) }) : formatDuration(ms);
}

/** The first line that is not blank, short enough for a row. */
export function firstLine(value: unknown): string {
  const line =
    String(value ?? "")
      .split(/\r?\n/)
      .map((l) => l.trim())
      .find(Boolean) ?? "";
  return line.length > 90 ? line.slice(0, 90) + "…" : line;
}

/** A row shows no Markdown: bold text and code lose their marks. What stands in code stays as it is. */
export const plainLine = (line: string) =>
  line
    .split(/(`[^`]+`)/)
    .map((part, i) => (i % 2 ? part.slice(1, -1) : part.replaceAll("**", "")))
    .join("")
    .trim();

export const RATIONALE_PREFIX = /^\s*操作说明\s*[:：]\s*/;

export const cleanRationale = (value: unknown): string => firstLine(value).replace(RATIONALE_PREFIX, "");

/** A call that waits for the user. */
export function isInteractiveTool(tool: ToolData): boolean {
  return (
    tool.state === "pending" || tool.skippable === true || tool.requires_action === true || tool.needs_input === true
  );
}

export function reportToolText(tool: ToolData): string {
  if (typeof tool.text === "string" && tool.text.trim()) return tool.text.trim();
  for (const field of [tool.arguments, tool.input]) {
    if (field && typeof field === "object" && !Array.isArray(field)) {
      const t = (field as ToolData).text;
      if (typeof t === "string" && t.trim()) return t.trim();
    }
  }
  return "";
}

export function reportToolImages(tool: ToolData): unknown[] | undefined {
  return Array.isArray(tool.images) ? tool.images : undefined;
}
