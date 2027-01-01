import { createSignal, type JSX, onCleanup, Show } from "solid-js";
import { Portal } from "solid-js/web";
import { t } from "../i18n/translate.ts";
import { registerPopoverOwner } from "../lib/modalStack.ts";
import {
  computePopoverStyle,
  MENU_NAV_SELECTOR,
  type PopoverPlacement,
  popoverInteractions,
} from "./popoverPosition.ts";

export type Placement = PopoverPlacement;

const FOCUSABLE =
  "button:not([disabled]),[href],input:not([disabled]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex='-1'])";

/**
 * Popover opened by a click: Escape or a click outside closes it and gives the focus back to the button. It
 * needs no hover, so it works by touch and keyboard.
 */
export function Popover(props: {
  label: JSX.Element;
  ariaLabel: string;
  /** What the button shows now. A screen reader reads the label instead of the content, so it needs this in words. */
  value?: string;
  title?: string;
  triggerClass?: string;
  panelClass?: string;
  placement?: Placement;
  disabled?: boolean;
  /** What opens, if not a dialog. The content then has this role itself, and the label. */
  role?: "menu" | "listbox";
  width?: number;
  /** Selector focused first on open. */
  focusSelector?: string;
  /** Keep open on viewport changes and dismiss on outside click rather than pointerdown. */
  explicitDismissal?: boolean;
  children: (close: () => void) => JSX.Element;
}) {
  const [open, setOpen] = createSignal(false);
  const [pos, setPos] = createSignal<JSX.CSSProperties>({});
  let trigger: HTMLButtonElement | undefined;
  let panel: HTMLDivElement | undefined;

  const place = () => {
    if (!trigger) return;
    setPos(
      computePopoverStyle(
        trigger.getBoundingClientRect(),
        { width: window.innerWidth, height: window.innerHeight },
        { placement: props.placement, width: props.width },
      ),
    );
  };

  const close = (restoreFocus = true) => {
    if (!open()) return;
    setOpen(false);
    detach();
    if (restoreFocus) trigger?.focus();
  };

  const isInPanel = (target: EventTarget | null) => target instanceof Node && !!panel?.contains(target);
  const interactions = popoverInteractions({
    isOpen: open,
    close,
    contains: (target) => isInPanel(target) || (target instanceof Node && !!trigger?.contains(target)),
    isInPanel,
    movesTrigger: (target) => !(target instanceof Node) || (!!trigger && target.contains(trigger)),
    reposition: place,
    explicitDismissal: () => props.explicitDismissal === true,
    open: () => {
      place();
      setOpen(true);
      attach();
      queueMicrotask(() => {
        if (!open()) return;
        const item =
          panel?.querySelector<HTMLElement>(props.focusSelector ?? FOCUSABLE) ??
          panel?.querySelector<HTMLElement>(FOCUSABLE);
        item?.focus({ preventScroll: props.explicitDismissal === true });
      });
    },
  });
  const onOutside = (e: Event) => interactions.outside(e.target);
  const onKey = (e: KeyboardEvent) => {
    if (e.key === "Escape" && interactions.escape()) {
      e.stopPropagation();
      return;
    }
    if (
      (props.role === "menu" || props.role === "listbox") &&
      (e.key === "ArrowDown" || e.key === "ArrowUp") &&
      panel
    ) {
      const items = Array.from(panel.querySelectorAll<HTMLElement>(MENU_NAV_SELECTOR));
      if (items.length === 0) return;
      e.preventDefault();
      const at = items.indexOf(document.activeElement as HTMLElement);
      const next = e.key === "ArrowDown" ? (at + 1) % items.length : (at - 1 + items.length) % items.length;
      items[next]?.focus();
    }
  };
  const onViewport = (e: Event) => interactions.viewport(e.target);
  const attach = () => {
    document.addEventListener(props.explicitDismissal ? "click" : "pointerdown", onOutside, true);
    document.addEventListener("keydown", onKey, true);
    window.addEventListener("resize", onViewport);
    window.addEventListener("scroll", onViewport, true);
  };
  const detach = () => {
    if (typeof document === "undefined") return;
    document.removeEventListener("click", onOutside, true);
    document.removeEventListener("pointerdown", onOutside, true);
    document.removeEventListener("keydown", onKey, true);
    window.removeEventListener("resize", onViewport);
    window.removeEventListener("scroll", onViewport, true);
  };
  onCleanup(detach);

  const panelEl = () => {
    const box = {
      ref: (el: HTMLDivElement) => {
        panel = el;
        if (trigger) registerPopoverOwner(el, trigger);
      },
      get class() {
        return `popover ${props.panelClass ?? ""}`;
      },
      get style() {
        return pos();
      },
    };
    const content = props.children(() => close());
    if (props.role) return <div {...box}>{content}</div>;
    return (
      <div {...box} role="dialog" aria-label={props.ariaLabel}>
        {content}
      </div>
    );
  };

  return (
    <>
      <button
        ref={trigger}
        type="button"
        class={props.triggerClass ?? "btn-ghost"}
        aria-label={props.value ? t("{name}: {value}", { name: props.ariaLabel, value: props.value }) : props.ariaLabel}
        aria-haspopup={props.role ?? "dialog"}
        aria-expanded={open()}
        title={props.title}
        disabled={props.disabled}
        onClick={(e) => {
          e.stopPropagation();
          interactions.toggle();
        }}
      >
        {props.label}
      </button>
      <Show when={open()}>
        <Portal>
          <Show when={trigger?.closest?.(".alt-stock-settings")} fallback={panelEl()}>
            <div class="alt-stock-settings alt-stock-portal">{panelEl()}</div>
          </Show>
        </Portal>
      </Show>
    </>
  );
}
