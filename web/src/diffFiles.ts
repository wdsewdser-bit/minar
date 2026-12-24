import { createWeakAppendCache, runWeakAppendCache } from "./stateCore.ts";
import type { DurableEvent } from "./types.ts";
import type { DiffFileSummary, DiffLine } from "./workbenchTypes.ts";

const MAX_SHOWN_LINES = 120;

interface ParsedDiff {
  add: number;
  del: number;
  lines: DiffLine[];
  /** Diff lines left out of `lines`. */
  hidden: number;
}

/** Counts every changed line of a unified diff and keeps the first ones for display. */
function parseUnifiedDiff(text: string): ParsedDiff {
  const parsed: ParsedDiff = { add: 0, del: 0, lines: [], hidden: 0 };
  let lineNo = 0;
  let inHunk = false;
  for (const raw of text.split(/\r?\n/)) {
    const hunk = /^@@ -\d+(?:,\d+)? \+(\d+)/.exec(raw);
    if (hunk) {
      lineNo = Number(hunk[1]);
      inHunk = true;
      continue;
    }
    // File headers stand before the first hunk; inside one, an edited line may look just like them.
    if (!inHunk || !raw || raw.startsWith("\\")) continue;
    const kind = raw[0] === "+" ? "add" : raw[0] === "-" ? "del" : "ctx";
    if (kind !== "ctx") parsed[kind]++;
    if (parsed.lines.length < MAX_SHOWN_LINES) parsed.lines.push({ kind, lineNo: String(lineNo), text: raw.slice(1) });
    else parsed.hidden++;
    if (kind !== "del") lineNo++;
  }
  return parsed;
}

/** One applied change, as the server records it or as a tool result describes it. */
interface FileChange {
  id: string;
  path: string;
  operation: "create" | "replace" | "delete";
  rev?: string;
  /** Missing when the event was stored before 1.0. */
  counts?: { add: number; del: number };
  diff?: ParsedDiff;
}

const text = (value: unknown) => (typeof value === "string" ? value : "");

function recordedChange(data: Record<string, unknown>): FileChange | null {
  if (data.phase !== "applied") return null;
  const after = text(data.after_blake3);
  return {
    id: text(data.change_id),
    path: text(data.path) || text(data.path_key),
    operation: !after ? "delete" : !text(data.before_blake3) ? "create" : "replace",
    rev: after.slice(0, 8) || undefined,
    counts:
      typeof data.lines_added === "number" && typeof data.lines_removed === "number"
        ? { add: data.lines_added, del: data.lines_removed }
        : undefined,
  };
}

/** Edit and write return one change, apply_patch a list, run_code lists them next to its value. */
function reportedChanges(data: Record<string, unknown>): FileChange[] {
  const output = text(data.output);
  if (!FILE_TOOLS.has(text(data.name)) || !output.includes('"unified_diff"')) return [];
  let result: unknown;
  try {
    result = JSON.parse(output);
  } catch {
    return []; // Long results are cut; the file.change events still have the counts.
  }
  const list = data.name === "run_code" ? (result as Record<string, unknown> | null)?.applied_changes : result;
  const changes: FileChange[] = [];
  for (const change of Array.isArray(list) ? list : [list]) {
    if (typeof change?.unified_diff !== "string") continue;
    const diff = parseUnifiedDiff(change.unified_diff);
    changes.push({
      id: text(change.change_id),
      path: text(change.path),
      operation: change.operation,
      rev: text(change.after_rev_short) || undefined,
      counts: diff,
      diff,
    });
  }
  return changes;
}

const FILE_TOOLS = new Set(["edit", "write", "apply_patch", "run_code"]);

interface DiffScan {
  byPath: Map<string, DiffFileSummary>;
  /** The event and the tool result describe the same change; this says what is already known of it. */
  changes: Map<string, { path: string; counted: boolean }>;
  /** Dropped by a file change only, so any other event hands back the same list. */
  files: DiffFileSummary[] | null;
}

const diffScanCache = createWeakAppendCache<DiffScan>();

/** The files a session changed, in order of their first change, with the diff of the last one. */
export function extractDiffFilesFromEvents(events: readonly DurableEvent[]): DiffFileSummary[] {
  const scan = runWeakAppendCache(
    diffScanCache,
    events,
    4,
    () => ({ byPath: new Map(), changes: new Map(), files: null }),
    scanDiffEvent,
  );
  return (scan.files ??= [...scan.byPath.values()]);
}

function scanDiffEvent(scan: DiffScan, event: DurableEvent) {
  const data = (event.data ?? {}) as Record<string, unknown>;
  if (event.type === "file.change") {
    const change = recordedChange(data);
    if (change) applyChange(scan, change);
  } else if (event.type === "tool.state" && data.state === "completed") {
    for (const change of reportedChanges(data)) applyChange(scan, change);
  }
}

function applyChange(scan: DiffScan, change: FileChange) {
  const known = scan.changes.get(change.id);
  const path = known ? respell(scan, known.path, change.path) : knownSpelling(scan, change);
  if (!path) return;
  const file = scan.byPath.get(path);
  const counts = known?.counted ? undefined : change.counts;
  scan.byPath.set(path, {
    path,
    add: (file?.add ?? 0) + (counts?.add ?? 0),
    del: (file?.del ?? 0) + (counts?.del ?? 0),
    rev: known ? file?.rev : (change.rev ?? file?.rev),
    status: known ? file?.status : nextStatus(file?.status, change.operation),
    lines: change.diff?.lines ?? file?.lines ?? [],
    hiddenLines: change.diff?.hidden ?? file?.hiddenLines ?? 0,
  });
  if (change.id) scan.changes.set(change.id, { path, counted: !!known?.counted || !!change.counts });
  scan.files = null;
}

function nextStatus(
  before: DiffFileSummary["status"],
  operation: FileChange["operation"],
): NonNullable<DiffFileSummary["status"]> {
  if (operation === "delete") return "deleted";
  if (operation === "create" && !before) return "added";
  return before === "added" ? "added" : "modified";
}

/**
 * Events stored before 1.0 name the file by its key, which is lower case on Windows.
 * A file already listed keeps the spelling a tool result gave it.
 */
function knownSpelling(scan: DiffScan, change: FileChange): string {
  if (change.counts || scan.byPath.has(change.path)) return change.path;
  for (const path of scan.byPath.keys()) if (path.toLowerCase() === change.path) return path;
  return change.path;
}

/** Moves a file listed by its key to the spelling the tool result has. */
function respell(scan: DiffScan, from: string, to: string): string {
  const file = scan.byPath.get(from);
  if (!to || from === to || from !== to.toLowerCase() || !file) return from;
  const other = scan.byPath.get(to);
  scan.byPath.delete(from);
  scan.byPath.set(to, {
    ...file,
    path: to,
    add: file.add + (other?.add ?? 0),
    del: file.del + (other?.del ?? 0),
  });
  return to;
}
