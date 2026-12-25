import { createSignal, Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import { SettingsCard } from "../../components/SettingsCard.tsx";
import { t } from "../../i18n/translate.ts";
import { AutomationList, type AutomationViewProps, NEW } from "./AutomationList.tsx";

/** The list as a card of the settings page. */
export function AutomationsCard(props: AutomationViewProps) {
  const [editing, setEditing] = createSignal("");
  return (
    <SettingsCard
      title={t("Scheduled tasks")}
      sub={t(
        "A task starts a session of its own, by a schedule or by hand. It can have its own working directory, its own model and a limit of sessions at the same time.",
      )}
      aside={
        <div class="settings-head-actions">
          <button
            type="button"
            class="btn-secondary btn-sm"
            disabled={props.tasks.loading()}
            onClick={() => void props.tasks.refresh()}
          >
            {props.tasks.loading() ? t("Refreshing…") : t("Refresh")}
          </button>
          <Show when={props.tasks.can("save")}>
            <button type="button" class="btn-primary btn-sm" onClick={() => setEditing(NEW)}>
              <Icon name="plus" size={14} />
              <span>{t("New task")}</span>
            </button>
          </Show>
        </div>
      }
    >
      <AutomationList {...props} editing={editing()} onEdit={setEditing} />
    </SettingsCard>
  );
}
