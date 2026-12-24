import type { JSX } from "solid-js";
import { policyLabel } from "../features/approvals/approvals.ts";
import { thinkingLabel } from "../features/models/modelLabels.ts";
import type { AppModel } from "./context.ts";

/** What the title of the open session unfolds to. */
export function titleDetails(app: AppModel): Array<[string, JSX.Element]> {
  const { activeSession, running, sessionCrud } = app;
  const s = activeSession();
  if (!s) return [];
  const t = sessionCrud.currentTarget();
  return [
    ["工作区", <span class="mono">{s.workspacePath ?? s.workspaceId ?? "default"}</span>],
    ["会话 ID", <span class="mono">{s.session_id}</span>],
    ["基准档位", s.baselineTier],
    ["当前档位", s.activeTier],
    [
      "生效模型",
      <span class="mono">
        {t.provider_id || "—"} / {t.model_id || "—"}
      </span>,
    ],
    ["思考", thinkingLabel(t.default_thinking)],
    ["权限", policyLabel(s.policyId)],
    ["状态", running() ? "运行中" : "空闲"],
  ];
}
