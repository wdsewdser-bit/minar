/**
 * 右侧面板（账本 / 子代理列表 / 团队 / 子代理详情）的导航栈，和浏览器历史一一对应：每一层一个历史条目。
 * 回退类操作只调 history.go()，状态一律在 popstate 里应用，避免同一拍里先退再压。
 * Navigation stack of the side panel mirrored into the History API: one entry per level. Backward moves only call
 * history.go() and the popstate handler applies the state, so a back and a push never race in the same tick.
 */

export type PanelTab = "agents" | "team" | "ledger";

export type PanelView =
  | { kind: "ledger" }
  // The two agent tabs share the parent-session subscription and refresh lifecycle.
  | { kind: "agents"; tab?: "team" }
  | { kind: "agent"; childId: string; parentId?: string };

export function panelTab(view: PanelView | undefined): PanelTab | undefined {
  return view?.kind === "agents" ? (view.tab ?? "agents") : view?.kind === "ledger" ? "ledger" : undefined;
}

const tabView = (tab: PanelTab): PanelView => (tab === "team" ? { kind: "agents", tab } : { kind: tab });

export type PanelStack = PanelView[];

export type PanelStep =
  | { type: "push"; stack: PanelStack }
  | { type: "replace"; stack: PanelStack }
  | { type: "go"; delta: number }
  | { type: "none" };

/** 历史条目里存放面板状态的键 / Key of the panel snapshot inside history.state. */
export const PANEL_STATE_KEY = "minarPanel";

const NONE: PanelStep = { type: "none" };

export const panelTop = (stack: readonly PanelView[]): PanelView | undefined => stack[stack.length - 1];

function isView(value: unknown): value is PanelView {
  if (!value || typeof value !== "object") return false;
  const view = value as Record<string, unknown>;
  if (view.kind === "ledger") return true;
  if (view.kind === "agents") return view.tab === undefined || view.tab === "team";
  return (
    view.kind === "agent" &&
    typeof view.childId === "string" &&
    view.childId.length > 0 &&
    (view.parentId === undefined || typeof view.parentId === "string")
  );
}

/** 读历史条目里的面板状态；刷新页面后遗留的旧条目令牌不同，当作没有面板 / Stale entries from before a reload carry another token. */
export function readPanelStack(state: unknown, token: string): PanelStack {
  if (!state || typeof state !== "object") return [];
  const saved = (state as Record<string, unknown>)[PANEL_STATE_KEY];
  if (!saved || typeof saved !== "object") return [];
  const { token: owner, stack } = saved as { token?: unknown; stack?: unknown };
  if (owner !== token || !Array.isArray(stack) || !stack.every(isView)) return [];
  return stack;
}

export function panelHistoryState(state: unknown, token: string, stack: PanelStack): Record<string, unknown> {
  const base = state && typeof state === "object" ? { ...(state as Record<string, unknown>) } : {};
  base[PANEL_STATE_KEY] = { token, stack };
  return base;
}

function sameView(a: PanelView, b: PanelView): boolean {
  if (a.kind === "agent") return b.kind === "agent" && a.childId === b.childId && a.parentId === b.parentId;
  return panelTab(a) === panelTab(b);
}

/**
 * 打开某个视图 / Open a view.
 * 从关闭状态压入；详情压在列表或账本之上；详情之间互换不加层；账本与列表互换替换当前层，栈里已有则退回去。
 */
export function openStep(stack: PanelStack, view: PanelView): PanelStep {
  const top = panelTop(stack);
  if (!top) return { type: "push", stack: [view] };
  if (sameView(top, view)) return NONE;
  if (view.kind === "agent") {
    return top.kind === "agent"
      ? { type: "replace", stack: [...stack.slice(0, -1), view] }
      : { type: "push", stack: [...stack, view] };
  }
  for (let below = stack.length - 2; below >= 0; below -= 1) {
    if (sameView(stack[below], view)) return { type: "go", delta: below - (stack.length - 1) };
  }
  return { type: "replace", stack: [...stack.slice(0, -1), view] };
}

/** Header tabs change only the current entry; the Back button remains a separate action. */
export function selectTabStep(stack: PanelStack, tab: PanelTab): PanelStep {
  const current = panelTab(panelTop(stack));
  if (!current || current === tab) return NONE;
  return { type: "replace", stack: [...stack.slice(0, -1), tabView(tab)] };
}

