import { type JSX, Show } from "solid-js";
import { t } from "../i18n/translate.ts";
import { explainError } from "../lib/errors.ts";
import { RawText } from "./Fold.tsx";
import { Icon } from "./Icon.tsx";

/** What went wrong and what to do about it, with the original text one click away. */
export function ErrorText(props: { message: string; label?: string }) {
  return (
    <>
      {explainError(props.message)}
      <Show when={props.message}>
        <RawText label={props.label ?? t("Original message")} text={props.message} />
      </Show>
    </>
  );
}

/** An error at its place in the conversation. */
export function ErrorNote(props: {
  message: string;
  /** Stands before the explanation. */
  lead?: string;
  label?: string;
  /** What the user can do about it. */
  children?: JSX.Element;
}) {
  return (
    <div class="inline-alert" role="alert">
      <Icon name="alert" size={15} />
      <div>
        {props.lead}
        <ErrorText message={props.message} label={props.label} />
        {props.children}
      </div>
    </div>
  );
}
