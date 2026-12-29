import { createMemo, Show } from "solid-js";
import { createLazyPage, LazyPage } from "../components/LazyPage.tsx";
import { InspectorShell } from "../features/inspector/InspectorShell.tsx";
import { isActiveJob } from "../features/inspector/jobs.ts";
import { t } from "../i18n/translate.ts";
import { inspectorOpenPref, inspectorTabPref } from "../lib/prefs.ts";
import { useApp } from "./context.ts";

const content = createLazyPage(() => import("./InspectorContent.tsx"));

/** The inspector beside the chat, joined to the open session. The tabs and their numbers are there at once. */
export function InspectorDock() {
  const {
    activeSession,
    automations,
    closeInspector,
    docked,
    inspectorData,
    ledgerCount,
    openInspectorTab,
    pendingPermissions,
    showApprovals,
    subagents,
  } = useApp();
  const counts = createMemo(() => ({
    diff: inspectorData.diffFiles().length,
    jobs: inspectorData.jobs().filter(isActiveJob).length,
    agents: subagents.runningSubagents() || subagents.subagentCount(),
    ledger: ledgerCount(),
    auto: automations.enabledCount(),
  }));
  // The start page has no session these tabs could show.
  const nothingToShow = () => docked() && !activeSession() && !["context", "auto"].includes(inspectorTabPref());
  return (
    <Show when={inspectorOpenPref() && !nothingToShow()}>
      <InspectorShell
        docked={docked()}
        active={inspectorTabPref()}
        counts={counts()}
        onTab={(tab) => openInspectorTab(tab)}
        onClose={closeInspector}
        approvals={pendingPermissions().length}
        onApprovals={showApprovals}
        onBack={() => {
          if (inspectorTabPref() !== "agents" || !subagents.childView()) return false;
          subagents.closeChildSession();
          return true;
        }}
      >
        <LazyPage name={t("Inspector")} page={content}>
          {({ InspectorContent }) => <InspectorContent />}
        </LazyPage>
      </InspectorShell>
    </Show>
  );
}
