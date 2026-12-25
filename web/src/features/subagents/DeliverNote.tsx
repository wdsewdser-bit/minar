import { t } from "../../i18n/translate.ts";
import { DELIVER_AFTER_TURN_HINT } from "./subagents.ts";

/** The child is done, but its result reaches the parent only when the parent's current turn ends. */
export function DeliverNote() {
  return (
    <div class="subagent-deliver">
      <span>{t("Done, the main session does not have the result yet")}</span>
      <span class="subagent-deliver-hint" title={DELIVER_AFTER_TURN_HINT}>
        {t("· it gets it after its turn")}
      </span>
    </div>
  );
}
