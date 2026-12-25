import { t } from "../../i18n/translate.ts";
import type { DeviceRow } from "../../rpc/wire.ts";

/**
 * Pure helpers for pairing: normalizing codes, reading link fragments, countdowns.
 * Mirrors PAIR_CODE_ALPHABET, canonical_pair_code and format_pair_code in crates/server/src/auth.rs.
 */

export const PAIR_CODE_ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/** Root device bound to auth.key; the server refuses to revoke it. */
export const ROOT_DEVICE_ID = "local-admin";

export const PAIR_CODE_LENGTH = 8;

/** A personal device may run file operations; managing is never granted by itself. */
export const PHONE_PAIR_SCOPES: Array<"read" | "send" | "approve" | "exec"> = ["read", "send", "approve", "exec"];

export function normalizePairCode(input: string): string | null {
  let out = "";
  for (const ch of input) {
    if (ch === "-" || ch === " ") continue;
    if (ch.charCodeAt(0) > 0x7f) return null; // Match the ASCII-only server alphabet.
    const upper = ch.toUpperCase();
    // Crockford: O reads as 0, I and L as 1.
    const up = upper === "O" ? "0" : upper === "I" || upper === "L" ? "1" : upper;
    if (!PAIR_CODE_ALPHABET.includes(up)) return null;
    out += up;
  }
  return out.length === PAIR_CODE_LENGTH ? out : null;
}

export function formatPairCode(code: string): string {
  const normalized = normalizePairCode(code);
  if (!normalized) return code;
  return `${normalized.slice(0, 4)}-${normalized.slice(4)}`;
}

/** Extract a short code from a hash, query-like fragment or full URL. */
export function parsePairFragment(value: string): string | null {
  if (!value) return null;
  const hashIndex = value.indexOf("#");
  const fragment = hashIndex >= 0 ? value.slice(hashIndex + 1) : value.replace(/^\?/, "");
  for (const part of fragment.split("&")) {
    const [rawKey, rawValue] = part.split("=");
    if (!rawValue) continue;
    if (rawKey === "p" || rawKey === "pair" || rawKey === "code") {
      let decoded: string;
      try {
        decoded = decodeURIComponent(rawValue);
      } catch {
        continue;
      }
      const code = normalizePairCode(decoded);
      if (code) return code;
    }
  }
  return null;
}

/** The server may send a relative pair_url; the phone that scans it needs an absolute one. */
/** The server may return a relative pair_url; phones need an absolute URL to scan. */
export function absolutePairUrl(pairUrl: string, origin: string): string {
  if (/^https?:\/\//i.test(pairUrl)) return pairUrl;
  return `${origin.replace(/\/$/, "")}${pairUrl.startsWith("/") ? "" : "/"}${pairUrl}`;
}

export function pairRemainingMs(expiresAtMs: number | null, nowMs: number): number {
  if (expiresAtMs === null) return 0;
  return Math.max(0, expiresAtMs - nowMs);
}

export function isRevoked(device: DeviceRow): boolean {
  return device.revoked_at_ms !== null && device.revoked_at_ms !== undefined;
}

/** Collapse, never delete, older local browser records. */
export function groupLocalBrowsers(devices: DeviceRow[]): { visible: DeviceRow[]; older: DeviceRow[] } {
  const locals = devices
    .filter((d) => d.label === "Local browser")
    .sort((a, b) => (b.last_seen_ms ?? b.created_at_ms) - (a.last_seen_ms ?? a.created_at_ms));
  const older = locals.slice(1);
  const hidden = new Set(older.map((d) => d.id));
  return { visible: devices.filter((d) => !hidden.has(d.id)), older };
}

export function describeScopes(scopes: string[]): string {
  const names: Record<string, string> = {
    read: t("read"),
    send: t("send"),
    approve: t("approve"),
    manage: t("manage"),
    exec: t("run"),
  };
  return scopes.map((scope) => names[scope] ?? scope).join("·") || "—";
}

/** Shared startup/hashchange path; clear before exchange and serialize consumption. */
export function watchLoginFragments(
  target: Pick<Window, "location" | "history" | "addEventListener" | "removeEventListener">,
  consume: (secret: string, local: boolean) => Promise<boolean>,
  recover: () => Promise<boolean> = async () => false,
): { initial: Promise<boolean>; dispose: () => void } {
  let pending = Promise.resolve();
  const handle = (): Promise<boolean> => {
    const hash = target.location.hash;
    const local = /^#local=([a-f0-9]{64})$/.exec(hash)?.[1];
    const pair = parsePairFragment(hash);
    if (!local && !pair) return Promise.resolve(false);
    target.history.replaceState(null, "", target.location.pathname + target.location.search);
    const next = pending.then(async () => {
      const exchanged = await consume(local ?? pair!, !!local).catch(() => false);
      // Stale fragments must not mask cookies, including on hashchange.
      return exchanged || (await recover());
    });
    pending = next.then(
      () => {},
      () => {},
    );
    return next.catch(() => false);
  };
  const changed = () => {
    void handle();
  };
  target.addEventListener("hashchange", changed);
  return { initial: handle(), dispose: () => target.removeEventListener("hashchange", changed) };
}

/** Whether the phone entry is on the LAN rather than loopback. */
export function isLanEntry(hostname: string): boolean {
  if (!hostname) return false;
  if (hostname === "127.0.0.1" || hostname === "localhost" || hostname === "[::1]") return false;
  return true;
}
