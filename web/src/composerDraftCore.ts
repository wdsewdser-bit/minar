import { createSignal } from "solid-js";

export interface SubmittedDraft {
  session: string | undefined;
  text: string;
  version: number;
  attachmentKeys: readonly string[];
}

/** Keep text and its revision per session, just like attachment drafts. */
export class ComposerDrafts {
  private version = 0;
  private rows = createSignal(new Map<string | undefined, { text: string; version: number }>());

  get(session: string | undefined): string { return this.rows[0]().get(session)?.text ?? ""; }

  hasDraft(): boolean {
    for (const row of this.rows[0]().values()) if (row.text.length) return true;
    return false;
  }

  set(session: string | undefined, text: string): void {
    const row = { text, version: ++this.version };
    this.rows[1](old => new Map(old).set(session, row));
  }

  restoreEmpty(session: string, text: string): boolean {
    if (!text || this.get(session).length) return false;
    this.set(session, text);
    return true;
  }

  /** Re-home a text draft without making it look like a new edit. */
  moveUnassigned(session: string): boolean {
    const rows = this.rows[0]();
    const row = rows.get(undefined);
    if (!row?.text || rows.get(session)?.text) return false;
    const next = new Map(rows);
    next.delete(undefined);
    next.set(session, row);
    this.rows[1](next);
    return true;
  }

  capture(session: string | undefined, attachmentKeys: readonly string[]): SubmittedDraft {
    const row = this.rows[0]().get(session);
    return { session, text: row?.text ?? "", version: row?.version ?? 0, attachmentKeys };
  }

  confirm(sent: SubmittedDraft, remove: (key: string) => void): void {
    if (this.rows[0]().get(sent.session)?.version === sent.version) this.set(sent.session, "");
    for (const key of sent.attachmentKeys) remove(key);
  }
}
