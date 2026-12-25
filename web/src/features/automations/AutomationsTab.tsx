import { createSignal, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { AutomationList, type AutomationViewProps, NEW } from "./AutomationList.tsx";

/** The list as a tab of the inspector. */
export function AutomationsTab(props: AutomationViewProps & { onOpenSettings: () => void }) {
  const [editing, setEditing] = createSignal("");
  return (
    <>
      <div class="sec-head">
        <span>{t("Automations")}</span>
        <div class="settings-head-actions">
          <Show when={props.tasks.can("save")}>
            <button type="button" class="usage-link" onClick={() => setEditing((id) => (id === NEW ? "" : NEW))}>
              {editing() === NEW ? t("Hide") : t("+ New")}
            </button>
          </Show>
          <button type="button" class="op-link" onClick={() => props.onOpenSettings()}>
            {t("Settings")}
          </button>
        </div>
      </div>
      <AutomationList {...props} editing={editing()} onEdit={setEditing} />
    </>
  );
}
