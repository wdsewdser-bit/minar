export type PopoverPlacement = "bottom-start" | "bottom-end" | "top-start" | "top-end";

export interface PopoverRect {
  top: number;
  bottom: number;
  left: number;
  right: number;
}

/** Compute viewport-fixed coordinates for a portaled popover, flipping vertically when cramped. */
export function computePopoverStyle(
  rect: PopoverRect,
  viewport: { width: number; height: number },
  options: { placement?: PopoverPlacement; width?: number } = {},
): Record<string, string> {
  const placement = options.placement ?? "bottom-end";
  const vw = viewport.width;
  const vh = viewport.height;
  const width = Math.min(options.width ?? 240, Math.max(120, vw - 16));
  const style: Record<string, string> = { position: "fixed", width: `${width}px` };
  let left = placement.endsWith("end") ? rect.right - width : rect.left;
  left = Math.max(8, Math.min(left, vw - width - 8));
  style.left = `${left}px`;
  // The trigger can lie outside the window: the keyboard of a phone takes the lower half.
  const spaceAbove = Math.min(rect.top, vh) - 16;
  const spaceBelow = vh - Math.max(rect.bottom, 0) - 16;
  const preferTop = placement.startsWith("top");
  const openTop = preferTop
    ? !(spaceAbove < 180 && spaceBelow > spaceAbove)
    : spaceBelow < 180 && spaceAbove > spaceBelow;
  if (openTop) {
    style.bottom = `${Math.max(8, vh - rect.top + 6)}px`;
    style["max-height"] = `${Math.max(80, Math.floor(spaceAbove))}px`;
  } else {
    style.top = `${Math.max(8, rect.bottom + 6)}px`;
    style["max-height"] = `${Math.max(80, Math.floor(spaceBelow))}px`;
  }
  return style;
}

/** Shared click-popover behavior, independent of rendering or viewport geometry. */
export function popoverInteractions(options: {
  isOpen: () => boolean;
  open: () => void;
  close: (restoreFocus: boolean) => void;
  contains: (target: EventTarget | null) => boolean;
  isInPanel: (target: EventTarget | null) => boolean;
  /** Whether this scroll or resize moves the trigger. */
  movesTrigger: (target: EventTarget | null) => boolean;
  reposition: () => void;
  explicitDismissal: () => boolean;
}) {
  return {
    toggle() {
      if (options.isOpen()) options.close(true);
      else options.open();
    },
    outside(target: EventTarget | null) {
      if (options.isOpen() && !options.contains(target)) options.close(false);
    },
    escape() {
      if (!options.isOpen()) return false;
      options.close(true);
      return true;
    },
    viewport(target: EventTarget | null) {
      if (!options.isOpen() || options.isInPanel(target)) return;
      if (options.explicitDismissal()) options.reposition();
      else if (options.movesTrigger(target)) options.close(false);
    },
  };
}

/** Item roles the arrow keys move between in menus and listboxes. */
export const MENU_NAV_ROLES = ["menuitem", "menuitemradio", "menuitemcheckbox", "option"] as const;

export const MENU_NAV_SELECTOR = MENU_NAV_ROLES.map((role) => "[role=" + role + "]:not([disabled])").join(",");
