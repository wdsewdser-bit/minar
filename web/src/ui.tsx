import { For, Show, createSignal, onCleanup, type JSX } from "solid-js";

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
};

export function Icon(props: { name: keyof typeof ICONS | string; size?: number; class?: string }) {
  const size = () => props.size ?? 16;
  return (
    <svg class={`icon ${props.class ?? ""}`} width={size()} height={size()} viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d={ICONS[props.name] ?? ""} />
    </svg>
  );
}

type Placement = "bottom-start" | "bottom-end" | "top-start" | "top-end";

const FOCUSABLE = "button:not([disabled]),[href],input:not([disabled]),select:not([disabled]),textarea:not([disabled]),[tabindex]:not([tabindex='-1'])";

/**
 * 点击触发的浮层：Esc / 点外面关闭并把焦点还给触发按钮，不依赖悬停，触屏和键盘都可用 /
 * Click-triggered popover: Esc or outside-click closes and restores focus; no hover dependency.
 */
export function Popover(props: {
  label: JSX.Element;
  ariaLabel?: string;
  title?: string;
  triggerClass?: string;
  panelClass?: string;
  placement?: Placement;
  disabled?: boolean;
  role?: "menu" | "dialog";
  width?: number;
  children: (close: () => void) => JSX.Element;
}) {
  const [open, setOpen] = createSignal(false);
  const [pos, setPos] = createSignal<JSX.CSSProperties>({});
  let trigger: HTMLButtonElement | undefined;
  let panel: HTMLDivElement | undefined;

  const place = () => {
    if (!trigger) return;
    const r = trigger.getBoundingClientRect();
    const placement = props.placement ?? "bottom-end";
    const vw = window.innerWidth;
    const vh = window.innerHeight;
    const width = Math.min(props.width ?? 240, vw - 16);
    const style: JSX.CSSProperties = { position: "fixed", width: `${width}px` };
    let left = placement.endsWith("end") ? r.right - width : r.left;
    left = Math.max(8, Math.min(left, vw - width - 8));
    style.left = `${left}px`;
    if (placement.startsWith("top")) style.bottom = `${vh - r.top + 6}px`;
    else style.top = `${r.bottom + 6}px`;
    style["max-height"] = placement.startsWith("top") ? `${r.top - 16}px` : `${vh - r.bottom - 16}px`;
    setPos(style);
  };

  const close = (restoreFocus = true) => {
    if (!open()) return;
    setOpen(false);
    detach();
    if (restoreFocus) trigger?.focus();
  };

  const onDocPointer = (e: PointerEvent) => {
    const target = e.target as Node;
    if (panel?.contains(target) || trigger?.contains(target)) return;
    close(false);
  };
  const onKey = (e: KeyboardEvent) => {
    if (e.key === "Escape") { e.stopPropagation(); close(); return; }
    if (props.role === "menu" && (e.key === "ArrowDown" || e.key === "ArrowUp") && panel) {
      const items = Array.from(panel.querySelectorAll<HTMLElement>("[role=menuitem]:not([disabled])"));
      if (items.length === 0) return;
      e.preventDefault();
      const at = items.indexOf(document.activeElement as HTMLElement);
      const next = e.key === "ArrowDown" ? (at + 1) % items.length : (at - 1 + items.length) % items.length;
      items[next]?.focus();
    }
  };
  const onViewport = (e: Event) => {
    if (panel && e.target instanceof Node && panel.contains(e.target)) return;
    close(false);
  };
  const attach = () => {
    document.addEventListener("pointerdown", onDocPointer, true);
    document.addEventListener("keydown", onKey, true);
    window.addEventListener("resize", onViewport);
    window.addEventListener("scroll", onViewport, true);
  };
  const detach = () => {
    if (typeof document === "undefined") return;
    document.removeEventListener("pointerdown", onDocPointer, true);
    document.removeEventListener("keydown", onKey, true);
    window.removeEventListener("resize", onViewport);
    window.removeEventListener("scroll", onViewport, true);
  };
  onCleanup(detach);

  const toggle = () => {
    if (open()) { close(); return; }
    place();
    setOpen(true);
    attach();
    queueMicrotask(() => panel?.querySelector<HTMLElement>(FOCUSABLE)?.focus());
  };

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
        onClick={(e) => { e.stopPropagation(); toggle(); }}
      >
        {props.label}
      </button>
      <Show when={open()}>
        <div ref={panel} class={`popover ${props.panelClass ?? ""}`} role={props.role ?? "dialog"} aria-label={props.ariaLabel} style={pos()}>
          {props.children(() => close())}
        </div>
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
export function MoreMenu(props: { items: MenuItem[]; ariaLabel: string; triggerClass?: string; placement?: Placement; label?: JSX.Element }) {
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
                <Show when={item.danger}><hr /></Show>
                <button
                  type="button"
                  role="menuitem"
                  class={item.danger ? "menu-item danger" : "menu-item"}
                  disabled={item.disabled}
                  title={item.hint}
                  onClick={() => { close(); item.onSelect(); }}
                >
                  <Show when={item.icon}><Icon name={item.icon!} size={15} /></Show>
                  <span>{item.label}</span>
                  <Show when={item.hint && item.disabled}><small class="menu-hint">{item.hint}</small></Show>
                </button>
              </>
            )}
          </For>
        </div>
      )}
    </Popover>
  );
}

