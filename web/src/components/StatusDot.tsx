import { Show } from "solid-js";

/** A coloured dot. With a label it says so to a screen reader; without one it is only decoration. */
export function StatusDot(props: { class: string; label?: string }) {
  return (
    <Show when={props.label} fallback={<span class={props.class} aria-hidden="true" />}>
      {(label) => <span class={props.class} role="img" aria-label={label()} />}
    </Show>
  );
}
