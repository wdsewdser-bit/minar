import { createSignal, type JSX, Show } from "solid-js";
import { isFoldOpen, setFoldOpen } from "../lib/foldState.ts";

/** A part of the page that opens on a click. Its body exists only while it is open. */
export function Fold(props: {
  class: string;
  /** Under this id the state outlives the row, which streaming events rebuild. Without one it goes with the row. */
  id?: string;
  /** The state as long as nobody has opened or closed it. */
  initial?: boolean;
  summary: JSX.Element;
  children: JSX.Element;
}) {
  const [own, setOwn] = createSignal<boolean>();
  const open = () => (props.id ? isFoldOpen(props.id, props.initial) : (own() ?? !!props.initial));
  // The event also reports what the page itself has set. Only a change by the user is worth keeping.
  const toggled = (next: boolean) => {
    if (next === open()) return;
    if (props.id) setFoldOpen(props.id, next);
    else setOwn(next);
  };
  return (
    <details class={props.class} open={open()} onToggle={(event) => toggled(event.currentTarget.open)}>
      <summary>{props.summary}</summary>
      <Show when={open()}>{props.children}</Show>
    </details>
  );
}

/** A short text as it came from a server or a tool, closed. */
export function RawText(props: { label: string; text: string }) {
  return (
    <details class="raw">
      <summary>{props.label}</summary>
      <pre>{props.text}</pre>
    </details>
  );
}
