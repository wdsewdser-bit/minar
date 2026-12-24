import { createSignal, For, type JSX, onCleanup, Show } from "solid-js";
import { isServer, Portal } from "solid-js/web";
import { registerModal, registerPopoverOwner } from "./modalStack.ts";
import {
  computePopoverStyle,
  dialogBackdropInteractions,
  MENU_NAV_SELECTOR,
  type PopoverPlacement,
  popoverInteractions,
} from "./uiCore.ts";

/** 线性小图标，currentColor 着色 / Small stroke icons coloured by currentColor. */
const ICONS: Record<string, string> = {
  plus: "M12 5v14M5 12h14",
  more: "M6.3 12a1.3 1.3 0 1 1-2.6 0 1.3 1.3 0 0 1 2.6 0zM13.3 12a1.3 1.3 0 1 1-2.6 0 1.3 1.3 0 0 1 2.6 0zM20.3 12a1.3 1.3 0 1 1-2.6 0 1.3 1.3 0 0 1 2.6 0z",
  search: "M11 19a8 8 0 1 1 0-16 8 8 0 0 1 0 16zM21 21l-4.3-4.3",
  gear: "M12 15a3 3 0 1 0 0-6 3 3 0 0 0 0 6zM19.4 15a1.7 1.7 0 0 0 .3 1.8l.1.1a2 2 0 1 1-2.8 2.8l-.1-.1a1.7 1.7 0 0 0-1.8-.3 1.7 1.7 0 0 0-1 1.5V21a2 2 0 1 1-4 0v-.1a1.7 1.7 0 0 0-1.1-1.5 1.7 1.7 0 0 0-1.8.3l-.1.1a2 2 0 1 1-2.8-2.8l.1-.1a1.7 1.7 0 0 0 .3-1.8 1.7 1.7 0 0 0-1.5-1H3a2 2 0 1 1 0-4h.1a1.7 1.7 0 0 0 1.5-1.1 1.7 1.7 0 0 0-.3-1.8l-.1-.1a2 2 0 1 1 2.8-2.8l.1.1a1.7 1.7 0 0 0 1.8.3H9a1.7 1.7 0 0 0 1-1.5V3a2 2 0 1 1 4 0v.1a1.7 1.7 0 0 0 1 1.5 1.7 1.7 0 0 0 1.8-.3l.1-.1a2 2 0 1 1 2.8 2.8l-.1.1a1.7 1.7 0 0 0-.3 1.8V9a1.7 1.7 0 0 0 1.5 1H21a2 2 0 1 1 0 4h-.1a1.7 1.7 0 0 0-1.5 1z",
  server: "M4 5h16v6H4zM4 13h16v6H4zM8 8h.01M8 16h.01",
  phone: "M8 2h8a2 2 0 0 1 2 2v16a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2zM11 18h2",
  logout: "M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4M16 17l5-5-5-5M21 12H9",
  ledger: "M4 4h12a4 4 0 0 1 4 4v12H8a4 4 0 0 1-4-4zM8 9h8M8 13h6",
  close: "M6 6l12 12M18 6L6 18",
  menu: "M4 6h16M4 12h16M4 18h16",
  back: "M15 18l-6-6 6-6",
  chevron: "M9 6l6 6-6 6",
  down: "M6 9l6 6 6-6",
  send: "M12 19V5M5 12l7-7 7 7",
  stop: "M7 7h10v10H7z",
  refresh: "M20 11a8 8 0 1 0-2.3 5.7M20 4v7h-7",
  copy: "M9 9h11v11H9zM5 15H4V4h11v1",
  pin: "M12 17v5M5 17h14l-2-4V5H7v8z",
  undo: "M9 14L4 9l5-5M4 9h11a5 5 0 0 1 0 10h-3",
  check: "M5 12l5 5L20 7",
  alert: "M12 9v4M12 17h.01M10.3 3.9L1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z",
  info: "M12 16v-4M12 8h.01M12 22a10 10 0 1 0 0-20 10 10 0 0 0 0 20z",
  archive: "M3 4h18v4H3zM5 8v12h14V8M10 12h4",
  trash: "M3 6h18M8 6V4h8v2M6 6l1 14h10l1-14",
  edit: "M4 20h4L19 9l-4-4L4 16zM14 6l4 4",
  shield: "M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z",
  sliders: "M4 7h10M18 7h2M4 17h4M12 17h8M16 5v4M10 15v4",
  file: "M14 3H6a1 1 0 0 0-1 1v16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1V8zM14 3v5h5",
  cpu: "M7 7h10v10H7zM10 3v4M14 3v4M10 17v4M14 17v4M3 10h4M3 14h4M17 10h4M17 14h4",
  lock: "M6 11h12v10H6zM8 11V7a4 4 0 0 1 8 0v4",
  sidebar: "M4 5h16v14H4zM9.5 5v14",
  panel: "M4 5h16v14H4zM14.5 5v14",
  agents:
    "M9 11a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7zM2.5 20a6.5 6.5 0 0 1 13 0M16 4.3a3.5 3.5 0 0 1 0 6.4M18 14.2a6.5 6.5 0 0 1 3.5 5.8",
  folder: "M3 6a1 1 0 0 1 1-1h5l2 2h9a1 1 0 0 1 1 1v10a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1z",
  clock: "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18zM12 7v5l3 2",
  chat: "M4 5.5A1.5 1.5 0 0 1 5.5 4h13A1.5 1.5 0 0 1 20 5.5v9a1.5 1.5 0 0 1-1.5 1.5H9l-4 4v-4.2A1.5 1.5 0 0 1 4 14.5z",
  fork: "M6 3v12M18 9a3 3 0 1 0 0-6 3 3 0 0 0 0 6zM6 21a3 3 0 1 0 0-6 3 3 0 0 0 0 6zM18 9a9 9 0 0 1-9 9",
  terminal: "M4 17l6-6-6-6M12 19h8",
  zap: "M13 2L3 14h9l-1 8 10-12h-9l1-8z",
  layers: "M12 2L2 7l10 5 10-5-10-5zM2 17l10 5 10-5M2 12l10 5 10-5",
  play: "M6 4l14 8-14 8V4z",
};

