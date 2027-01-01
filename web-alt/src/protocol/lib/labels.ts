import { t } from "../i18n/translate.ts";
import type { Tier } from "../types.ts";

/** How tool calls, jobs, daemons and subagents say what they are doing. */
const STATE_LABELS: Record<string, string> = {
  pending: t("Waiting"),
  queued: t("Queued"),
  running: t("Running"),
  completed: t("Finished"),
  succeeded: t("Finished"),
  failed: t("Failed"),
  skipped: t("Skipped"),
  cancelled: t("Cancelled"),
  stopped: t("Stopped"),
  interrupted: t("Interrupted"),
  timed_out: t("Timed out"),
  uncertain: t("Result not confirmed"),
  quota_ended: t("Quota used up"),
  // Only subagents report the last four.
  paused: t("Interrupted (not finished)"),
  pending_delivery: t("Result not delivered yet"),
  not_running: t("Not running"),
  waiting: t("Waits for an answer"),
};

/** A state that this version does not know is shown as the server wrote it. */
export const stateLabel = (state: string): string => STATE_LABELS[state] ?? state;

/** What became of a message to a subagent at work. */
const MESSAGE_LABELS: Record<string, string> = {
  delivered: t("Delivered"),
  ended: t("Not read"),
  failed: t("Did not arrive"),
};

export const messageLabel = (state: string): string => MESSAGE_LABELS[state] ?? stateLabel(state);

/** The dot in front of a step. */
export type StateMark = "running" | "failed" | "stopped" | "done";

const STOPPED = new Set([
  "skipped",
  "cancelled",
  "stopped",
  "interrupted",
  "uncertain",
  "quota_ended",
  "paused",
  "waiting",
]);

export function stateMark(state: string): StateMark {
  if (state === "running" || state === "failed") return state;
  return STOPPED.has(state) ? "stopped" : "done";
}

export const TIER_LABELS: Record<Tier, string> = {
  low: t("Light (low)"),
  med: t("Standard (med)"),
  high: t("Strong (high)"),
  xhigh: t("Strongest (xhigh)"),
};

const ROLE_LABELS: Record<string, string> = {
  user: t("You"),
  assistant: t("Assistant"),
  system: t("System"),
  tool: t("Tool"),
};

export const roleLabel = (role: string | undefined) => ROLE_LABELS[role ?? "assistant"] ?? role ?? t("Assistant");

export const CONNECTION_LABELS: Record<string, string> = {
  connected: t("Connected"),
  connecting: t("Connecting"),
  disconnected: t("Disconnected"),
  reconnecting: t("Reconnecting"),
  error: t("Connection error"),
  idle: t("Not connected"),
};

export const connectionLabel = (status: string) => CONNECTION_LABELS[status] ?? status;
