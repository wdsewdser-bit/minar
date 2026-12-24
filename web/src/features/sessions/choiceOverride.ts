import { compareSeq } from "../../lib/seq.ts";
import type { TierBindingTarget } from "../../types.ts";

export interface SessionChoiceOverride {
  target: TierBindingTarget;
  seq: string;
}

export function isChoiceOverrideActive(
  override: SessionChoiceOverride | undefined,
  sessionLastSeq: string | undefined,
): override is SessionChoiceOverride {
  if (!override) return false;
  return compareSeq(sessionLastSeq, override.seq) < 0;
}
