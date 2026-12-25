import { createSignal } from "solid-js";
import { confirmDialog } from "../components/ConfirmDialog.tsx";
import { createDocked } from "../features/inspector/InspectorShell.tsx";
import type { WorkbenchTab } from "../features/inspector/types.ts";
import type { SettingsSection } from "../features/settings/settingsIndex.ts";
import type { createSubagentSync } from "../features/subagents/createSubagentSync.ts";
import { t } from "../i18n/translate.ts";
import { inspectorOpenPref, inspectorTabPref, setInspectorOpenPref, setInspectorTabPref } from "../lib/prefs.ts";

/** Which page, sheet and inspector tab is shown, and the ways between them. */
export function createNavigation(deps: {
  /** Made later, because it follows the open tab. */
  subagents: () => Pick<ReturnType<typeof createSubagentSync>, "childView" | "openChildSession" | "closeChildSession">;
}) {
  const [view, setView] = createSignal<"chat" | "settings">("chat");
  const [settingsSection, setSettingsSection] = createSignal<SettingsSection>("features");
  const [settingsDirty, setSettingsDirty] = createSignal(false);
  const [cmdOpen, setCmdOpen] = createSignal(false);
  const [sheet, setSheet] = createSignal<null | "sessions" | "controls" | "quota">(null);

  const openSettings = (section: SettingsSection = settingsSection()) => {
    setSettingsSection(section);
    setView("settings");
    setSheet(null);
  };
  /** Back to the chat. When that would lose drafts the user is asked first; `then` runs only after a yes. */
  const leaveSettings = (then?: () => void) => {
    const leave = () => {
      setSettingsDirty(false);
      setView("chat");
      then?.();
    };
    if (!settingsDirty()) return leave();
    void confirmDialog({
      title: t("Leave without saving?"),
      text: t("The settings have changes that are not saved. If you leave, they are lost."),
      confirm: t("Leave without saving"),
    }).then((yes) => yes && leave());
  };

  const openInspectorTab = (tab: WorkbenchTab) => {
    setInspectorTabPref(tab);
    setInspectorOpenPref(true);
    if (tab !== "agents") deps.subagents().closeChildSession();
  };
  const closeInspector = () => {
    setInspectorOpenPref(false);
    deps.subagents().closeChildSession();
  };
  const showInspectorTab = (tab: WorkbenchTab) => {
    leaveSettings(() => openInspectorTab(tab));
  };
  const inspectorShows = (tab: WorkbenchTab) => view() === "chat" && inspectorOpenPref() && inspectorTabPref() === tab;
  const ledgerOpen = () => inspectorShows("ledger");
  const agentsTabOpen = () => inspectorShows("agents");
  const docked = createDocked();
  /** From the drawer, which covers the chat, to the request that waits there. */
  const showApprovals = () => {
    closeInspector();
    // The drawer gives the focus back to its opener first.
    queueMicrotask(() => document.querySelector<HTMLElement>(".approvals")?.focus());
  };

  const subagentListOpen = () => agentsTabOpen() && !deps.subagents().childView();
  const openSubagentList = () => {
    openInspectorTab("agents");
    deps.subagents().closeChildSession();
  };
  const toggleSubagentList = () => (subagentListOpen() ? setInspectorOpenPref(false) : openSubagentList());
  const toggleLedger = () => (ledgerOpen() ? setInspectorOpenPref(false) : openInspectorTab("ledger"));
  const openSubagent = (childId: string) => {
    openInspectorTab("agents");
    void deps.subagents().openChildSession(childId);
  };

  return {
    view,
    settingsSection,
    setSettingsSection,
    settingsDirty,
    setSettingsDirty,
    cmdOpen,
    setCmdOpen,
    sheet,
    setSheet,
    openSettings,
    leaveSettings,
    openInspectorTab,
    closeInspector,
    showInspectorTab,
    ledgerOpen,
    agentsTabOpen,
    docked,
    showApprovals,
    subagentListOpen,
    openSubagentList,
    toggleSubagentList,
    toggleLedger,
    openSubagent,
  };
}
