/**
 * 配对相关的纯函数：短码规范化、链接片段解析、倒计时。
 * Pure pairing helpers: short-code normalization, link fragment parsing, countdowns.
 * 与 Rust 侧 auth.rs 的 PAIR_CODE_ALPHABET / canonical_pair_code / format_pair_code 保持一致。
 * Mirrors PAIR_CODE_ALPHABET / canonical_pair_code / format_pair_code in crates/server/src/auth.rs.
 */

export const PAIR_CODE_ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/** 与 auth.key 对应的根设备 id；服务端拒绝撤销它 / Root device bound to auth.key; the server refuses to revoke it. */
export const ROOT_DEVICE_ID = "local-admin";
export const PAIR_CODE_LENGTH = 8;

/** 单用户自己的设备可执行文件操作，但不自动授予管理权限。/ Personal devices may execute, without granting Manage. */
export const PHONE_PAIR_SCOPES: Array<"read" | "send" | "approve" | "exec"> = ["read", "send", "approve", "exec"];

export function normalizePairCode(input: string): string | null {
  let out = "";
  for (const ch of input) {
    if (ch === "-" || ch === " ") continue;
    if (ch.charCodeAt(0) > 0x7f) return null; // Match the ASCII-only server alphabet.
    const upper = ch.toUpperCase();
    // Crockford：O 视作 0，I/L 视作 1 / Crockford: O reads as 0, I/L as 1.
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

/** 从 "#p=XXXX" / "p=XXXX" / 完整链接里取出短码 / Extract a short code from a hash, query-like fragment or full URL. */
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
  pair_url: string | null;
  phone_entry_ready: boolean;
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

/** 同名旧本机记录只折叠，不删除；展开后仍可逐个撤销 / Collapse, never delete, older local browser records. */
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
    read: "读",
    send: "发",
    approve: "批",
    manage: "管理",
    exec: "执行",
  };
  return scopes.map((scope) => names[scope] ?? scope).join("·") || "—";
}

/** 启动与 hashchange 共用；兑换前清片段，队列避免并发消费 / Shared startup/hashchange path; clear before exchange and serialize consumption. */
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
      // 失效片段不能遮蔽已有 Cookie；hashchange 也走恢复路径 / Stale fragments must not mask cookies, including on hashchange.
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

/** 手机入口是否走局域网（非回环）/ Whether the phone entry is on the LAN rather than loopback. */
export function isLanEntry(hostname: string): boolean {
  if (!hostname) return false;
  if (hostname === "127.0.0.1" || hostname === "localhost" || hostname === "[::1]") return false;
  return true;
}
