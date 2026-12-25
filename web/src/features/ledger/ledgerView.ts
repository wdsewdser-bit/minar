import { t } from "../../i18n/translate.ts";
/** Reader-facing ledger model: grouped by task, long text segmented. */

import type { ChildNote, LedgerNote } from "../../types.ts";
import { groupLedger, type LedgerUpdate } from "./ledgerGroups.ts";

export interface LedgerItem extends ChildNote {
  /** Only main-session notes can be pinned. */
  noteId?: string;
  evidenceSeq?: string;
  source?: string;
  pinned?: boolean;
  unverified?: boolean;
}

export type LedgerRecord = LedgerUpdate<LedgerItem>;

export interface LedgerCard {
  id: string;
  title: string;
  status: string;
  latest: LedgerRecord;
  /** The newest non-empty standing requirements of a task, shown once per card. */
  standing?: string;
  /** Latest non-empty work_style notes, shown once per task. */
  workStyle?: string;
  /** Older records, newest first. */
  history: LedgerRecord[];
  /** Decisions from older records stay on the card. */
  decisions: LedgerRecord[];
  /** Pinned or unverified older records. */
  flagged: LedgerRecord[];
}

export interface LedgerModel {
  open: LedgerCard[];
  closed: LedgerCard[];
  /** Notes without a task, one by one, newest first. */
  loose: LedgerRecord[];
}

/** Main-session notes carry no seq; arrival order stands in. */
export function ledgerItems(notes: readonly LedgerNote[]): LedgerItem[] {
  return notes.map((note, index) => ({
    seq: String(index + 1),
    content: note.content,
    taskKey: note.task_key,
    status: note.status,
    kind: note.kind,
    noteId: note.note_id,
    evidenceSeq: note.evidence_seq,
    source: note.source,
    pinned: note.is_pinned,
    unverified: !!note.evidence_status,
  }));
}

const DECISION = /^\s*Decision\s*[:：]/i;
export const isDecision = (record: LedgerRecord) => record.kind === "decision" || DECISION.test(record.text);
export const isClosedStatus = (status: string) =>
  status === "done" || status === "completed" || status === "superseded" || status === "revoked";

export function buildLedgerModel(items: LedgerItem[]): LedgerModel {
  const model: LedgerModel = { open: [], closed: [], loose: [] };
  for (const task of groupLedger(items)) {
    if (task.id === undefined) {
      model.loose = [...task.history, task.latest].reverse();
      continue;
    }
    const history = [...task.history].reverse();
    const status = task.latest.status ?? "";
    const allRecords = [task.latest, ...history];
    const standing = allRecords.map((r) => r.entry?.standing?.trim()).find(Boolean);
    const workStyle = allRecords.map((r) => r.entry?.work_style?.trim()).find(Boolean);
    const card: LedgerCard = {
      id: task.id,
      title: task.title,
      status,
      latest: task.latest,
      standing,
      workStyle,
      history,
      decisions: history.filter(isDecision),
      flagged: history.filter((record) => (record.pinned || record.unverified) && !isDecision(record)),
    };
    (isClosedStatus(status) ? model.closed : model.open).push(card);
  }
  return model;
}

export interface TextBlock {
  kind: "p" | "decision";
  /** Leading "label:" including its colon. */
  label?: string;
  text: string;
}

const PARAGRAPH_TARGET = 56;
const SENTENCE_BREAK = /(?<=[。！？；])(?![”’）」』)\]。！？；])|(?<=[.!?])\s+(?=[A-Z一-鿿])/;
// Times, ports, drive letters and URLs are not labels.
const LABEL =
  /^(?![\d.]+\s*[:：])([^\s:：，。,;；()（）]{1,12}(?:[(（][^()（）]{0,12}[)）])?\s*[:：])(?![\\/]|(?<=:)\d)\s*/;

function block(kind: TextBlock["kind"], raw: string): TextBlock {
  const text = raw.trim();
  const label = LABEL.exec(text);
  return label && label[0].length < text.length
    ? { kind, label: label[1], text: text.slice(label[0].length) }
    : { kind, text };
}

/** Split a wall of text at newlines, sentence ends, decisions and labels; only whitespace changes. */
export function segmentText(source: string): TextBlock[] {
  const blocks: TextBlock[] = [];
  for (const line of source.split(/\r?\n/)) {
    for (const piece of line.split(/(?=Decision\s*[:：])/i)) {
      if (!piece.trim()) continue;
      let sentences = piece
        .split(SENTENCE_BREAK)
        .map((s) => s.trim())
        .filter(Boolean);
      if (DECISION.test(piece)) {
        blocks.push(block("decision", sentences[0]));
        sentences = sentences.slice(1);
      }
      let paragraph = "";
      const flush = () => {
        if (paragraph) blocks.push(block("p", paragraph));
        paragraph = "";
      };
      for (const sentence of sentences) {
        // A labelled sentence opens its own paragraph.
        if (LABEL.test(sentence)) flush();
        // Arrow-chained plans break at each step.
        const steps = sentence.split(/(?=→)/);
        if (steps.length > 2) {
          flush();
          for (const step of steps) blocks.push(block("p", step));
          continue;
        }
        paragraph += (paragraph && /[A-Za-z0-9.!?]$/.test(paragraph) ? " " : "") + sentence;
        if (paragraph.length >= PARAGRAPH_TARGET) flush();
      }
      flush();
    }
  }
  return blocks;
}

/** Blocks shown while collapsed, about `limit` characters. */
export function previewCount(blocks: readonly TextBlock[], limit: number): number {
  let total = 0;
  for (let i = 0; i < blocks.length; i += 1) {
    total += (blocks[i].label?.length ?? 0) + blocks[i].text.length;
    if (total >= limit) return i + 1;
  }
  return blocks.length;
}

/** One line for history rows and pinned entries. */
export function recordLine(record: LedgerRecord): string {
  const text = (record.text || record.entry?.next_step || record.content).replace(/\s+/g, " ").trim();
  return text.replace(/^Decision\s*[:：]\s*/i, t("Decision: "));
}
