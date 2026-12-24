import { createSignal } from "solid-js";
import { trapFocusTarget } from "./focusTrap.ts";
import { createModalHistory } from "./modalHistory.ts";
import { randomUuid } from "./uuid.ts";

// Listen from startup, even if no new modal is opened after reload.
function connectHistory() {
  if (typeof window === "undefined" || !window.history?.pushState) return;
  const history = createModalHistory({ history: window.history, token: randomUuid() });
  window.addEventListener("popstate", (event) => history.popstate(event.state));
  return history;
}
const modalHistory = connectHistory();
/** One step in the browser history, so that Back closes the layer. Returns how to leave it. */
export function openHistoryLayer(close: () => void, busy?: () => boolean): () => void {
  return modalHistory?.open(close, busy) ?? (() => {});
}

interface ModalOptions {
  root: () => HTMLElement | undefined;
  close: () => void;
  busy?: () => boolean;
  /** Undoes one step inside the layer; Escape closes the layer only when this returns false. */
  back?: () => boolean;
  initial?: string;
}
interface Entry extends ModalOptions {
  previous: HTMLElement | null;
}

const stack: Entry[] = [];
const top = () => stack.at(-1);
const [hasActiveModal, setHasActiveModal] = createSignal(false);

export { hasActiveModal };

const popoverOwners = new WeakMap<HTMLElement, HTMLElement>();
/** Record which trigger owns a portaled popover so modal focus trapping allows focus inside it. */
export function registerPopoverOwner(panel: HTMLElement, trigger: HTMLElement) {
  popoverOwners.set(panel, trigger);
}
function isOwnedPopoverTarget(target: EventTarget | null, root: HTMLElement): boolean {
  if (!(target instanceof Element)) return false;
  const pop = target.closest<HTMLElement>(".popover:not([hidden])");
  if (!pop) return false;
  const owner = popoverOwners.get(pop);
  return !!owner && root.contains(owner);
}
const focusable =
  'a[href],button,input:not([type="hidden"]),select,textarea,details > summary:first-child,[tabindex],[contenteditable="true"]';

function candidates(root: HTMLElement) {
  return Array.from(root.querySelectorAll<HTMLElement>(focusable)).filter(
    (el) =>
      el.tabIndex >= 0 &&
      !el.matches(":disabled") &&
      !el.closest("[hidden], [inert]") &&
      el.getClientRects().length > 0 &&
      getComputedStyle(el).visibility === "visible",
  );
}

function focusInitial(entry: Entry) {
  const root = entry.root();
  if (!root?.isConnected) return;
  const items = candidates(root);
  const initial = entry.initial;
  const target = (initial && items.find((el) => el.matches(initial))) || items[0] || root;
  target.focus({ preventScroll: true });
}

function onKey(event: KeyboardEvent) {
  const entry = top();
  if (!entry || event.defaultPrevented || event.isComposing || event.keyCode === 229) return;
  if (event.key === "Escape") {
    event.preventDefault();
    event.stopImmediatePropagation();
    // Holding Esc must not dismiss successive layers.
    if (!event.repeat && !entry.busy?.() && !entry.back?.()) entry.close();
  } else if (event.key === "Tab") {
    const root = entry.root();
    if (!root || isOwnedPopoverTarget(document.activeElement, root)) return;
    const items = candidates(root);
    const target = items.length
      ? trapFocusTarget(items, document.activeElement as HTMLElement | null, event.shiftKey)
      : root;
    if (target) {
      event.preventDefault();
      target.focus();
    }
  }
}

function onFocus(event: FocusEvent) {
  const entry = top();
  const root = entry?.root();
  if (entry && root?.isConnected && !root.contains(event.target as Node) && !isOwnedPopoverTarget(event.target, root)) {
    focusInitial(entry);
  }
}

/** The layer closed last in this step: the focus was in it, or is nowhere because its elements are gone. */
let replaced: Entry | undefined;

/** Where the focus returns to: a layer that opens in place of another one takes over what that one had noted. */
function focusOrigin() {
  const active = document.activeElement as HTMLElement | null;
  const lost = !active || active === document.body || replaced?.root()?.contains(active);
  return replaced && lost ? replaced.previous : active;
}

export function registerModal(options: ModalOptions) {
  if (typeof document === "undefined") return { isTop: () => false, dispose: () => {} };
  const entry: Entry = { ...options, previous: focusOrigin() };
  if (!stack.length) {
    document.addEventListener("keydown", onKey);
    document.addEventListener("focusin", onFocus, true);
  }
  stack.push(entry);
  setHasActiveModal(true);
  const releaseHistory = openHistoryLayer(() => options.close(), options.busy);
  const isTop = () => top() === entry;
  queueMicrotask(() => {
    if (isTop()) focusInitial(entry);
  });
  return {
    isTop,
    dispose() {
      const index = stack.indexOf(entry);
      if (index < 0) return;
      releaseHistory();
      const wasTop = isTop();
      const root = entry.root();
      for (const layer of stack.slice(index + 1)) {
        if (root?.contains(layer.previous)) layer.previous = entry.previous;
      }
      stack.splice(index, 1);
      if (!stack.length) {
        setHasActiveModal(false);
        document.removeEventListener("keydown", onKey);
        document.removeEventListener("focusin", onFocus, true);
      }
      if (!wasTop) return;
      const next = top();
      replaced = entry;
      queueMicrotask(() => {
        if (replaced === entry) replaced = undefined;
        if (top() !== next) return;
        const previous = entry.previous;
        const nextRoot = next?.root();
        if (previous?.isConnected && (!next || nextRoot?.contains(previous))) previous.focus({ preventScroll: true });
        if (next && !nextRoot?.contains(document.activeElement)) focusInitial(next);
      });
    },
  };
}
