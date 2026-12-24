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
  ["in_progress", "进行中"],
  ["active", "进行中"],
  ["blocked", "受阻"],
  ["unverified_evidence", "证据未核实"],
  ["todo", "待办"],
  ["done", "完成"],
  ["superseded", "已取代"],
  ["revoked", "已撤销"],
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
    const title = [...group].reverse().find((note) => note.entry)?.entry?.title ?? id ?? "其他记录";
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

/**
 * 记忆塔摘要只取返回里真实存在的字段；原文另行只读展示 / Digest uses only fields actually present;
 * the raw snapshot stays available read-only.
 */
export function towerDigest(raw: unknown): TowerDigest {
  if (!raw || typeof raw !== "object") return { rows: [], summary: "" };
  const t = raw as Record<string, unknown>;
  const rows: TowerDigestRow[] = [];
  const count = (key: string, label: string) => {
    if (Array.isArray(t[key])) rows.push({ label, value: `${(t[key] as unknown[]).length} 条` });
  };
  if (typeof t.epoch_no === "number") rows.push({ label: "纪元", value: `#${t.epoch_no}` });
  count("chapter_cards", "章节卡");
  count("hot_files", "热文件");
  count("notes", "笔记");
  count("pinned_items", "已钉住");
  count("recent_skeletal_history", "骨架历史");
  if (typeof t.handoff_advice_level === "number" && t.handoff_advice_level > 0) {
    rows.push({ label: "换窗提示级别", value: String(t.handoff_advice_level) });
  }
  const budget = t.budget;
  if (budget && typeof budget === "object") {
    for (const [key, value] of Object.entries(budget as Record<string, unknown>)) {
      if (typeof value === "number") rows.push({ label: `预算 · ${key}`, value: value.toLocaleString("zh-CN") });
    }
  }
  if (typeof t.projection === "string" && t.projection) {
    rows.push({ label: "投影长度", value: `${t.projection.length.toLocaleString("zh-CN")} 字符` });
  }
  const summary = typeof t.core_ledger_summary === "string" ? t.core_ledger_summary.trim() : "";
  return { rows, summary };
}
