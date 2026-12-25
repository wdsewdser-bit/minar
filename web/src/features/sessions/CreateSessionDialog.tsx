import { Show } from "solid-js";
import { Choices } from "../../components/Choices.tsx";
import { Dialog } from "../../components/Dialog.tsx";
import { Select } from "../../components/Select.tsx";
import { serverText } from "../../i18n/serverText.ts";
import { count, t } from "../../i18n/translate.ts";
import { workspaceOptionLabel } from "../../state/selectors.ts";
import type { WorkspaceInfo } from "../../types.ts";
import type { createNewSession } from "./createNewSession.ts";

export function CreateSessionDialog(props: {
  newSession: ReturnType<typeof createNewSession>;
  workspaces: WorkspaceInfo[];
}) {
  const form = props.newSession;
  return (
    <Show when={form.dialogOpen()}>
      <Dialog
        title={t("New session")}
        as="form"
        busy={form.creating()}
        onClose={form.closeDialog}
        onSubmit={(e) => void form.submit(e)}
        footer={
          <>
            <button type="button" class="btn-secondary" disabled={form.creating()} onClick={form.closeDialog}>
              {t("Cancel")}
            </button>
            <button type="submit" class="btn-primary" disabled={form.creating()}>
              {form.creating() ? t("Creating…") : t("Create")}
            </button>
          </>
        }
      >
        <label class="field">
          <span>{t("Title (optional)")}</span>
          <input
            type="text"
            placeholder={t("Leave it empty for a default title")}
            value={form.title()}
            onInput={(e) => form.setTitle(e.currentTarget.value)}
          />
        </label>
        <div class="field">
          <span>{t("Working directory")}</span>
          <Choices
            label={t("How to choose the working directory")}
            class="segmented"
            options={["existing", "custom"]}
            value={form.workspaceMode()}
            onChange={(mode) => {
              form.setWorkspaceMode(mode);
              form.clearError();
            }}
          >
            {(mode) => (mode === "existing" ? t("Known workspaces") : t("Enter a path"))}
          </Choices>
          <Show
            when={form.workspaceMode() === "existing"}
            fallback={
              <>
                <input
                  type="text"
                  aria-label={t("Path of the working directory")}
                  placeholder={t("For example D:\\Projects\\my-repo")}
                  value={form.workspacePath()}
                  onInput={(e) => form.setWorkspacePath(e.currentTarget.value)}
                />
                <span class="row-d">{t("The server checks whether it exists")}</span>
              </>
            }
          >
            <Select
              ariaLabel={t("Choose a known workspace")}
              class="full"
              width={400}
              value={form.workspaceId()}
              onChange={form.setWorkspaceId}
              options={props.workspaces.map((ws) => ({
                value: ws.workspace_id,
                label: workspaceOptionLabel(ws),
                hint: ws.session_count ? count(ws.session_count, "{n} session", "{n} sessions") : undefined,
                disabled: ws.exists === false,
              }))}
            />
          </Show>
        </div>
        <label class="inline-field">
          <input type="checkbox" checked={form.ultra()} onChange={(e) => form.setUltra(e.currentTarget.checked)} />
          {t("Create it in Ultra mode (at the default tier of main sessions)")}
        </label>
        <Show when={form.error()}>
          <p class="inline-alert" role="alert">
            {serverText(form.error())}
          </p>
        </Show>
      </Dialog>
    </Show>
  );
}