export function Icon(props: { name: keyof typeof ICONS | string; size?: number; class?: string }) {
  const size = () => props.size ?? 16;
  return (
    <svg
      class={`icon ${props.class ?? ""}`}
      width={size()}
      height={size()}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="1.8"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
    >
      <path d={ICONS[props.name] ?? ""} />
    </svg>
  );
}

type Placement = PopoverPlacement;

const FOCUSABLE =
  "button:not([disabled]),[href],input:not([disabled]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex='-1'])";

/**
 * 点击触发的浮层：Esc / 点外面关闭并把焦点还给触发按钮，不依赖悬停，触屏和键盘都可用 /
 * Click-triggered popover: Esc or outside-click closes it; no hover dependency.
 */
export function Popover(props: {
  label: JSX.Element;
  ariaLabel?: string;
  title?: string;
  triggerClass?: string;
  panelClass?: string;
  placement?: Placement;
  disabled?: boolean;
  role?: "menu" | "dialog" | "listbox";
  width?: number;
  /** 关闭时也保留面板 DOM（隐藏），供读屏、SSR 与测试读取选项 / Keep the panel mounted (hidden) while closed. */
  keepMounted?: boolean;
  /** 打开时先聚焦的元素选择器 / Selector focused first on open. */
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

  const panelEl = () => (
    <div
      ref={(el) => {
        panel = el;
        if (trigger) registerPopoverOwner(el, trigger);
      }}
      class={`popover ${props.panelClass ?? ""}`}
      role={props.role ?? "dialog"}
      aria-label={props.ariaLabel}
      style={pos()}
      hidden={!open()}
    >
      {props.children(() => close())}
    </div>
  );

  return (
    <>
      <button
        ref={trigger}
        type="button"
        class={props.triggerClass ?? "btn-ghost"}
        aria-label={props.ariaLabel}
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
      <Show when={!isServer} fallback={<Show when={props.keepMounted}>{panelEl()}</Show>}>
        <Show
          when={props.keepMounted}
          fallback={
            <Show when={open()}>
              <Portal>{panelEl()}</Portal>
            </Show>
          }
        >
          <Portal>{panelEl()}</Portal>
        </Show>
      </Show>
    </>
  );
}

export interface MenuItem {
  label: string;
  icon?: string;
  danger?: boolean;
  disabled?: boolean;
  hint?: string;
  onSelect: () => void;
}

/** ⋯ 菜单：菜单项是真正的按钮，键盘上下键可切换 / Kebab menu with real buttons and arrow-key navigation. */
export function MoreMenu(props: {
  items: MenuItem[];
  ariaLabel: string;
  triggerClass?: string;
  placement?: Placement;
  label?: JSX.Element;
}) {
  return (
    <Popover
      role="menu"
      ariaLabel={props.ariaLabel}
      title={props.ariaLabel}
      triggerClass={props.triggerClass ?? "icon-btn more-btn"}
      placement={props.placement ?? "bottom-end"}
      width={200}
      label={props.label ?? <Icon name="more" />}
    >
      {(close) => (
        <div class="menu">
          <For each={props.items}>
            {(item) => (
              <>
                <Show when={item.danger}>
                  <hr />
                </Show>
                <button
                  type="button"
                  role="menuitem"
                  class={item.danger ? "menu-item danger" : "menu-item"}
                  disabled={item.disabled}
                  title={item.hint}
                  onClick={() => {
                    close();
                    item.onSelect();
                  }}
                >
                  <Show when={item.icon}>
                    <Icon name={item.icon!} size={15} />
                  </Show>
                  <span>{item.label}</span>
                  <Show when={item.hint && item.disabled}>
                    <small class="menu-hint">{item.hint}</small>
                  </Show>
                </button>
              </>
            )}
          </For>
        </div>
      )}
    </Popover>
  );
}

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
  const backdrop = dialogBackdropInteractions(() => !!props.busy || !modal.isTop(), props.onClose);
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
    <div
      class="modal-backdrop"
      role="presentation"
      onPointerDown={backdrop.pointerDown}
      onPointerCancel={backdrop.pointerCancel}
      onClick={backdrop.click}
    >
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
            onClick={(e) => e.stopPropagation()}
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
          onClick={(e) => e.stopPropagation()}
          onSubmit={(e) => props.onSubmit?.(e)}
        >
          {body}
        </form>
      </Show>
    </div>
  );
}

