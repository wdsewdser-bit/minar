import { createEffect, createSignal, onCleanup, onMount, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";

export function ChildTaskText(props: { text: string; earlier?: boolean }) {
  const [expanded, setExpanded] = createSignal(false);
  const [clipped, setClipped] = createSignal(false);
  let text!: HTMLDivElement;
  // While the tab is hidden the box measures 0; remeasuring then would drop the expand button and shove the
  // bottom on return.
  const measure = () => {
    if (!expanded() && text.clientHeight > 0) setClipped(text.scrollHeight > text.clientHeight + 1);
  };
  onMount(() => {
    const observer = new ResizeObserver(measure);
    observer.observe(text);
    onCleanup(() => observer.disconnect());
  });
  createEffect(() => {
    props.text;
    expanded();
    queueMicrotask(measure);
  });
  return (
    <>
      <div
        ref={text}
        class={props.earlier ? "cs-task-text child-session-pre" : "cs-task-text"}
        classList={{ clamp: !expanded() }}
      >
        {props.text}
      </div>
      <Show when={expanded() || clipped()}>
        <button type="button" class="cs-expand" aria-expanded={expanded()} onClick={() => setExpanded(!expanded())}>
          {expanded() ? t("Hide") : t("Show all")}
        </button>
      </Show>
    </>
  );
}
