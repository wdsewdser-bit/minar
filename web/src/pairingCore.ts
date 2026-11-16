/**
 * 配对相关的纯函数：短码规范化、链接片段解析、倒计时。
 * Pure pairing helpers: short-code normalization, link fragment parsing, countdowns.
 * 与 Rust 侧 auth.rs 的 PAIR_CODE_ALPHABET / format_pair_code 保持一致。
 * Mirrors PAIR_CODE_ALPHABET / format_pair_code in crates/server/src/auth.rs.
 */

export const PAIR_CODE_ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/** 与 auth.key 对应的根设备 id；服务端拒绝撤销它 / Root device bound to auth.key; the server refuses to revoke it. */
export const ROOT_DEVICE_ID = "local-admin";
export const PAIR_CODE_LENGTH = 8;

/** 手机默认拿到的权限：读、发、审批；不含管理与执行。/ Phone defaults: read, send, approve; never manage or exec. */
export const PHONE_PAIR_SCOPES: Array<"read" | "send" | "approve"> = ["read", "send", "approve"];

export function normalizePairCode(input: string): string | null {
  let out = "";
  for (const ch of input) {
    if (ch === "-" || ch === " ") continue;
    const up = ch.toUpperCase();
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

/** 从 "#p=XXXX" / "p=XXXX" / 完整链接里取出短码 / Extract a short code from a hash, query-like fragment or full URL. */
export function parsePairFragment(value: string): string | null {
  if (!value) return null;
  const hashIndex = value.indexOf("#");
  const fragment = hashIndex >= 0 ? value.slice(hashIndex + 1) : value.replace(/^\?/, "");
  for (const part of fragment.split("&")) {
    const [rawKey, rawValue] = part.split("=");
    if (!rawValue) continue;
    if (rawKey === "p" || rawKey === "pair" || rawKey === "code") {
      const code = normalizePairCode(decodeURIComponent(rawValue));
      if (code) return code;
    }
  }
  return null;
}

/** 服务端返回的 pair_url 可能是相对路径；手机扫码必须拿到绝对地址。 */
/** The server may return a relative pair_url; phones need an absolute URL to scan. */
export function absolutePairUrl(pairUrl: string, origin: string): string {
  if (/^https?:\/\//i.test(pairUrl)) return pairUrl;
  return `${origin.replace(/\/$/, "")}${pairUrl.startsWith("/") ? "" : "/"}${pairUrl}`;
}

export function pairRemainingMs(expiresAtMs: number | null, nowMs: number): number {
  if (expiresAtMs === null) return 0;
  return Math.max(0, expiresAtMs - nowMs);
}

export function formatCountdown(ms: number): string {
  const total = Math.max(0, Math.ceil(ms / 1000));
  const minutes = Math.floor(total / 60);
  const seconds = total % 60;
  return `${String(minutes).padStart(2, "0")}:${String(seconds).padStart(2, "0")}`;
}

export interface PairInfo {
  code: string;
  pair_url: string;
  lan_url?: string | null;
  expires_at_ms: number;
}

export interface DeviceRow {
  id: string;
  label: string;
  scopes: string[];
  created_at_ms: number;
  last_seen_ms?: number | null;
  revoked_at_ms?: number | null;
}

export function isRevoked(device: DeviceRow): boolean {
  return device.revoked_at_ms !== null && device.revoked_at_ms !== undefined;
}

export function describeScopes(scopes: string[]): string {
  const names: Record<string, string> = {
    read: "读",
    send: "发",
    approve: "批",
    manage: "管理",
    exec: "执行",
  };
  return scopes.map((scope) => names[scope] ?? scope).join("·") || "—";
}

/** 手机入口是否走局域网（非回环）/ Whether the phone entry is on the LAN rather than loopback. */
export function isLanEntry(hostname: string): boolean {
  if (!hostname) return false;
  if (hostname === "127.0.0.1" || hostname === "localhost" || hostname === "[::1]") return false;
  return true;
}
