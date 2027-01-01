import { compareSeq } from "../../lib/seq.ts";
import type { RevertMode } from "../../types.ts";

export interface RevertPreview {
  expected_seq: string;
  target_through_seq: string;
  mode: RevertMode;
  context_messages_removed: number;
  context_messages_restored: number;
  paths: { path: string; action: "restore" | "remove" }[];
  conflicts: { path: string; code: string; reason: string }[];
  path_count: number;
  conflict_count: number;
  fingerprint: string;
}

export interface ReviewedRevert {
  sessionId: string;
  messageId: string;
  plan: RevertPreview;
}

function record(x: unknown): x is Record<string, unknown> {
  return typeof x === "object" && x !== null && !Array.isArray(x);
}
function seq(x: unknown): x is string {
  return typeof x === "string" && /^(0|[1-9][0-9]*)$/.test(x);
}
function count(x: unknown): x is number {
  return typeof x === "number" && Number.isSafeInteger(x) && x >= 0;
}

export function readRevertPreview(value: unknown, mode: RevertMode): RevertPreview | undefined {
  if (
    !record(value) ||
    value.mode !== mode ||
    !seq(value.expected_seq) ||
    !seq(value.target_through_seq) ||
    compareSeq(value.target_through_seq, value.expected_seq) > 0 ||
    typeof value.fingerprint !== "string" ||
    !/^[0-9a-f]{64}$/.test(value.fingerprint) ||
    !count(value.context_messages_removed) ||
    !count(value.context_messages_restored) ||
    !count(value.path_count) ||
    !count(value.conflict_count) ||
    !Array.isArray(value.paths) ||
    !Array.isArray(value.conflicts) ||
    value.paths.length > value.path_count ||
    value.conflicts.length > value.conflict_count ||
    !value.paths.every(
      (p) => record(p) && typeof p.path === "string" && (p.action === "restore" || p.action === "remove"),
    ) ||
    !value.conflicts.every(
      (p) => record(p) && typeof p.path === "string" && typeof p.code === "string" && typeof p.reason === "string",
    )
  )
    return;
  return value as unknown as RevertPreview;
}

export function revertReviewedParams(
  review: ReviewedRevert | undefined,
  sessionId: string,
  messageId: string,
  mode: RevertMode,
  latestSeq: string,
  requirePreview: boolean,
) {
  const scope = { session_id: sessionId, before_message_id: messageId, mode };
  if (!requirePreview) return { ...scope, expected_seq: latestSeq };
  if (
    !review ||
    review.sessionId !== sessionId ||
    review.messageId !== messageId ||
    review.plan.mode !== mode ||
    !seq(latestSeq) ||
    compareSeq(latestSeq, review.plan.expected_seq) > 0 ||
    review.plan.conflict_count !== 0 ||
    review.plan.path_count !== review.plan.paths.length
  )
    return;
  return { ...scope, expected_seq: review.plan.expected_seq, reviewed_fingerprint: review.plan.fingerprint };
}
