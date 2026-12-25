import { createSignal } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { DRAFT_TOO_LONG, LocalDrafts } from "./localDrafts.ts";

export interface SubmittedDraft {
  session: string | undefined;
  text: string;
  version: number;
  attachmentKeys: readonly string[];
}

const WRITE_DELAY_MS = 300;

/** Keep text and its revision per session, just like attachment drafts. */
export class ComposerDrafts {
  private version = 0;
  private rows = createSignal(new Map<string | undefined, { text: string; version: number }>());

  private storage?: LocalDrafts;
  private enabled = createSignal(false);
  private onError?: (detail: string) => void;
  private inFlight = new Set<number>();
  // Saving parses and writes all kept drafts, so typing waits for a pause. `previous` is what this page saved last.
  private unwritten = new Map<string, { text: string; previous: string }>();
  private writeTimer?: ReturnType<typeof setTimeout>;
  localEnabled = () => this.enabled[0]();

  private withStore(fn: (storage: LocalDrafts) => void) {
    try {
      if (this.storage) fn(this.storage);
    } catch (e) {
      this.onError?.(
        e instanceof Error && e.message === DRAFT_TOO_LONG
          ? e.message
          : t("Drafts cannot be saved on this device. Check the permissions and the free space of the browser."),
      );
    }
  }

  private writeLater(session: string, text: string, previous: string) {
    this.unwritten.set(session, { text, previous: this.unwritten.get(session)?.previous ?? previous });
    this.writeTimer ??= setTimeout(this.flush, WRITE_DELAY_MS);
  }

  /** Saves what was typed last. The page calls it before it goes away. */
  flush = () => {
    clearTimeout(this.writeTimer);
    this.writeTimer = undefined;
    const rows = [...this.unwritten];
    this.unwritten.clear();
    for (const [session, { text, previous }] of rows) this.withStore((db) => db.write(session, text, previous));
  };

  /** For writes that must not be overtaken by an older text of the same session. */
  private withFlushedStore(fn: (storage: LocalDrafts) => void) {
    this.flush();
    this.withStore(fn);
  }

  bind(storage: Storage | undefined, epoch: string, device: string, onError: (detail: string) => void) {
    this.flush();
    this.onError = onError;
    this.storage = storage && epoch && device ? new LocalDrafts(storage, epoch, device) : undefined;
    this.enabled[1](false);
    this.withStore((db) => this.enabled[1](db.open()));
  }

  clearOwner() {
    this.withFlushedStore((db) => db.setEnabled(false));
    this.storage = undefined;
    this.enabled[1](false);
    this.rows[1](new Map());
    this.inFlight.clear();
  }

  enableLocal(enabled: boolean) {
    if (!this.storage) {
      this.onError?.(t("Drafts cannot be saved on this device."));
      return;
    }
    this.withFlushedStore((db) => {
      db.setEnabled(enabled);
      this.enabled[1](enabled);
      if (enabled) {
        for (const [sid, row] of this.rows[0]()) {
          if (sid && row.text && !this.inFlight.has(row.version)) db.write(sid, row.text);
        }
      }
    });
  }

  recoverLocal(session: string): boolean {
    if (!this.localEnabled() || this.rows[0]().has(session)) return false;
    let restored = false;
    this.withStore((db) => {
      const text = db.read(session);
      if (!text) return;
      this.rows[1]((old) => new Map(old).set(session, { text, version: ++this.version }));
      restored = true;
    });
    return restored;
  }

  forget(session: string) {
    this.rows[1]((old) => {
      const rows = new Map(old);
      rows.delete(session);
      return rows;
    });
    if (this.localEnabled()) this.withFlushedStore((db) => db.write(session, ""));
  }

  // Reload must not turn an unconfirmed send into an apparently unsent draft.
  submitting(sent: SubmittedDraft) {
    if (!sent.session || !sent.version) return;
    this.inFlight.add(sent.version);
    if (this.localEnabled()) this.withFlushedStore((db) => db.write(sent.session!, "", sent.text));
  }
  notSent(sent: SubmittedDraft) {
    this.inFlight.delete(sent.version);
    if (sent.session && this.localEnabled() && this.rows[0]().get(sent.session)?.version === sent.version)
      this.withFlushedStore((db) => db.write(sent.session!, sent.text));
  }

  get(session: string | undefined): string {
    return this.rows[0]().get(session)?.text ?? "";
  }

  hasDraft(): boolean {
    for (const row of this.rows[0]().values()) if (row.text.length) return true;
    return false;
  }

  /** Whether a reload would lose text: only what local drafts hold comes back. */
  unsaved(): boolean {
    this.flush();
    for (const [sid, row] of this.rows[0]()) {
      if (!row.text.trim()) continue;
      let kept: string | undefined;
      if (sid && this.localEnabled())
        this.withStore((db) => {
          kept = db.read(sid);
        });
      if (kept !== row.text) return true;
    }
    return false;
  }

  set(session: string | undefined, text: string): void {
    const previous = this.get(session);
    const row = { text, version: ++this.version };
    if (session && this.localEnabled()) this.writeLater(session, text, previous);
    this.rows[1]((old) => new Map(old).set(session, row));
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
    if (this.localEnabled()) this.withFlushedStore((db) => db.write(session, row.text));
    this.rows[1](next);
    return true;
  }

  capture(session: string | undefined, attachmentKeys: readonly string[]): SubmittedDraft {
    const row = this.rows[0]().get(session);
    return { session, text: row?.text ?? "", version: row?.version ?? 0, attachmentKeys };
  }

  confirm(sent: SubmittedDraft, remove: (key: string) => void): void {
    this.inFlight.delete(sent.version);
    if (this.rows[0]().get(sent.session)?.version === sent.version) this.set(sent.session, "");
    for (const key of sent.attachmentKeys) remove(key);
  }
}