/** 手机底部弹层：可滚动、可返回、可关闭，关闭后焦点回到触发处 / Mobile bottom sheet with back/close and focus restore. */
export function Sheet(props: { title: string; onClose: () => void; onBack?: () => void; children: JSX.Element }) {
  let el: HTMLDivElement | undefined;
  const modal = registerModal({ root: () => el, close: () => props.onClose(), initial: ".sheet-head button" });
  onCleanup(modal.dispose);
  return (
    <div class="sheet-layer">
      <div
        class="scrim"
        onClick={() => {
          if (modal.isTop()) props.onClose();
        }}
      />
      <div ref={el} class="sheet" tabindex={-1} role="dialog" aria-modal="true" aria-label={props.title}>
        <div class="grab" aria-hidden="true" />
        <div class="sheet-head">
          <Show when={props.onBack} fallback={<span class="sheet-spacer" />}>
            <button type="button" class="icon-btn touch" aria-label="返回" onClick={() => props.onBack?.()}>
              <Icon name="back" size={18} />
            </button>
          </Show>
          <strong>{props.title}</strong>
          <button type="button" class="icon-btn touch" aria-label="关闭" onClick={() => props.onClose()}>
            <Icon name="close" size={18} />
          </button>
        </div>
        <div class="sheet-body">{props.children}</div>
      </div>
    </div>
  );
}

