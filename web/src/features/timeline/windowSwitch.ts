import { t } from "../../i18n/translate.ts";
import { formatTokens } from "../../lib/format/tokens.ts";
import type { DurableEvent } from "../../types.ts";
import type { SessionWindow } from "../usage/contextUsage.ts";

export const isWindowSwitch = (e: DurableEvent) =>
  e.type === "context.activated" && e.data?.reason === "skeletal_handoff";

/** The text of a window card: a bridge handoff carries the reason and the usage before the switch. */
export function handoffDetail(bridge: DurableEvent | undefined): string {
  if (!bridge) return "";
  const why =
    bridge.data.reason === "force"
      ? t("New window, the limit was reached")
      : t("New window, the model asked for it after writing the ledger");
  const tokens = Number(bridge.data.input_tokens);
  return Number.isFinite(tokens) && tokens > 0
    ? t("{why} · about {tokens} tokens before", { why, tokens: formatTokens(tokens) })
    : why;
}

export function windowSwitchDetail(activation: DurableEvent, events: DurableEvent[]): string {
  return handoffDetail(
    events.find((e) => e.type === "context.bridge_handoff" && e.data?.epoch_id === activation.data?.epoch_id),
  );
}

/** The window after an event. Only a switch opens one: a revert or a summary changes the context, not the window. */
export function nextWindow(window: SessionWindow, e: DurableEvent): SessionWindow {
  if (e.type === "session.created") return { ...window, fromStart: true };
  const epoch = typeof e.data?.epoch_id === "string" ? e.data.epoch_id : undefined;
  if (isWindowSwitch(e)) return { number: window.number + 1, fromStart: window.fromStart, epoch };
  const explained = e.type === "context.bridge_handoff" && !!window.epoch && epoch === window.epoch;
  return explained && (e.data.reason === "force" || e.data.reason === "requested")
    ? { ...window, detail: handoffDetail(e) }
    : window;
}
