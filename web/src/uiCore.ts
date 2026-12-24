import { createSignal, getListener, onCleanup, type Signal } from "solid-js";
import { compareDecimal } from "./stateCore.ts";
import type { ChildNote } from "./subagentCore.ts";
import type { SessionView } from "./types.ts";

export interface LedgerEntry {
  task_id: string;
  title: string;
  status?: string;
  text?: string;
  next_step?: string;
  standing?: string;
  work_style?: string;
  progress_seq?: number;
  anchors: { path: string; text?: string; match?: string; note?: string }[];
  evidence: (number | string)[];
}

export function parseLedgerEntry(content: string): LedgerEntry | null {
  try {
    const v = JSON.parse(content);
    if (typeof v?.task_id !== "string" || !v.task_id.trim() || typeof v.title !== "string" || !v.title.trim())
      return null;
    const string = (x: unknown) => (typeof x === "string" ? x : undefined);
    const num = (x: unknown) => (typeof x === "number" && Number.isFinite(x) ? x : undefined);
    return {
      task_id: v.task_id,
      title: v.title,
      status: string(v.status),
      text: string(v.text),
      next_step: string(v.next_step),
      standing: string(v.standing),
      work_style: string(v.work_style),
      progress_seq: num(v.progress_seq),
      anchors: Array.isArray(v.anchors)
        ? v.anchors.flatMap((a: LedgerEntry["anchors"][number] | null) =>
            typeof a?.path === "string"
              ? [{ path: a.path, text: string(a.text), match: string(a.match), note: string(a.note) }]
              : [],
          )
        : [],
      evidence: Array.isArray(v.evidence)
        ? v.evidence.filter((n: unknown) => typeof n === "number" || typeof n === "string")
        : [],
    };
  } catch {
    return null;
  }
}

const LEDGER_STATUS = new Map([
  ["in_progress", "进行中"],
  ["active", "进行中"],
  ["blocked", "受阻"],
  ["unverified_evidence", "证据未核实"],
  ["todo", "待办"],
  ["done", "完成"],
  ["superseded", "已取代"],
  ["revoked", "已撤销"],
]);
const LEDGER_ORDER = [
  ["in_progress", "active"],
  ["blocked"],
  ["unverified_evidence"],
  ["todo"],
  ["done"],
  ["superseded"],
  ["revoked"],
];
export const ledgerStatusLabel = (status: string) => LEDGER_STATUS.get(status) ?? status;
export const ledgerTaskActive = (status: string) => status === "in_progress" || status === "active";
const ledgerRank = (status: string) => {
  const rank = LEDGER_ORDER.findIndex((group) => group.includes(status));
  return rank < 0 ? LEDGER_ORDER.length : rank;
};

export type LedgerUpdate<T extends ChildNote = ChildNote> = T & { text: string; entry: LedgerEntry | null };
export interface LedgerTask<T extends ChildNote = ChildNote> {
  id?: string;
  title: string;
  latest: LedgerUpdate<T>;
  history: LedgerUpdate<T>[];
}

export function groupLedger<T extends ChildNote>(notes: T[]): LedgerTask<T>[] {
  const groups = new Map<string | undefined, LedgerUpdate<T>[]>();
  for (const note of notes) {
    const entry = parseLedgerEntry(note.content);
    const key = entry?.task_id ?? (note.taskKey?.trim() || undefined);
    const update = {
      ...note,
      entry,
      status: entry?.status || note.status,
      text: entry ? (entry.text ?? "") : note.content,
    };
    const group = groups.get(key);
    if (group) group.push(update);
    else groups.set(key, [update]);
  }
  return Array.from(groups, ([id, group]) => {
    group.sort((a, b) => compareDecimal(a.seq, b.seq));
    const title = [...group].reverse().find((note) => note.entry)?.entry?.title ?? id ?? "其他记录";
    const latest = group.pop()!;
    return { id, title, latest, history: group };
  }).sort(
    (a, b) =>
      Number(!a.id) - Number(!b.id) ||
      ledgerRank(a.latest.status ?? "") - ledgerRank(b.latest.status ?? "") ||
      compareDecimal(b.latest.seq, a.latest.seq),
  );
}

