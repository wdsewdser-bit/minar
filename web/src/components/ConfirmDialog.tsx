import { createSignal, Show, untrack } from "solid-js";
import { t } from "../i18n/translate.ts";
import { Dialog } from "./Dialog.tsx";

interface Question {
  title: string;
  /** What is lost, or what it takes to get it back. */
  text?: string;
  /** The answer that goes ahead, as a verb. */
  confirm: string;
  /** The answer only leaves something, for example a page. By default it destroys something. */
  harmless?: boolean;
}

const [asked, setAsked] = createSignal<(Question & { answer: (yes: boolean) => void }) | null>(null);

/** Asks before something is lost. Closing the question in any way but the confirm button means no. */
export function confirmDialog(question: Question): Promise<boolean> {
  untrack(asked)?.answer(false);
  return new Promise((resolve) => {
    setAsked({
      ...question,
      answer: (yes) => {
        setAsked(null);
        resolve(yes);
      },
    });
  });
}

/** Shows the question of `confirmDialog`. The page has one, after all other layers, so that it covers them. */
export function ConfirmHost() {
  return (
    <Show when={asked()} keyed>
      {(question) => (
        <Dialog
          title={question.title}
          onClose={() => question.answer(false)}
          footer={
            <>
              <button type="button" class="btn-secondary" onClick={() => question.answer(false)}>
                {t("Cancel")}
              </button>
              <button
                type="button"
                class={question.harmless ? "btn-primary" : "btn-danger"}
                onClick={() => question.answer(true)}
              >
                {question.confirm}
              </button>
            </>
          }
        >
          <Show when={question.text}>
            <p>{question.text}</p>
          </Show>
        </Dialog>
      )}
    </Show>
  );
}
