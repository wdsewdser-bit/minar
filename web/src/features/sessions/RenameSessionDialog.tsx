import { Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { t } from "../../i18n/translate.ts";
import type { createSessionRename } from "./createSessionRename.ts";

export function RenameSessionDialog(props: { rename: ReturnType<typeof createSessionRename> }) {
  const { target, text, setText, saving, close, submit } = props.rename;
  return (
    <Show when={target()}>
      <Dialog
        title={t("Rename the session")}
        as="form"
        busy={saving()}
        onClose={close}
        onSubmit={(e) => void submit(e)}
        footer={
          <>
            <button type="button" class="btn-secondary" disabled={saving()} onClick={close}>
              {t("Cancel")}
            </button>
            <button type="submit" class="btn-primary" disabled={saving() || !text().trim()}>
              {saving() ? t("Saving…") : t("Save")}
            </button>
          </>
        }
      >
        <label class="field">
          <span>{t("Title of the session")}</span>
          <input type="text" value={text()} onInput={(e) => setText(e.currentTarget.value)} />
        </label>
      </Dialog>
    </Show>
  );
}
