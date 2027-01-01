import { count, t } from "../../i18n/translate.ts";

/** Detect system summaries produced by rewind_squash. */
export interface SquashInfo {
  from: string;
  through: string;
  steps: number | undefined;
}

const HEAD = /^已完成微事务 \[#(\d+)~#(\d+)\]/;

export function squashInfo(msg: { role?: string; message_id?: string; text?: string }): SquashInfo | undefined {
  if (msg.role !== "system") return undefined;
  const m = HEAD.exec(msg.text ?? "");
  if (!m && !msg.message_id?.startsWith("squash_")) return undefined;
  const byId = /^squash_(\d+)_(\d+)$/.exec(msg.message_id ?? "");
  const src = m ?? byId;
  if (!src) return { from: "?", through: "?", steps: undefined };
  const from = src[1],
    through = src[2];
  const span = Number(through) - Number(from) + 1;
  return { from, through, steps: Number.isSafeInteger(span) && span > 0 ? span : undefined };
}

export function squashLabel({ from, through, steps }: SquashInfo): string {
  const range = `#${from}~#${through}`;
  if (steps === undefined) return t("Folded steps {range}", { range });
  return count(steps, "{n} folded step {range}", "{n} folded steps {range}", { range });
}