/** 模态对话框：Esc 关闭（忙时不关），打开时聚焦首个控件 / Modal dialog; Esc closes unless busy. */
export function Dialog(props: { title: string; onClose: () => void; busy?: boolean; children: JSX.Element; footer?: JSX.Element; wide?: boolean; as?: "form"; onSubmit?: (e: Event) => void }) {
  let card: HTMLElement | undefined;
  const previous = typeof document !== "undefined" ? (document.activeElement as HTMLElement | null) : null;
  const onKey = (e: KeyboardEvent) => { if (e.key === "Escape" && !props.busy) { e.stopPropagation(); props.onClose(); } };
  if (typeof document !== "undefined") {
    document.addEventListener("keydown", onKey);
    queueMicrotask(() => card?.querySelector<HTMLElement>("input,select,textarea,button.btn-primary,button")?.focus());
  }
  onCleanup(() => {
    if (typeof document === "undefined") return;
    document.removeEventListener("keydown", onKey);
    previous?.focus?.();
  });
  const titleId = `dlg-${Math.random().toString(36).slice(2, 8)}`;
  const body = (
    <>
      <h3 id={titleId} class="dialog-title">{props.title}</h3>
      <div class="dialog-body">{props.children}</div>
      <Show when={props.footer}><div class="dialog-actions">{props.footer}</div></Show>
    </>
  );
  return (
    <div class="modal-backdrop" role="presentation" onClick={() => { if (!props.busy) props.onClose(); }}>
      <Show
        when={props.as === "form"}
        fallback={<div ref={(el) => (card = el)} class={props.wide ? "dialog wide" : "dialog"} role="dialog" aria-modal="true" aria-labelledby={titleId} onClick={(e) => e.stopPropagation()}>{body}</div>}
      >
        <form ref={(el) => (card = el)} class={props.wide ? "dialog wide" : "dialog"} role="dialog" aria-modal="true" aria-labelledby={titleId} onClick={(e) => e.stopPropagation()} onSubmit={(e) => props.onSubmit?.(e)}>{body}</form>
      </Show>
    </div>
  );
}

/** 手机底部弹层：可滚动、可返回、可关闭，关闭后焦点回到触发处 / Mobile bottom sheet with back/close and focus restore. */
export function Sheet(props: { title: string; onClose: () => void; onBack?: () => void; children: JSX.Element }) {
  let el: HTMLDivElement | undefined;
  const previous = typeof document !== "undefined" ? (document.activeElement as HTMLElement | null) : null;
  const onKey = (e: KeyboardEvent) => { if (e.key === "Escape") { e.stopPropagation(); props.onClose(); } };
  if (typeof document !== "undefined") {
    document.addEventListener("keydown", onKey);
    queueMicrotask(() => el?.querySelector<HTMLElement>(".sheet-head button")?.focus());
  }
  onCleanup(() => {
    if (typeof document === "undefined") return;
    document.removeEventListener("keydown", onKey);
    previous?.focus?.();
  });
  return (
    <div class="sheet-layer">
      <div class="scrim" onClick={() => props.onClose()} />
      <div ref={el} class="sheet" role="dialog" aria-modal="true" aria-label={props.title}>
        <div class="grab" aria-hidden="true" />
        <div class="sheet-head">
          <Show when={props.onBack} fallback={<span class="sheet-spacer" />}>
            <button type="button" class="icon-btn touch" aria-label="返回" onClick={() => props.onBack?.()}><Icon name="back" size={18} /></button>
          </Show>
          <strong>{props.title}</strong>
          <button type="button" class="icon-btn touch" aria-label="关闭" onClick={() => props.onClose()}><Icon name="close" size={18} /></button>
        </div>
        <div class="sheet-body">{props.children}</div>
      </div>
    </div>
  );
}

/** 开关：原生 checkbox 保证键盘和读屏可用 / Switch built on a native checkbox for keyboard and screen readers. */
export function Toggle(props: { checked: boolean; onChange: (v: boolean) => void; label: string; disabled?: boolean }) {
  return (
    <label class="switch" title={props.label}>
      <input type="checkbox" role="switch" aria-label={props.label} checked={props.checked} disabled={props.disabled} onChange={(e) => props.onChange(e.currentTarget.checked)} />
      <span class="switch-track" aria-hidden="true" />
    </label>
  );
}
