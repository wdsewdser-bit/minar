/**
 * UUID v4 工具：明文 http 的局域网地址不是安全上下文，crypto.randomUUID 不存在。
 * UUID v4 helper: a plain-http LAN address is not a secure context, so crypto.randomUUID is missing there.
 * 优先 randomUUID，其次 getRandomValues，最后用时间/随机数兜底（仅用于客户端实例 id 与命令去重 id）。
 * Prefer randomUUID, then getRandomValues, with a time/random fallback for client-instance and command ids.
 */

export function randomUuid(): string {
  const cryptoApi = globalThis.crypto as Crypto | undefined;
  if (cryptoApi && typeof cryptoApi.randomUUID === "function") {
    try {
      return cryptoApi.randomUUID();
    } catch {
      // 某些浏览器在非安全上下文里存在但会抛错 / Some browsers expose it but throw outside a secure context.
    }
  }
  if (cryptoApi && typeof cryptoApi.getRandomValues === "function") {
    const bytes = new Uint8Array(16);
    cryptoApi.getRandomValues(bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // 版本 4 / version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 变体 / RFC 4122 variant
    const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
    return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
  }
  // 兜底：没有 CSPRNG 的极旧环境，仅保证 id 唯一 / Fallback for environments without any CSPRNG.
  const chunk = () =>
    Math.floor(Math.random() * 0x10000)
      .toString(16)
      .padStart(4, "0");
  return `${chunk()}${chunk()}-${chunk()}-4${chunk().slice(1)}-${(8 + Math.floor(Math.random() * 4)).toString(16)}${chunk().slice(1)}-${chunk()}${chunk()}${chunk()}`;
}