export interface SelectOption {
  value: string;
  label: string;
  /** 次要说明，显示在选项右侧或下方 / Secondary hint. */
  hint?: string;
  disabled?: boolean;
  /** 分组标题；相邻同组选项归在同一标题下 / Group heading for adjacent options. */
  group?: string;
}

/**
 * 统一下拉：替代原生 <select>，深色主题下不再出现白边方框；选项常驻 DOM（隐藏），键盘上下键可选 /
 * Custom listbox replacing native selects; options stay mounted (hidden) for a11y and SSR.
 */
export function Select(props: {
  value: string;
  options: SelectOption[];
  onChange: (value: string) => void;
  ariaLabel: string;
  placeholder?: string;
  disabled?: boolean;
  class?: string;
  /** 触发按钮前的小标签 / Small key label inside the trigger. */
  prefix?: string;
  width?: number;
  placement?: Placement;
  title?: string;
}) {
  const current = () => props.options.find((o) => o.value === props.value);
  const groups = () => {
    const out: Array<{ name?: string; items: SelectOption[] }> = [];
    for (const o of props.options) {
      const last = out.at(-1);
      if (last && last.name === o.group) last.items.push(o);
      else out.push({ name: o.group, items: [o] });
    }
    return out;
  };
  return (
    <Popover
      role="listbox"
      keepMounted
      ariaLabel={props.ariaLabel}
      title={props.title ?? current()?.hint ?? props.ariaLabel}
      triggerClass={`select-trigger ${props.class ?? ""}`}
      panelClass="select-panel"
      placement={props.placement ?? "bottom-start"}
      width={props.width ?? 260}
      disabled={props.disabled}
      focusSelector="[aria-selected=true]"
      label={
        <>
          <Show when={props.prefix}>
            <span class="select-k">{props.prefix}</span>
          </Show>
          <span class="select-v truncate">{current()?.label ?? props.placeholder ?? "请选择"}</span>
          <Icon name="down" size={13} class="select-caret" />
        </>
      }
    >
      {(close) => (
        <div class="menu">
          <For each={groups()}>
            {(g) => (
              <>
                <Show when={g.name}>
                  <div class="select-group">{g.name}</div>
                </Show>
                <For each={g.items}>
                  {(o) => (
                    <button
                      type="button"
                      role="option"
                      class={o.value === props.value ? "menu-item select-option on" : "menu-item select-option"}
                      aria-selected={o.value === props.value}
                      disabled={o.disabled}
                      title={o.hint}
                      data-value={o.value}
                      onClick={() => {
                        close();
                        if (o.value !== props.value) props.onChange(o.value);
                      }}
                    >
                      <span class="select-label">{o.label}</span>
                      <Show when={o.hint}>
                        <small class="menu-hint">{o.hint}</small>
                      </Show>
                      <Show when={o.value === props.value}>
                        <Icon name="check" size={14} class="select-check" />
                      </Show>
                    </button>
                  )}
                </For>
              </>
            )}
          </For>
        </div>
      )}
    </Popover>
  );
}

/** 开关：原生 checkbox 保证键盘和读屏可用；onChange 得到 false 表示没保存成，拨回原位 /
 * Switch built on a native checkbox for keyboard and screen readers; an onChange that yields false saved nothing, so it moves back. */
export function Toggle(props: {
  checked: boolean;
  onChange: (v: boolean) => unknown;
  label: string;
  disabled?: boolean;
}) {
  const change = async (el: HTMLInputElement) => {
    if ((await props.onChange(el.checked)) === false) el.checked = props.checked;
  };
  return (
    <label class="switch" title={props.label}>
      <input
        type="checkbox"
        role="switch"
        aria-label={props.label}
        checked={props.checked}
        disabled={props.disabled}
        onChange={(e) => void change(e.currentTarget)}
      />
      <span class="switch-track" aria-hidden="true" />
    </label>
  );
}
