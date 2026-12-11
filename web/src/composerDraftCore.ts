import { createSignal } from "solid-js";

export interface SubmittedDraft {
  session: string;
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

  moveUnassigned(session: string): void {
    const text = this.get(undefined);
    if (text && !this.get(session)) {
      this.set(session, text);
      this.set(undefined, "");
    }
  }

  capture(session: string, attachmentKeys: readonly string[]): SubmittedDraft {
    const row = this.rows[0]().get(session);
    return { session, text: row?.text ?? "", version: row?.version ?? 0, attachmentKeys };
  }

  confirm(sent: SubmittedDraft, remove: (key: string) => void): void {
    if (this.rows[0]().get(sent.session)?.version === sent.version) this.set(sent.session, "");
    for (const key of sent.attachmentKeys) remove(key);
  }
}
