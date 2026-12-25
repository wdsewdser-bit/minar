import { count, locale, t } from "../../i18n/translate.ts";
import { compareSeq } from "../../lib/seq.ts";
import type { ChildNote } from "../../types.ts";

export interface LedgerEntry {
  task_id: string;
  title: string;
  status?: string;
  text?: string;
  next_step?: string;
  standing?: string;
  work_style?: string;
  progress_seq?: number;
  anchors: { path: string; text?: string; match?: string; note?: string }[];
  evidence: (number | string)[];
}

export function parseLedgerEntry(content: string): LedgerEntry | null {
  try {
    const v = JSON.parse(content);
    if (typeof v?.task_id !== "string" || !v.task_id.trim() || typeof v.title !== "string" || !v.title.trim())
      return null;
    const string = (x: unknown) => (typeof x === "string" ? x : undefined);
    const num = (x: unknown) => (typeof x === "number" && Number.isFinite(x) ? x : undefined);
    return {
      task_id: v.task_id,
      title: v.title,
      status: string(v.status),
      text: string(v.text),
      next_step: string(v.next_step),
      standing: string(v.standing),
      work_style: string(v.work_style),
      progress_seq: num(v.progress_seq),
      anchors: Array.isArray(v.anchors)
        ? v.anchors.flatMap((a: LedgerEntry["anchors"][number] | null) =>
            typeof a?.path === "string"
              ? [{ path: a.path, text: string(a.text), match: string(a.match), note: string(a.note) }]
              : [],
          )
        : [],
      evidence: Array.isArray(v.evidence)
        ? v.evidence.filter((n: unknown) => typeof n === "number" || typeof n === "string")
        : [],
    };
  } catch {
    return null;
  }
}

const LEDGER_STATUS = new Map([
  ["in_progress", t("In progress")],
  ["active", t("In progress")],
  ["blocked", t("Blocked")],
  ["unverified_evidence", t("Evidence not confirmed")],
  ["todo", t("To do")],
  ["done", t("Finished")],
  ["superseded", t("Replaced")],
  ["revoked", t("Revoked")],
]);

const LEDGER_ORDER = [
  ["in_progress", "active"],
  ["blocked"],
  ["unverified_evidence"],
  ["todo"],
  ["done"],
  ["superseded"],
  ["revoked"],
];

export const ledgerStatusLabel = (status: string) => LEDGER_STATUS.get(status) ?? status;

export const ledgerTaskActive = (status: string) => status === "in_progress" || status === "active";

const ledgerRank = (status: string) => {
  const rank = LEDGER_ORDER.findIndex((group) => group.includes(status));
  return rank < 0 ? LEDGER_ORDER.length : rank;
};

export type LedgerUpdate<T extends ChildNote = ChildNote> = T & { text: string; entry: LedgerEntry | null };

export interface LedgerTask<T extends ChildNote = ChildNote> {
  id?: string;
  title: string;
  latest: LedgerUpdate<T>;
  history: LedgerUpdate<T>[];
}

export function groupLedger<T extends ChildNote>(notes: T[]): LedgerTask<T>[] {
  const groups = new Map<string | undefined, LedgerUpdate<T>[]>();
  for (const note of notes) {
    const entry = parseLedgerEntry(note.content);
    const key = entry?.task_id ?? (note.taskKey?.trim() || undefined);
    const update = {
      ...note,
      entry,
      status: entry?.status || note.status,
      text: entry ? (entry.text ?? "") : note.content,
    };
    const group = groups.get(key);
    if (group) group.push(update);
    else groups.set(key, [update]);
  }
  return Array.from(groups, ([id, group]) => {
    group.sort((a, b) => compareSeq(a.seq, b.seq));
    const title = [...group].reverse().find((note) => note.entry)?.entry?.title ?? id ?? t("Other entries");
    const latest = group.pop()!;
    return { id, title, latest, history: group };
  }).sort(
    (a, b) =>
      Number(!a.id) - Number(!b.id) ||
      ledgerRank(a.latest.status ?? "") - ledgerRank(b.latest.status ?? "") ||
      compareSeq(b.latest.seq, a.latest.seq),
  );
}

export interface TowerDigestRow {
  label: string;
  value: string;
}

export interface TowerDigest {
  rows: TowerDigestRow[];
  summary: string;
}

/** Digest uses only fields actually present; the raw snapshot stays available read-only. */
export function towerDigest(raw: unknown): TowerDigest {
  if (!raw || typeof raw !== "object") return { rows: [], summary: "" };
  const tower = raw as Record<string, unknown>;
  const rows: TowerDigestRow[] = [];
  const list = (key: string, label: string) => {
    if (Array.isArray(tower[key]))
      rows.push({ label, value: count((tower[key] as unknown[]).length, "{n} entry", "{n} entries") });
  };
  if (typeof tower.epoch_no === "number") rows.push({ label: t("Epoch"), value: `#${tower.epoch_no}` });
  list("chapter_cards", t("Chapter cards"));
  list("hot_files", t("Hot files"));
  list("notes", t("Notes"));
  list("pinned_items", t("Pinned"));
  list("recent_skeletal_history", t("History in outline"));
  if (typeof tower.handoff_advice_level === "number" && tower.handoff_advice_level > 0) {
    rows.push({ label: t("How strongly a new window is advised"), value: String(tower.handoff_advice_level) });
  }
  const budget = tower.budget;
  if (budget && typeof budget === "object") {
    for (const [key, value] of Object.entries(budget as Record<string, unknown>)) {
      if (typeof value === "number")
        rows.push({ label: t("Budget · {key}", { key }), value: value.toLocaleString(locale) });
    }
  }
  if (typeof tower.projection === "string" && tower.projection) {
    rows.push({
      label: t("Length of the projection"),
      value: t("{size} characters", { size: tower.projection.length.toLocaleString(locale) }),
    });
  }
  const summary = typeof tower.core_ledger_summary === "string" ? tower.core_ledger_summary.trim() : "";
  return { rows, summary };
}
