import { type JSX, onCleanup, Show } from "solid-js";
import { t } from "../i18n/translate.ts";
import { registerModal } from "../lib/modalStack.ts";
import { Backdrop } from "./Backdrop.tsx";
import { Icon } from "./Icon.tsx";

/** Mobile bottom sheet with back/close and focus restore. */
export function Sheet(props: { title: string; onClose: () => void; onBack?: () => void; children: JSX.Element }) {
  let el: HTMLDivElement | undefined;
  const modal = registerModal({ root: () => el, close: () => props.onClose(), initial: ".sheet-head button" });
  onCleanup(modal.dispose);
  return (
    <div class="sheet-layer">
      <Backdrop
        class="scrim"
        onClose={() => {
          if (modal.isTop()) props.onClose();
        }}
      />
      <div ref={el} class="sheet" tabindex={-1} role="dialog" aria-modal="true" aria-label={props.title}>
        <div class="grab" aria-hidden="true" />
        <div class="sheet-head">
          <Show when={props.onBack} fallback={<span class="sheet-spacer" />}>
            <button type="button" class="icon-btn touch" aria-label={t("Back")} onClick={() => props.onBack?.()}>
              <Icon name="back" size={18} />
            </button>
          </Show>
          <strong>{props.title}</strong>
          <button type="button" class="icon-btn touch" aria-label={t("Close")} onClick={() => props.onClose()}>
            <Icon name="close" size={18} />
          </button>
        </div>
        <div class="sheet-body">{props.children}</div>
      </div>
    </div>
  );
}
