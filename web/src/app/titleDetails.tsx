import type { JSX } from "solid-js";
import { policyLabel } from "../features/approvals/approvals.ts";
import { thinkingLabel } from "../features/models/modelLabels.ts";
import { t } from "../i18n/translate.ts";
import type { AppModel } from "./context.ts";

/** What the title of the open session unfolds to. */
export function titleDetails(app: AppModel): Array<[string, JSX.Element]> {
  const { activeSession, currentTarget, running } = app;
  const s = activeSession();
  if (!s) return [];
  const target = currentTarget();
  return [
    [t("Workspace"), <span class="mono">{s.workspacePath ?? s.workspaceId ?? "default"}</span>],
    [t("Session ID"), <span class="mono">{s.session_id}</span>],
    [t("Tier of the session"), s.baselineTier],
    [t("Tier now"), s.activeTier],
    [
      t("Model now"),
      <span class="mono">
        {target.provider_id || "—"} / {target.model_id || "—"}
      </span>,
    ],
    [t("Effort"), thinkingLabel(target.default_thinking)],
    [t("Permissions"), policyLabel(s.policyId)],
    [t("State"), running() ? t("Running") : t("Idle")],
  ];
}
