import { formatDuration } from "../../lib/format/time.ts";
import { stateLabel } from "../../lib/labels.ts";
import { isToolRunning, type ToolData } from "./toolCalls.ts";

/** A tool that did not report a state yet is at work. */
export const toolStateLabel = (state: unknown) => {
  const name = String(state ?? "running");
  return name === "running" ? "进行中" : stateLabel(name);
};

// Only the host receipt is authoritative. Scripts may return arbitrary look-alike JSON.
export function runCodeHint(tool: ToolData): string {
  if (tool.name !== "run_code" || (tool.state !== "completed" && tool.state !== "failed")) return "";
  const receipt = (tool.h_summary as ToolData | undefined)?.receipt as ToolData | undefined;
  if (!receipt) return "";
  const parts: string[] = [];
  for (const step of Array.isArray(receipt.steps) ? receipt.steps : []) {
    const name = step?.tool === "bash" ? "命令" : step?.tool === "verify_targets" ? "定向验证" : "";
    if (!name) continue;
    switch (step.status) {
      case "failed":
        parts.push(name + "曾失败" + (Number.isInteger(step.exit_code) ? `（退出码 ${step.exit_code}）` : ""));
        break;
      case "timed_out":
        parts.push(name + "曾超时");
        break;
      case "cancelled":
        parts.push(name + "曾取消");
        break;
      case "host_error":
        parts.push(name + "调用出错");
        break;
      case "no_match":
        parts.push(name + "未命中");
        break;
      case "incomplete":
        parts.push(name + "不完整");
        break;
      default:
        continue;
    }
    break;
  }
  if (receipt.preflight === "failed") parts.push("预检失败");
  const writes = receipt.applied_writes;
  if (
    (tool.state === "failed" || parts.length > 0) &&
    typeof writes === "number" &&
    Number.isSafeInteger(writes) &&
    writes > 0
  ) {
    parts.push(`已写入 ${writes} 次`);
  }
  if (receipt.preflight === "skipped") parts.push("预检已跳过");
  if (receipt.preflight === "not_run") parts.push("预检未运行");
  return parts.join(" · ");
}

export function subagentSummary(tool: Record<string, unknown>): string {
  const parts: string[] = [];
  if (typeof tool.tier === "string") parts.push(tool.tier);
  if (typeof tool.model === "string" && tool.model.length > 0) parts.push(tool.model);
  if (tool.automatic === true)
    parts.push(
      tool.trigger === "prefetch" || String(tool.trigger_reason ?? "").includes("预取") ? "预取调查" : "防滑坡",
    );
  return parts.join(" · ");
}

export function usageLabel(usage: unknown): string | null {
  if (!usage || typeof usage !== "object") return null;
  const u = usage as Record<string, unknown>;
  const input = typeof u.input_tokens === "number" ? u.input_tokens : null;
  const output = typeof u.output_tokens === "number" ? u.output_tokens : null;
  if (input === null && output === null) return null;
  return `用量：输入 ${input ?? 0} · 输出 ${output ?? 0} tokens`;
}

/** How long a call has been at work, or took. Empty while nothing says so. */
export function toolTime(tool: ToolData, now: number): string {
  const running = isToolRunning(tool);
  const began = running && typeof tool.started_at_ms === "number" ? tool.started_at_ms : undefined;
  if (began === undefined && typeof tool.duration_ms !== "number") return "";
  const ms = Math.max(Number(tool.duration_ms ?? 0), began === undefined ? 0 : now - began);
  return running && ms >= 60_000 ? `已 ${Math.floor(ms / 60_000)} 分钟` : formatDuration(ms);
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

/** A row shows no Markdown: bold text loses its markers. */
export const plainLine = (line: string) =>
  line
    .replace(/\*\*([^*]+?)\*\*/g, "$1")
    .replace(/\*\*/g, "")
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
