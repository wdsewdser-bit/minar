import { formatTokens } from "../../lib/format/tokens.ts";
import { compareSeq } from "../../lib/seq.ts";
import { canApplyContextUsage } from "../../state/selectors.ts";
import type { ContextUsage } from "../../types.ts";

export interface SessionWindow {
  number: number;
  fromStart: boolean;
  epoch?: string;
  detail?: string;
}

export function windowLabel(window: SessionWindow): string {
  const n = (window.fromStart ? "" : "至少") + "第 " + window.number + " 窗";
  return window.number === 1 ? n : n + " · 上次换窗：" + (window.detail || "上下文交接（未记录触发原因）");
}

export function selectContextUsage(
  live: ContextUsage | undefined,
  liveSeq: string | undefined,
  snapshot: { usage: ContextUsage; revision?: string } | null,
): ContextUsage | null | undefined {
  if (!snapshot) return live;
  if (snapshot.revision && (!liveSeq || compareSeq(snapshot.revision, liveSeq) >= 0)) return snapshot.usage;
  if (!live) return liveSeq && snapshot.revision ? undefined : snapshot.usage; // A later activation cleared the reading.
  if (!canApplyContextUsage(snapshot.usage, live)) return snapshot.usage;
  if (snapshot.revision) return live;
  return snapshot.usage.observed_at_ms > live.observed_at_ms ? snapshot.usage : live;
}

function windowSourceLabel(src?: ContextUsage["context_window_source"]): string {
  if (src === "model") return "（来自：模型设置）";
  if (src === "provider") return "（来自：供应商设置）";
  if (src === "global") return "（来自：全局默认）";
  return "";
}

export function contextRingInfo(
  u: ContextUsage | null | undefined,
): { percent: number | null; label: string; tone: "ok" | "warn" | "danger" | "unknown" } | null {
  if (!u) return null;
  const winSrc = windowSourceLabel(u.context_window_source);
  const clampNote =
    u.clamped && u.physical_window != null ? `（受模型上限 ${formatTokens(u.physical_window)} 限制）` : "";
  if (u.source === "none" || typeof u.context_tokens !== "number") {
    const win = u.context_window != null ? `，共 ${formatTokens(u.context_window)}${winSrc}${clampNote}` : "";
    return { percent: null, label: `上下文窗口：暂无数据${win}`, tone: "unknown" };
  }
  const est = u.source === "local_estimated" ? "（本地估算）" : "";
  if (u.context_window == null || u.used_percent == null) {
    return {
      percent: null,
      label: `上下文：已用约 ${formatTokens(u.context_tokens)} token，窗口大小未知${est}`,
      tone: "unknown",
    };
  }
  const used = Math.max(0, u.used_percent);
  const left = Math.max(0, 100 - Math.round(used));
  const label = `上下文窗口：已用 ${Math.round(used)}%（剩余 ${Math.round(left)}%），已用 ${formatTokens(u.context_tokens)} token，共 ${formatTokens(u.context_window)}${winSrc}${clampNote}${est}${used > 100 ? "；已超出窗口" : ""}`;
  return { percent: Math.min(100, used), label, tone: used >= 90 ? "danger" : used >= 70 ? "warn" : "ok" };
}
