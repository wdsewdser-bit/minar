import { For, Show } from "solid-js";
import { rich, t } from "../../i18n/translate.ts";
import type { RevertPreview } from "./revertPreview.ts";

export function RevertPreviewPanel(props: { plan: RevertPreview; stale: boolean }) {
  return (
    <section aria-label={t("Preview of going back")}>
      <p>
        <strong>{t("Goes back to event {seq}", { seq: props.plan.target_through_seq })}</strong>
      </p>
      <Show when={props.stale}>
        <p class="inline-alert">{t("The session has changed. Preview again.")}</p>
      </Show>
      <Show when={props.plan.mode !== "files_only"}>
        <p>
          {t("Messages that leave the context: {removed}, that come back: {restored}. The history stays complete.", {
            removed: props.plan.context_messages_removed,
            restored: props.plan.context_messages_restored,
          })}
        </p>
      </Show>
      <Show when={props.plan.mode !== "context_only"}>
        <p>
          {t("Files to change: {files}, conflicts: {conflicts}.", {
            files: props.plan.path_count,
            conflicts: props.plan.conflict_count,
          })}
        </p>
        <Show when={props.plan.paths.length > 0}>
          <ul>
            <For each={props.plan.paths}>
              {(path) => (
                <li>
                  {path.action === "remove" ? t("Remove") : t("Restore")} <code>{path.path}</code>
                </li>
              )}
            </For>
          </ul>
        </Show>
        <Show when={props.plan.conflict_count > 0}>
          <p class="inline-alert">
            {t("There are conflicts. Solve them and preview again, or let only the conversation go back.")}
          </p>
          <ul>
            <For each={props.plan.conflicts}>
              {(conflict) => (
                <li>{rich("{name}: {value}", { name: <code>{conflict.path}</code>, value: conflict.reason })}</li>
              )}
            </For>
          </ul>
        </Show>
        <Show
          when={
            props.plan.path_count !== props.plan.paths.length ||
            props.plan.conflict_count !== props.plan.conflicts.length
          }
        >
          <p class="inline-alert">
            {t("The list is too long to show all of it. Choose a later message to go back to.")}
          </p>
        </Show>
      </Show>
      <p class="muted">
        {t(
          "The preview changes no file and no message, and it stops no background job. The server checks everything again when you go back.",
        )}
      </p>
    </section>
  );
}
