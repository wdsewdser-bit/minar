import { createEffect, createSignal, onCleanup, onMount, Show } from "solid-js";

export function ChildTaskText(props: { text: string; earlier?: boolean }) {
  const [expanded, setExpanded] = createSignal(false);
  const [clipped, setClipped] = createSignal(false);
  let text!: HTMLDivElement;
  // 切到账本页签时整块隐藏，高度为 0；那时重测会把“展开全文”拿掉，切回来又冒出来把最新处顶走。
  // While the tab is hidden the box measures 0; remeasuring then would drop the expand button and shove the bottom on return.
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
          {expanded() ? "收起" : "展开全文"}
        </button>
      </Show>
    </>
  );
}
