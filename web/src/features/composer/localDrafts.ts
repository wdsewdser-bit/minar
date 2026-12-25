import { t } from "../../i18n/translate.ts";

// Local text only. One browser origin can serve different databases and devices.
type Row = { session: string; text: string; at: number };
type StorageLike = Pick<Storage, "getItem" | "setItem" | "removeItem">;
export const DRAFT_TOO_LONG = t("The draft is longer than 32,000 characters, so it is kept only on this page.");
const MAX_TEXT = 32_000,
  MAX_ROWS = 12,
  MAX_AGE = 7 * 24 * 60 * 60 * 1000;

export class LocalDrafts {
  private key: string;
  private oldKey: string;
  private storage: StorageLike;
  constructor(storage: StorageLike, epoch: string, device: string) {
    this.storage = storage;
    const name = `localDrafts.v1.${JSON.stringify([epoch, device])}`;
    this.key = `minar.${name}`;
    this.oldKey = `harness.${name}`;
  }

  // Absence means disabled. Do not silently turn it on after another tab disabled it.
  private rows(): Row[] | undefined {
    const raw = this.storage.getItem(this.key);
    if (raw === null) return;
    const data = JSON.parse(raw);
    if (!Array.isArray(data)) return;
    return data
      .filter(
        (r): r is Row =>
          typeof r?.session === "string" &&
          !!r.session &&
          typeof r.text === "string" &&
          !!r.text &&
          r.text.length <= MAX_TEXT &&
          Number.isFinite(r.at) &&
          Date.now() - r.at < MAX_AGE,
      )
      .slice(-MAX_ROWS);
  }

  /** Whether drafts are kept here. The rows of a release before 1.0 are taken over. */
  open(): boolean {
    const old = this.storage.getItem(this.oldKey);
    if (old !== null) {
      if (this.storage.getItem(this.key) === null) this.storage.setItem(this.key, old);
      // Turning the drafts off must delete the text, so no copy stays behind.
      this.storage.removeItem(this.oldKey);
    }
    return !!this.rows();
  }

  setEnabled(value: boolean) {
    if (!value) this.storage.removeItem(this.key);
    else this.storage.setItem(this.key, JSON.stringify(this.rows() ?? []));
  }
  read(session: string) {
    return this.rows()?.find((r) => r.session === session)?.text;
  }

  write(session: string, text: string, previous?: string) {
    const rows = this.rows();
    if (!rows || !session) return;
    // A delayed ACK in this tab must not erase a newer edit made elsewhere.
    if (!text && previous !== undefined && rows.some((r) => r.session === session && r.text !== previous)) return;
    const next = rows.filter((r) => r.session !== session);
    if (text && text.length <= MAX_TEXT) next.push({ session, text, at: Date.now() });
    this.storage.setItem(this.key, JSON.stringify(next.slice(-MAX_ROWS)));
    if (text.length > MAX_TEXT) throw new Error(DRAFT_TOO_LONG);
  }
}
