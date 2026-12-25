import { t } from "../../i18n/translate.ts";
/** The limit that counts when neither the model nor the server settings name one. */
export const DEFAULT_OUTPUT_TOKENS = 131_072;

export type OutputLimitSource = "override" | "known" | "default";

export function outputSourceLabel(src?: OutputLimitSource): string {
  if (src === "override") return t("own setting");
  if (src === "known") return t("known limit");
  if (src === "default") return t("global default");
  return "";
}
