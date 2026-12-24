import type { InspectorTabId } from "../../lib/prefs.ts";

export interface DiffLine {
  kind: "ctx" | "add" | "del";
  lineNo: string;
  text: string;
}

export interface DiffFileSummary {
  path: string;
  add: number;
  del: number;
  rev?: string;
  status?: "modified" | "added" | "deleted";
  lines: DiffLine[];
  /** Lines of the last diff that are not in `lines`. */
  hiddenLines: number;
}

export type WorkbenchTab = InspectorTabId;
