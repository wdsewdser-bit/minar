/** The limit that counts when neither the model nor the server settings name one. */
export const DEFAULT_OUTPUT_TOKENS = 131_072;

export type OutputLimitSource = "override" | "known" | "default";

export function outputSourceLabel(src?: OutputLimitSource): string {
  if (src === "override") return "单独设置";
  if (src === "known") return "已知能力";
  if (src === "default") return "全局默认";
  return "";
}
