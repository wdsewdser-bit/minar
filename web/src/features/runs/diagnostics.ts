import { t } from "../../i18n/translate.ts";
import type { MarkKind, ResponseSample, RunReceipt, SampleClass } from "../../rpc/wire.ts";
import { runElapsedMs } from "./receipt.ts";

export const CLASSES: Record<SampleClass, string> = {
  read: t("Read"),
  edit: t("Edit"),
  execute: t("Run"),
  verify: t("Verify"),
  ledger: t("Ledger entry"),
  handoff: t("Handover"),
  other: t("Other tool"),
  mixed: t("Mixed"),
  no_tool: t("No tool"),
  unknown: t("Kind unknown"),
};

export const MARKS: Record<MarkKind, string> = {
  window: t("New window"),
  advice: t("Hint about a new window"),
  hint: t("Hint about a large context"),
  cooldown: t("Refused while cooling down"),
};

const known = (n: number | null): n is number => typeof n === "number" && Number.isFinite(n) && n >= 0;

function sum(items: (number | null)[]) {
  return items.length && items.every(known) ? items.reduce((a, b) => a + b, 0) : null;
}

const unique = <T>(values: (T | null)[]): T | null =>
  values.length && values.every((v) => v === values[0]) ? values[0]! : null;

export function inspectRun(receipt: RunReceipt) {
  const d = receipt.diagnostics?.version === 1 ? receipt.diagnostics : undefined;
  const samples = d?.samples ?? [];
  const marks = [...(d?.marks ?? [])].sort((a, b) => a.at_ms - b.at_ms);
  const timing = unique(samples.map((s) => s.timing));
  const basis = unique(samples.map((s) => s.basis));
  const balanced = Boolean(
    d &&
      !d.truncated &&
      !d.marks_truncated &&
      samples.length &&
      receipt.coverage.total > 0 &&
      d.balanced_rows === receipt.coverage.total &&
      receipt.ended_at_ms != null,
  );
  const byClass = new Map<SampleClass, ResponseSample[]>();
  const batch = { single: 0, multiple: 0, noTool: 0, unknown: 0, longest: 0 };
  let streak = 0;
  let cursor = 0;
  const cells = samples.map((sample, index) => {
    const from = cursor;
    while (cursor < marks.length && marks[cursor]!.at_ms <= sample.at_ms) cursor++;
    const before = marks.slice(from, cursor);
    if (before.some((m) => m.kind === "window")) streak = 0;
    const kind = sample.class ?? "unknown";
    if (!byClass.has(kind)) byClass.set(kind, []);
    byClass.get(kind)!.push(sample);
    if (sample.batch === 1) {
      batch.single++;
      batch.longest = Math.max(batch.longest, ++streak);
    } else {
      streak = 0;
      if (sample.batch === 0) batch.noTool++;
      else if (known(sample.batch) && sample.batch > 1) batch.multiple++;
      else batch.unknown++;
    }
    return { sample, index, kind, before, streak };
  });
  const classes = [...byClass].map(([kind, rows]) => ({
    kind,
    count: rows.length,
    duration: unique(rows.map((r) => r.timing)) ? sum(rows.map((r) => r.duration_ms)) : null,
    cost: sum(rows.map((r) => r.estimated_usd)),
  }));
  const markCount = (kind: MarkKind) =>
    d && !d.marks_truncated && samples.length ? marks.filter((m) => m.kind === kind).length : null;
  const measured = (key: "input_uncached" | "cache_read" | "cache_write" | "output") => {
    const item = receipt.totals[key];
    return receipt.coverage.complete === receipt.coverage.total && item?.reported_attempts === receipt.coverage.total
      ? (item?.tokens ?? null)
      : null;
  };
  return {
    cells,
    classes,
    batch,
    marks,
    trailing: marks.slice(cursor),
    balanced,
    basis,
    timing,
    metrics: {
      responses: balanced ? samples.length : null,
      elapsed: runElapsedMs(receipt),
      model: balanced && timing ? sum(samples.map((r) => r.duration_ms)) : null,
      usd: balanced ? sum(samples.map((r) => r.estimated_usd)) : null,
      input: measured("input_uncached"),
      read: measured("cache_read"),
      write: measured("cache_write"),
      output: measured("output"),
      windows: markCount("window"),
      advice: markCount("advice"),
      hints: markCount("hint"),
      cooldown: markCount("cooldown"),
      single: balanced && !batch.unknown ? batch.single : null,
      multiple: balanced && !batch.unknown ? batch.multiple : null,
      longest: balanced && !batch.unknown ? batch.longest : null,
    },
  };
}

export const METRICS = {
  responses: t("Number of responses"),
  elapsed: t("Time of the turn (ms)"),
  model: t("Time of the responses (ms)"),
  usd: t("Estimated cost ($)"),
  input: t("Input, not cached"),
  read: t("Cache read"),
  write: t("Cache write"),
  output: t("Output"),
  windows: t("New window"),
  advice: t("Hint about a new window"),
  hints: t("Hint about a large context"),
  cooldown: t("Refused while cooling down"),
  single: t("Single call"),
  multiple: t("Batch"),
  longest: t("Longest run of single calls"),
};

type Inspection = ReturnType<typeof inspectRun>;

export function compareRuns(base: Inspection, current: Inspection) {
  return (Object.keys(METRICS) as (keyof typeof METRICS)[]).map((key) => {
    const a = base.metrics[key],
      b = current.metrics[key];
    const consistent =
      key === "usd"
        ? Boolean(base.basis && base.basis === current.basis)
        : key === "model"
          ? Boolean(base.timing && base.timing === current.timing)
          : true;
    return { key, a, b, delta: consistent && a != null && b != null ? b - a : null };
  });
}
