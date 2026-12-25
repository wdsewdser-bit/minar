import { For, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { t } from "../../i18n/translate.ts";
import type { RevertMode } from "../../types.ts";
import type { Revert } from "./createRevert.ts";
import { RevertPreviewPanel } from "./RevertPreviewPanel.tsx";

const MODES: Array<[mode: RevertMode, label: string, text: string]> = [
  [
    "context_only",
    t("Conversation only"),
    t(
      "The conversation goes back to before this message, files stay as they are. You can undo it until you send the next message.",
    ),
  ],
  [
    "files_only",
    t("Files only"),
    t("The files go back to the checkpoint before this turn, the conversation stays as it is."),
  ],
  ["both", t("Conversation and files"), t("Both the conversation and the files go back.")],
];

/** Asks what to take back and shows the server's plan. The dialog is the confirmation, there is no second question. */
export function RevertDialog(props: { revert: Revert }) {
  return (
    <Show when={props.revert.target()}>
      {(target) => (
        <Dialog
          title={t("Go back to before turn {turn}", { turn: target().turn })}
          wide
          busy={props.revert.reverting()}
          onClose={props.revert.close}
          footer={<RevertButtons revert={props.revert} />}
        >
          <p class="row-d">{t("This message and the turns after it are undone.")}</p>
          <blockquote class="quote">
            {target().text.length > 160 ? target().text.slice(0, 160) + "…" : target().text}
          </blockquote>
          <Show when={props.revert.reviewed()} keyed>
            {(review) => <RevertPreviewPanel plan={review.plan} stale={props.revert.outdated()} />}
          </Show>
          <Show when={props.revert.problem()}>
            <p class="inline-alert" role="alert">
              {props.revert.problem()}
            </p>
          </Show>
          <Show when={props.revert.running()}>
            <p class="inline-alert">{t("A turn is running. Stop it before you go back.")}</p>
          </Show>
          <Show when={!props.revert.supported()}>
            <p class="inline-alert">{t("This server cannot go back.")}</p>
          </Show>
          <Show when={!props.revert.allowed("both")}>
            <p class="inline-alert">
              {t(
                "This device may not restore files (right “exec”), so only the conversation can go back. To restore files, sign in as administrator on the computer itself.",
              )}
            </p>
          </Show>
          <ModeChoice revert={props.revert} />
        </Dialog>
      )}
    </Show>
  );
}

function RevertButtons(props: { revert: Revert }) {
  return (
    <>
      <button type="button" class="btn-secondary" disabled={props.revert.reverting()} onClick={props.revert.close}>
        {t("Cancel")}
      </button>
      <Show when={props.revert.previewSupported()}>
        <button
          type="button"
          class="btn-secondary"
          disabled={!props.revert.canPreview()}
          onClick={() => void props.revert.preview()}
        >
          {props.revert.reading()
            ? t("Preparing the preview…")
            : props.revert.reviewed()
              ? t("Preview again")
              : t("Preview the changes")}
        </button>
      </Show>
      <button
        type="button"
        class="btn-danger"
        disabled={!props.revert.canConfirm()}
        onClick={() => void props.revert.confirm()}
      >
        {props.revert.reverting() ? t("Going back…") : t("Go back now")}
      </button>
    </>
  );
}

function ModeChoice(props: { revert: Revert }) {
  return (
    <div class="choice-list" role="radiogroup" aria-label={t("What goes back")}>
      <For each={MODES}>
        {([mode, label, text]) => {
          const blocked = () => !props.revert.allowed(mode);
          const chosen = () => props.revert.mode() === mode;
          return (
            <label class={`choice${chosen() ? " on" : ""}${blocked() ? " disabled" : ""}`}>
              <input
                type="radio"
                name="revert-mode"
                value={mode}
                checked={chosen()}
                disabled={blocked()}
                onChange={() => props.revert.choose(mode)}
              />
              <span>
                <b>{label}</b>
                <small>{blocked() ? t("Needs the right to restore files") : text}</small>
              </span>
            </label>
          );
        }}
      </For>
    </div>
  );
}
