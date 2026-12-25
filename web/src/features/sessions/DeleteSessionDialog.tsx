import { Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { rich, t } from "../../i18n/translate.ts";
import type { createSessionDeletion } from "./createSessionDeletion.ts";

export function DeleteSessionDialog(props: { deletion: ReturnType<typeof createSessionDeletion> }) {
  const { target, deleting, close, confirm } = props.deletion;
  return (
    <Show when={target()}>
      {(session) => (
        <Dialog
          title={t("Delete the session?")}
          busy={deleting()}
          onClose={close}
          footer={
            <>
              <button type="button" class="btn-secondary" disabled={deleting()} onClick={close}>
                {t("Cancel")}
              </button>
              <button type="button" class="btn-danger" disabled={deleting()} onClick={() => void confirm()}>
                {deleting() ? t("Deleting…") : t("Delete permanently")}
              </button>
            </>
          }
        >
          <p>
            {rich("Delete “{title}” permanently?", {
              title: <strong>{session().title || t("Untitled session")}</strong>,
            })}
          </p>
          <p class="row-d">
            {t(
              "All of it is removed for good: events, messages, checkpoints, ledger, working set and the file contents that nothing else uses. If you only want it out of the way, archive it instead.",
            )}
          </p>
        </Dialog>
      )}
    </Show>
  );
}