export const backStep = (stack: PanelStack): PanelStep => (stack.length ? { type: "go", delta: -1 } : NONE);

export const closeStep = (stack: PanelStack): PanelStep => (stack.length ? { type: "go", delta: -stack.length } : NONE);

/** 详情里的“全部子代理”：栈里有列表就退回去，否则把当前层换成列表 / "All subagents" from a detail view. */
export function allAgentsStep(stack: PanelStack): PanelStep {
  if (!stack.length) return { type: "push", stack: [{ kind: "agents" }] };
  return openStep(stack, { kind: "agents" });
}

/** 切换会话后，属于别的会话的详情不能留在面板里 / Drop detail views that belong to another session. */
export function sessionSwitchStep(stack: PanelStack, sessionId: string | undefined): PanelStep {
  const foreign = stack.findIndex(
    (view) => view.kind === "agent" && view.parentId !== undefined && view.parentId !== sessionId,
  );
  return foreign < 0 ? NONE : { type: "go", delta: foreign - stack.length };
}

/** 返回按钮的文字：看下一层是什么 / The back button names the level underneath. */
export function backLabel(stack: readonly PanelView[]): string | undefined {
  const top = panelTop(stack);
  if (!top) return undefined;
  const below = stack[stack.length - 2];
  if (below?.kind === "agents") return below.tab === "team" ? "返回团队" : "返回列表";
  if (below?.kind === "ledger") return "返回账本";
  if (below?.kind === "agent") return "返回上一个";
  return top.kind === "agent" ? "返回对话" : undefined;
}

export interface HistoryPort {
  readonly state: unknown;
  pushState(data: unknown, unused: string): void;
  replaceState(data: unknown, unused: string): void;
  go(delta: number): void;
}

export interface PanelNavOptions {
  history: HistoryPort;
  token: string;
  onChange: (stack: PanelStack, previous: PanelStack, how: "push" | "replace" | "pop") => void;
  setTimer?: (fn: () => void, ms: number) => unknown;
  clearTimer?: (handle: unknown) => void;
}

/** 回退发出后等 popstate 的最长时间；超时就放开按钮 / Upper bound on waiting for popstate after history.go. */
const PENDING_MS = 1500;

export function createPanelNav(options: PanelNavOptions) {
  const setTimer = options.setTimer ?? ((fn: () => void, ms: number) => setTimeout(fn, ms));
  const clearTimer = options.clearTimer ?? ((handle: unknown) => clearTimeout(handle as ReturnType<typeof setTimeout>));
  let stack: PanelStack = [];
  let pending: unknown;
  let waiting = false;

  const commit = (next: PanelStack, how: "push" | "replace" | "pop") => {
    const previous = stack;
    stack = next;
    options.onChange(next, previous, how);
  };
  const settle = () => {
    waiting = false;
    if (pending !== undefined) clearTimer(pending);
    pending = undefined;
  };

  const run = (step: PanelStep): boolean => {
    if (waiting || step.type === "none") return false;
    if (step.type === "push") {
      options.history.pushState(panelHistoryState(options.history.state, options.token, step.stack), "");
      commit(step.stack, "push");
      return true;
    }
    if (step.type === "replace") {
      options.history.replaceState(panelHistoryState(options.history.state, options.token, step.stack), "");
      commit(step.stack, "replace");
      return true;
    }
    // 当前历史条目已经不是面板的（被别处 replaceState 过），不能按层数回退，否则会退出应用。
    // The current entry no longer carries the panel (rewritten elsewhere): going back by depth could leave the app.
    if (!readPanelStack(options.history.state, options.token).length) {
      commit([], "pop");
      return true;
    }
    waiting = true;
    pending = setTimer(settle, PENDING_MS);
    options.history.go(step.delta);
    return true;
  };

  return {
    stack: () => stack,
    open: (view: PanelView) => run(openStep(stack, view)),
    selectTab: (tab: PanelTab) => run(selectTabStep(stack, tab)),
    back: () => run(backStep(stack)),
    close: () => run(closeStep(stack)),
    showAllAgents: () => run(allAgentsStep(stack)),
    followSession: (sessionId: string | undefined) => run(sessionSwitchStep(stack, sessionId)),
    popstate(state: unknown) {
      settle();
      commit(readPanelStack(state, options.token), "pop");
    },
    dispose: settle,
  };
}
