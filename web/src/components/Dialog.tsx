import { type JSX, onCleanup, Show } from "solid-js";
import { registerModal } from "../lib/modalStack.ts";
import { Backdrop } from "./Backdrop.tsx";

/** 模态对话框：由顶层处理焦点与 Esc / The active modal owns focus and Escape. */
export function Dialog(props: {
  title: string;
  onClose: () => void;
  busy?: boolean;
  children: JSX.Element;
  footer?: JSX.Element;
  wide?: boolean;
  as?: "form";
  onSubmit?: (e: Event) => void;
}) {
  let card: HTMLElement | undefined;
  const modal = registerModal({ root: () => card, close: () => props.onClose(), busy: () => !!props.busy });
  onCleanup(modal.dispose);
  const closeFromOutside = () => {
    if (!props.busy && modal.isTop()) props.onClose();
  };
  const titleId = `dlg-${Math.random().toString(36).slice(2, 8)}`;
  const body = (
    <>
      <h3 id={titleId} class="dialog-title">
        {props.title}
      </h3>
      <div class="dialog-body">{props.children}</div>
      <Show when={props.footer}>
        <div class="dialog-actions">{props.footer}</div>
      </Show>
    </>
  );
  return (
    <div class="modal-backdrop">
      <Backdrop onClose={closeFromOutside} />
      <Show
        when={props.as === "form"}
        fallback={
          <div
            ref={(el) => (card = el)}
            class={props.wide ? "dialog wide" : "dialog"}
            tabindex={-1}
            role="dialog"
            aria-modal="true"
            aria-labelledby={titleId}
          >
            {body}
          </div>
        }
      >
        <form
          ref={(el) => (card = el)}
          class={props.wide ? "dialog wide" : "dialog"}
          tabindex={-1}
          role="dialog"
          aria-modal="true"
          aria-labelledby={titleId}
          onSubmit={(e) => props.onSubmit?.(e)}
        >
          {body}
        </form>
      </Show>
    </div>
  );
}