/** Folds that were opened or closed, by a stable id, so rows that streaming events rebuild keep their state. */
const folds = new Map<string, boolean>();
/** Notifies the readers of one fold. It goes with the last of them: a long session shows thousands of folds. */
const foldReaders = new Map<string, { count: number; signal: Signal<undefined> }>();
export function isFoldOpen(id: string, fallback = false): boolean {
  if (getListener()) {
    const entry = foldReaders.get(id) ?? { count: 0, signal: createSignal(undefined, { equals: false }) };
    foldReaders.set(id, entry);
    entry.count++;
    onCleanup(() => {
      if (--entry.count === 0) foldReaders.delete(id);
    });
    entry.signal[0]();
  }
  return folds.get(id) ?? fallback;
}
export function setFoldOpen(id: string, open: boolean): void {
  if (folds.get(id) === open) return;
  folds.set(id, open);
  foldReaders.get(id)?.signal[1](undefined);
}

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
  const spaceAbove = rect.top - 16;
  const spaceBelow = vh - rect.bottom - 16;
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
  /** 这次滚动或缩放会不会让触发按钮挪位置 / Whether this scroll or resize moves the trigger. */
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

/** 列表悬停与键盘上下键统一高亮状态：最后一次操作为准，鼠标移出回到键盘活动项 / Unified hover + keyboard active state for listboxes. */
export function listHighlight() {
  const [hovered, setHovered] = createSignal<string | null>(null);
  const [keyboard, setKeyboard] = createSignal<string | null>(null);
  const [lastInput, setLastInput] = createSignal<"mouse" | "keyboard" | null>(null);

  const active = (keys: readonly string[]): string | null => {
    const mode = lastInput();
    const h = hovered();
    const k = keyboard();
    if (mode === "mouse" && h !== null && keys.includes(h)) return h;
    if (k !== null && keys.includes(k)) return k;
    if (h !== null && keys.includes(h)) return h;
    return null;
  };

  return {
    active,
    lastInput,
    hover(key: string) {
      if (hovered() === key && lastInput() === "mouse") return;
      setHovered(key);
      setLastInput("mouse");
    },
    leave() {
      setHovered(null);
      if (keyboard() !== null) setLastInput("keyboard");
      else setLastInput(null);
    },
    move(keys: readonly string[], delta: 1 | -1): string | null {
      if (keys.length === 0) return null;
      const cur = active(keys);
      const idx = cur === null ? -1 : keys.indexOf(cur);
      const next = idx < 0 ? (delta > 0 ? 0 : keys.length - 1) : (idx + delta + keys.length) % keys.length;
      const key = keys[next] ?? null;
      setKeyboard(key);
      setLastInput("keyboard");
      return key;
    },
    reset() {
      setHovered(null);
      setKeyboard(null);
      setLastInput(null);
    },
  };
}

/** 模态对话框 Tab 焦点圈定：到达首尾边界或焦点在框外时回绕到另一端 / Focus trap boundary helper for modal dialogs. */
export function trapFocusTarget<T>(focusables: readonly T[], active: T | null, shiftKey: boolean): T | undefined {
  if (focusables.length === 0) return undefined;
  const idx = active ? focusables.indexOf(active) : -1;
  if (shiftKey) {
    if (idx <= 0) return focusables[focusables.length - 1];
    return undefined;
  }
  if (idx < 0 || idx === focusables.length - 1) return focusables[0];
  return undefined;
}

/** Require a deliberate backdrop press: a drag out of the dialog can also click the backdrop. */
export function dialogBackdropInteractions(isBusy: () => boolean, close: () => void) {
  let pressedBackdrop = false;
  type BackdropEvent = Pick<Event, "target" | "currentTarget">;
  return {
    pointerDown(e: BackdropEvent) {
      pressedBackdrop = e.target === e.currentTarget && !isBusy();
    },
    pointerCancel() {
      pressedBackdrop = false;
    },
    click(e: BackdropEvent) {
      const dismiss = pressedBackdrop && e.target === e.currentTarget && !isBusy();
      pressedBackdrop = false;
      if (dismiss) close();
    },
  };
}

export type SessionFilter = "active" | "archived" | "all";

