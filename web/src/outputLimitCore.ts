/** 输出上限（max_tokens）输入解析与来源文案 / Output-limit input parsing and source labels. */
export const MIN_OUTPUT_TOKENS = 256;
export const MAX_OUTPUT_TOKENS = 2_000_000;
export const DEFAULT_OUTPUT_TOKENS = 131_072;

export type OutputLimitSource = "override" | "known" | "default";

/** 空串=清除（null）；支持 k 后缀（128k=128000）/ Empty clears; k suffix means thousands. */
export function parseOutputLimitInput(raw: string): { ok: true; value: number | null } | { ok: false; error: string } {
  const s = raw.trim();
  if (!s) return { ok: true, value: null };
  const m = /^([0-9]+(?:\.[0-9]+)?)\s*([kK])?$/.exec(s);
  if (!m) return { ok: false, error: "请输入正整数或带 k 后缀的数值（如 128k）" };
  const scaled = m[2] ? Number(m[1]) * 1000 : Number(m[1]);
  if (!Number.isFinite(scaled) || Math.round(scaled) !== scaled)
    return { ok: false, error: "换算后的 token 数必须是整数" };
  if (scaled < MIN_OUTPUT_TOKENS || scaled > MAX_OUTPUT_TOKENS) {
    return { ok: false, error: `范围需在 ${MIN_OUTPUT_TOKENS} ~ ${MAX_OUTPUT_TOKENS} token 之间` };
  }
  return { ok: true, value: scaled };
}

export function formatOutputLimit(n: number | null | undefined): string {
  if (n == null) return "";
  return n >= 1000 && n % 1000 === 0 ? `${n / 1000}k` : String(n);
}

export function outputSourceLabel(src?: OutputLimitSource): string {
  if (src === "override") return "单独设置";
  if (src === "known") return "已知能力";
  if (src === "default") return "全局默认";
  return "";
}
