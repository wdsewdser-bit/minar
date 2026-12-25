import { createEffect, createSignal, type JSX, onCleanup, Show } from "solid-js";
import { Backdrop } from "../../components/Backdrop.tsx";
import { Icon } from "../../components/Icon.tsx";
import { t } from "../../i18n/translate.ts";
import { registerModal } from "../../lib/modalStack.ts";
import { PANEL_DOCK_QUERY } from "../../lib/prefs.ts";
import { InspectorTabs, type InspectorTabsProps } from "./InspectorTabs.tsx";

/** Whether the window has room for the inspector beside the chat. */
export function createDocked() {
  const query = typeof matchMedia === "function" ? matchMedia(PANEL_DOCK_QUERY) : undefined;
  const [docked, setDocked] = createSignal(query?.matches ?? true);
  if (query) {
    const update = () => setDocked(query.matches);
    query.addEventListener("change", update);
    onCleanup(() => query.removeEventListener("change", update));
  }
  return docked;
}

/** Frame of the inspector: a column beside the chat, or a modal drawer over it where the window has no room for both. */
export function InspectorShell(
  props: InspectorTabsProps & {
    docked: boolean;
    /** Leaves a detail view inside the panel; false when there is none, so Escape closes the drawer. */
    onBack?: () => boolean;
    /** Requests that wait in the chat, which the drawer covers. */
    approvals: number;
    onApprovals: () => void;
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
        <Backdrop class="panel-scrim" onClose={props.onClose} />
      </Show>
      <aside
        ref={panel}
        class={`wb-inspector${props.docked ? " docked" : " drawer"}`}
        aria-label={t("Inspector panel")}
        {...layer()}
      >
        <InspectorTabs active={props.active} counts={props.counts} onTab={props.onTab} onClose={props.onClose} />
        <Show when={!props.docked}>
          <div class="insp-approvals" role="status">
            <Show when={props.approvals > 0}>
              <button type="button" onClick={() => props.onApprovals()}>
                <Icon name="shield" size={13} />
                {t("{n} waiting for approval", { n: props.approvals })}
              </button>
            </Show>
          </div>
        </Show>
        <div class="insp-body" id="insp-panel" role="tabpanel" aria-labelledby={`insp-tab-${props.active}`}>
          {props.children}
        </div>
      </aside>
    </>
  );
}