/** 会话筛选与搜索：标题、工作区路径都参与匹配 / Filter by archive state, then match title or workspace. */
export function filterSessions(
  parts: { active: SessionView[]; archived: SessionView[] },
  filter: SessionFilter,
  query: string,
): SessionView[] {
  const base =
    filter === "active" ? parts.active : filter === "archived" ? parts.archived : [...parts.active, ...parts.archived];
  const q = query.trim().toLowerCase();
  if (!q) return base;
  return base.filter((s) =>
    [s.title, s.workspacePath ?? "", s.workspaceId ?? ""].some((field) => field.toLowerCase().includes(q)),
  );
}

/** 按最近活跃分组：今天 / 昨天 / 七天内 / 更早 / Group by last activity day. */
export function activityGroup(atMs: number | undefined, nowMs: number): string {
  if (!atMs) return "更早";
  const day = (ms: number) => {
    const d = new Date(ms);
    return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  };
  const diffDays = Math.round((day(nowMs) - day(atMs)) / 86_400_000);
  if (diffDays <= 0) return "今天";
  if (diffDays === 1) return "昨天";
  if (diffDays < 7) return "七天内";
  return "更早";
}

/** 相对时间，列表里用短格式 / Short relative time for list rows. */
export function relativeTime(atMs: number | undefined, nowMs: number): string {
  if (!atMs) return "";
  const sec = Math.max(0, Math.round((nowMs - atMs) / 1000));
  if (sec < 60) return "刚刚";
  if (sec < 3600) return `${Math.floor(sec / 60)} 分钟前`;
  if (sec < 86_400) return `${Math.floor(sec / 3600)} 小时前`;
  const d = new Date(atMs);
  return `${d.getMonth() + 1}月${d.getDate()}日`;
}

/** 额度常驻指示取最紧张的池，不把不同池相加 / The resident meter shows the most constrained pool, never a sum. */
export function worstQuotaPercent(
  buckets: Array<{ windows: Array<{ used_percent?: number }> } | undefined>,
): number | null {
  let worst: number | null = null;
  for (const bucket of buckets) {
    for (const window of bucket?.windows ?? []) {
      const used = window.used_percent;
      if (typeof used === "number" && Number.isFinite(used)) worst = worst === null ? used : Math.max(worst, used);
    }
  }
  return worst;
}

export interface TowerDigestRow {
  label: string;
  value: string;
}
export interface TowerDigest {
  rows: TowerDigestRow[];
  summary: string;
}

/**
 * 记忆塔摘要只取返回里真实存在的字段；原文另行只读展示 / Digest uses only fields actually present;
 * the raw snapshot stays available read-only.
 */
export function towerDigest(raw: unknown): TowerDigest {
  if (!raw || typeof raw !== "object") return { rows: [], summary: "" };
  const t = raw as Record<string, unknown>;
  const rows: TowerDigestRow[] = [];
  const count = (key: string, label: string) => {
    if (Array.isArray(t[key])) rows.push({ label, value: `${(t[key] as unknown[]).length} 条` });
  };
  if (typeof t.epoch_no === "number") rows.push({ label: "纪元", value: `#${t.epoch_no}` });
  count("chapter_cards", "章节卡");
  count("hot_files", "热文件");
  count("notes", "笔记");
  count("pinned_items", "已钉住");
  count("recent_skeletal_history", "骨架历史");
  if (typeof t.handoff_advice_level === "number" && t.handoff_advice_level > 0) {
    rows.push({ label: "换窗提示级别", value: String(t.handoff_advice_level) });
  }
  const budget = t.budget;
  if (budget && typeof budget === "object") {
    for (const [key, value] of Object.entries(budget as Record<string, unknown>)) {
      if (typeof value === "number") rows.push({ label: `预算 · ${key}`, value: value.toLocaleString("zh-CN") });
    }
  }
  if (typeof t.projection === "string" && t.projection) {
    rows.push({ label: "投影长度", value: `${t.projection.length.toLocaleString("zh-CN")} 字符` });
  }
  const summary = typeof t.core_ledger_summary === "string" ? t.core_ledger_summary.trim() : "";
  return { rows, summary };
}

/** 方向键在菜单和列表里能走到的项 / Item roles the arrow keys move between in menus and listboxes. */
export const MENU_NAV_ROLES = ["menuitem", "menuitemradio", "menuitemcheckbox", "option"] as const;
export const MENU_NAV_SELECTOR = MENU_NAV_ROLES.map((role) => "[role=" + role + "]:not([disabled])").join(",");
