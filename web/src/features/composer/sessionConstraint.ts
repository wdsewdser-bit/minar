import { compareSeq } from "../../lib/seq.ts";
export const CONSTRAINT_MAX_BYTES = 1200;

export interface SessionConstraint {
  text: string;
  source: { device_id: string; device_label: string; seq: string; at_ms: number };
  applies_to: "native_api";
}

export interface ConstraintView {
  revision: string;
  constraint: SessionConstraint | null;
}

function record(x: unknown): x is Record<string, unknown> {
  return typeof x === "object" && x !== null && !Array.isArray(x);
}

function seq(x: unknown): x is string {
  return typeof x === "string" && /^(0|[1-9][0-9]*)$/.test(x);
}

export function constraintBytes(text: string): number {
  return new TextEncoder().encode(text).length;
}

export function validConstraint(text: string): boolean {
  return (
    text.trim().length > 0 &&
    constraintBytes(text) <= CONSTRAINT_MAX_BYTES &&
    !/[\x00-\x08\x0b-\x1f\x7f-\x9f]/.test(text)
  );
}

// undefined: older server or malformed response. Explicit null: confirmed absence.
export function readConstraintView(value: unknown): ConstraintView | undefined {
  if (!record(value) || !record(value.summary) || !seq(value.view_revision)) return;
  const constraint = value.summary.session_constraint;
  if (constraint === null) return { revision: value.view_revision, constraint: null };
  if (
    !record(constraint) ||
    typeof constraint.text !== "string" ||
    !validConstraint(constraint.text) ||
    constraint.applies_to !== "native_api" ||
    !record(constraint.source)
  )
    return;
  const { device_id, device_label, seq: sourceSeq, at_ms } = constraint.source;
  if (
    typeof device_id !== "string" ||
    typeof device_label !== "string" ||
    !seq(sourceSeq) ||
    typeof at_ms !== "number" ||
    !Number.isFinite(at_ms) ||
    at_ms <= 0 ||
    compareSeq(sourceSeq, value.view_revision) > 0
  )
    return;
  return {
    revision: value.view_revision,
    constraint: {
      text: constraint.text,
      applies_to: "native_api",
      source: { device_id, device_label, seq: sourceSeq, at_ms },
    },
  };
}

export function constraintPatch(text: string | null): { session_constraint: { text: string | null; confirmed: true } } {
  return { session_constraint: { text, confirmed: true } };
}

// Mirror runtime_bridge/session_constraint.rs::compatible_route, not the
// provider's display name. Unknown/unchecked catalogs are not proof of support.
const CONSTRAINT_ROUTES = new Set(["anthropic", "responses", "chat_completions", "deepseek", "chatgpt"]);
export function constraintRoute(kind: string | undefined): "supported" | "unsupported" | "unknown" {
  return kind ? (CONSTRAINT_ROUTES.has(kind) ? "supported" : "unsupported") : "unknown";
}
