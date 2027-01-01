import { t } from "../../i18n/translate.ts";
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
  const n = window.fromStart
    ? t("This is window {number}", { number: window.number })
    : t("This is at least window {number}", { number: window.number });
  return window.number === 1
    ? n
    : t("{window} · last new window: {reason}", {
        window: n,
        reason: window.detail || t("context handed over, the reason was not recorded"),
      });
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
  if (src === "model") return t(" (from the settings of the model)");
  if (src === "provider") return t(" (from the settings of the provider)");
  if (src === "global") return t(" (from the general default)");
  return "";
}

export function tokenizerLabel(source?: ContextUsage["text_tokenizer_source"]): string {
  switch (source) {
    case "open_ai_mapped":
      return t("OpenAI tokenizer (text estimate)");
    case "open_ai_proxy":
      return t("OpenAI tokenizer (unverified model mapping)");
    case "gemma3_mapped":
      return t("Google tokenizer (text estimate)");
    case "gemma3_proxy":
      return t("Google Gemma 3 tokenizer (unverified model mapping)");
    case "claude_reconstructed":
      return t("Claude reconstructed tokenizer (text estimate)");
    case "heuristic":
      return t("Heuristic estimate (no verified local tokenizer)");
    default:
      return "";
  }
}

export function contextRingInfo(
  u: ContextUsage | null | undefined,
): { percent: number | null; label: string; tone: "ok" | "warn" | "danger" | "unknown" } | null {
  if (!u) return null;
  const winSrc = windowSourceLabel(u.context_window_source);
  const clampNote =
    u.clamped && u.physical_window != null
      ? t(" (limited to {limit} by the model)", { limit: formatTokens(u.physical_window) })
      : "";
  if (u.source === "none" || typeof u.context_tokens !== "number") {
    const win =
      u.context_window != null
        ? t(", {total} tokens in all{source}{limit}", {
            total: formatTokens(u.context_window),
            source: winSrc,
            limit: clampNote,
          })
        : "";
    return { percent: null, label: t("Context window: no data yet{size}", { size: win }), tone: "unknown" };
  }
  const provenance = tokenizerLabel(u.text_tokenizer_source);
  const est = u.source === "local_estimated" ? t(" (estimated here)") + (provenance ? ` · ${provenance}` : "") : "";
  if (u.context_window == null || u.used_percent == null) {
    return {
      percent: null,
      label: t("Context: about {used} tokens used, size of the window unknown{estimate}", {
        used: formatTokens(u.context_tokens),
        estimate: est,
      }),
      tone: "unknown",
    };
  }
  const used = Math.max(0, u.used_percent);
  const left = Math.max(0, 100 - Math.round(used));
  const label = t(
    "Context window: {percent}% used ({left}% left), {used} of {total} tokens{source}{limit}{estimate}{over}",
    {
      percent: Math.round(used),
      left: Math.round(left),
      used: formatTokens(u.context_tokens),
      total: formatTokens(u.context_window),
      source: winSrc,
      limit: clampNote,
      estimate: est,
      over: used > 100 ? t("; more than the window holds") : "",
    },
  );
  return { percent: Math.min(100, used), label, tone: used >= 90 ? "danger" : used >= 70 ? "warn" : "ok" };
}
