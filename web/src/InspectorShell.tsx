import { createEffect, type JSX, onCleanup, Show } from "solid-js";
import { InspectorTabs, type InspectorTabsProps } from "./InspectorTabs.tsx";
import { registerModal } from "./modalStack.ts";

/** Frame of the inspector: a column beside the chat, or a modal drawer over it where the window has no room for both. */
export function InspectorShell(
  props: InspectorTabsProps & {
    docked: boolean;
    /** Leaves a detail view inside the panel; false when there is none, so Escape closes the drawer. */
    onBack?: () => boolean;
    children: JSX.Element;
  },
) {
  let panel: HTMLElement | undefined;
  createEffect(() => {
    if (props.docked) return;
    const modal = registerModal({
      root: () => panel,
      close: () => props.onClose(),
      back: () => props.onBack?.() ?? false,
      initial: "[role=tab][aria-selected=true]",
    });
    onCleanup(modal.dispose);
  });
  const layer = () => (props.docked ? {} : { role: "dialog" as const, "aria-modal": "true" as const, tabindex: -1 });
  return (
    <>
      <Show when={!props.docked}>
        <div class="panel-scrim" aria-hidden="true" onClick={() => props.onClose()} />
      </Show>
      <aside
        ref={panel}
        class={`wb-inspector${props.docked ? " docked" : " drawer"}`}
        aria-label="工作台检查器"
        {...layer()}
      >
        <InspectorTabs active={props.active} counts={props.counts} onTab={props.onTab} onClose={props.onClose} />
        <div class="insp-body" id="insp-panel" role="tabpanel" aria-labelledby={`insp-tab-${props.active}`}>
          {props.children}
        </div>
      </aside>
    </>
  );
}
