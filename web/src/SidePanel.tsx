import { Show, createEffect, createSignal, onCleanup, onMount, type JSX } from "solid-js";
import { Icon } from "./ui.tsx";
import { trapFocusTarget } from "./uiCore.ts";

/** 宽屏并排停靠；窄一些是右侧抽屉，手机是整屏 / Docked beside the timeline when wide, a drawer or full screen below. */
export const PANEL_DOCK_QUERY = "(min-width: 1180px)";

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

const PANEL_FOCUSABLE = 'a[href],button:not([disabled]),input:not([disabled]),select:not([disabled]),textarea:not([disabled]),summary,[tabindex]:not([tabindex="-1"])';
/** 有这些浮层时 Esc 归它们 / Escape belongs to these overlays while they are up. */
const ESCAPE_OWNERS = ".modal-backdrop, .sheet-layer, .chat-lightbox";

export function SidePanel(props: {
  label: string;
  title: JSX.Element;
  backLabel?: string;
  onBack: () => void;
  onClose: () => void;
  docked: boolean;
  /** 切换视图时用它挪焦点 / Changes when the view changes, to keep focus inside. */
  viewKey: string;
  approvals: number;
  onApprovals: () => void;
  actions?: JSX.Element;
  children: JSX.Element;
}) {
  let root!: HTMLElement;
  const onKey = (event: KeyboardEvent) => {
    if (event.key === "Escape") {
      // 输入法组词中的 Esc 只取消候选 / Escape during IME composition only cancels the candidate.
      if (event.defaultPrevented || event.isComposing || event.keyCode === 229) return;
      if (document.querySelector(ESCAPE_OWNERS)) return;
      const target = event.target as HTMLElement | null;
      if (props.docked && target && !root.contains(target) && target.closest?.("input, textarea, select, [contenteditable='true']")) return;
      event.preventDefault();
      props.onBack();
      return;
    }
    if (event.key === "Tab" && !props.docked && !document.querySelector(ESCAPE_OWNERS)) {
      const items = Array.from(root.querySelectorAll<HTMLElement>(PANEL_FOCUSABLE)).filter((el) => el.getClientRects().length > 0 && !el.closest("[hidden]"));
      const next = trapFocusTarget(items, document.activeElement as HTMLElement | null, event.shiftKey);
      if (next) { event.preventDefault(); next.focus(); }
    }
  };
  onMount(() => {
    document.addEventListener("keydown", onKey);
    onCleanup(() => document.removeEventListener("keydown", onKey));
  });
  createEffect(() => {
    props.viewKey;
    const docked = props.docked;
    // 停靠时不抢时间线上的焦点；焦点丢了（原来的按钮已卸载）或面板盖住页面时才挪进来。
    // Docked panels never steal focus from the timeline; move it only when it was lost or the panel covers the page.
    queueMicrotask(() => {
      const active = document.activeElement;
      if (!root.isConnected || root.contains(active)) return;
      if (docked && active && active !== document.body) return;
      root.querySelector<HTMLElement>(".panel-back, .panel-close")?.focus({ preventScroll: true });
    });
  });
  return (
    <>
      <Show when={!props.docked}><div class="panel-scrim" aria-hidden="true" onClick={() => props.onClose()} /></Show>
      <aside ref={root} class="side-panel" classList={{ docked: props.docked }} role={props.docked ? "complementary" : "dialog"} aria-modal={props.docked ? undefined : "true"} aria-label={props.label}>
        <header class="panel-head">
          <Show when={props.backLabel}>
            <button type="button" class="panel-back" onClick={() => props.onBack()}><Icon name="back" size={17} /><span>{props.backLabel}</span></button>
          </Show>
          <div class="panel-title">{props.title}</div>
          <div class="panel-head-actions">
            <Show when={props.approvals > 0}>
              <button type="button" class="panel-approvals" onClick={() => props.onApprovals()}><Icon name="shield" size={13} />{props.approvals} 个待审批</button>
            </Show>
            {props.actions}
            <button type="button" class="icon-btn touch panel-close" aria-label="关闭面板" title="关闭面板" onClick={() => props.onClose()}><Icon name="close" size={17} /></button>
          </div>
        </header>
        <div class="panel-view">{props.children}</div>
      </aside>
    </>
  );
}
