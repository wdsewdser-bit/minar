import { createEffect, createMemo, createSignal, Index, Show, untrack } from "solid-js";
import { isServer } from "solid-js/web";
import { thinkingBlocks, thinkingPreview } from "./thinkingCore.ts";
import type { ThinkingStatus } from "./types.ts";
import { isFoldOpen, setFoldOpen } from "./uiCore.ts";

/**
 * 思考默认折叠成一行；流式时摘要显示最新一行 / Thinking collapses to one line by default;
 * while streaming the summary shows the latest line. 未返回正文时只报 token 数或原因，不编造内容。
 */
export function Thinking(props: {
  reasoning?: string;
  deferred?: boolean;
  onLoadFull?: () => Promise<{ ok: boolean }>;
  tokens?: number;
  backend?: string;
  model?: string;
  live?: boolean;
  foldId?: string;
  scrollPositions?: Map<string, number>;
  layoutOrder?: readonly string[];
  status?: ThinkingStatus;
}) {
  const claude = () => props.backend === "claude-bridge" || /^(claude-|haiku$|sonnet$|opus$)/.test(props.model ?? "");
  const key = () => props.foldId ?? "";
  const open = createMemo(() => isFoldOpen(key()));
  // 折叠时不写入正文 / A collapsed fold holds no body text.
  const [toggled, setToggled] = createSignal(false);
  // 静态渲染没有展开事件，保留正文 / Static renders get no toggle events, so keep the body.
  const shown = () => isServer || toggled() || open();
  // 只在展开时切块 / Split into blocks only while the body is shown.
  const blocks = createMemo(() => (shown() ? thinkingBlocks(props.reasoning ?? "") : []));
  const [loadFailed, setLoadFailed] = createSignal(false);
  const loadFull = async () => {
    setLoadFailed(false);
    const { ok } = await props.onLoadFull!();
    setLoadFailed(!ok);
  };
  // A memo changes only when the need for the text appears, so an update of the props does not ask again.
  const needsFull = createMemo(() => !isServer && shown() && !!props.deferred && !!props.onLoadFull);
  createEffect(() => {
    if (needsFull()) void untrack(loadFull);
  });
  let pendingTop: number | undefined;
  let restoredTop = 0;
  const restoreScroll = (pre: HTMLPreElement) => {
    const positions = props.scrollPositions;
    if (!positions) return;
    pendingTop = positions.get(key());
    restoredTop = 0;
    let layoutOrder = props.layoutOrder;
    createEffect(() => {
      const order = props.layoutOrder;
      // Moving a keyed node during reconciliation can still zero its DOM scrollTop.
      if (order !== layoutOrder && pendingTop === undefined) {
        const savedTop = positions.get(key());
        if (savedTop !== undefined && open() && pre.scrollTop === 0) pendingTop = savedTop;
      }
      layoutOrder = order;
      if (pendingTop === undefined || !open() || !props.reasoning) return;
      pre.scrollTop = pendingTop;
      restoredTop = pre.scrollTop;
      // A short first durable part clamps scrollTop. Retry as the text grows.
      if (Math.abs(restoredTop - pendingTop) < 1) pendingTop = undefined;
    });
  };
  const saveScroll = (pre: HTMLPreElement) => {
    const positions = props.scrollPositions;
    const id = key();
    if (!positions || !id || !pre.isConnected || !(pre.parentElement as HTMLDetailsElement | null)?.open) return;
    if (pendingTop !== undefined && pre.scrollTop === restoredTop) return;
    pendingTop = undefined;
    if (pre.scrollTop > 0) positions.set(id, pre.scrollTop);
    else positions.delete(id);
  };
  // 有 thinking_status 时按服务端结论显示：未思考不画空面板，未知不断言 / Follow the server status when present.
  const fallback = () => {
    if (props.status === "not_thought" || props.status === "unknown") return null;
    if (props.status === "text_unavailable")
      return (
        <p class="fold-line muted">
          {(props.tokens ?? 0) > 0 ? `已思考 ${props.tokens} tokens，` : ""}供应商没有返回思考文本
        </p>
      );
    if ((props.tokens ?? 0) > 0) return <p class="fold-line muted">已思考 {props.tokens} tokens</p>;
    return props.status === undefined && claude() ? <p class="fold-line muted">此回合供应商未返回思考正文</p> : null;
  };
  return (
    <Show when={props.reasoning || props.deferred} fallback={fallback()}>
      <details
        class={`fold act thinking-fold${props.live ? " is-running" : ""}`}
        open={open()}
        onToggle={(e) => {
          const isOpen = e.currentTarget.open;
          setToggled(isOpen);
          if (key()) setFoldOpen(key(), isOpen);
        }}
      >
        <summary>
          <span class={`act-dot ${props.live ? "is-running" : "is-done"}`} aria-hidden="true" />
          <span class="k">思考</span>
          <span class="s">
            {props.live ? "进行中 · " : ""}
            {thinkingPreview(props.reasoning ?? "", props.live)}
          </span>
          <Show when={(props.tokens ?? 0) > 0}>
            <span class="t">{props.tokens} tok</span>
          </Show>
          <span class="chev" aria-hidden="true" />
        </summary>
        {/* 滚动容器仍是 details 的直接子 <pre>，标题按块渲染在里面 / The scroller stays the details' direct <pre>; headings render inside it. */}
        <pre class="fold-body thinking-body" ref={restoreScroll} onScroll={(e) => saveScroll(e.currentTarget)}>
          {/* 按位置原地更新，流式时不重建已有节点 / Update in place by index so streaming keeps existing nodes. */}
          <Index each={blocks()}>
            {(block) => (
              <Show when={block().kind === "heading"} fallback={<span class="thinking-p">{block().text}</span>}>
                <strong class="thinking-h">{block().text}</strong>
              </Show>
            )}
          </Index>
          <Show when={shown() && props.deferred}>
            <span class="thinking-note">
              <Show
                when={loadFailed()}
                fallback={props.onLoadFull ? "（仅显示开头，正在加载完整思考…）" : "（仅显示开头，完整思考过长已截断）"}
              >
                （仅显示开头，完整思考加载失败）
                <button type="button" class="btn-link" onClick={() => void loadFull()}>
                  重试
                </button>
              </Show>
            </span>
          </Show>
        </pre>
      </details>
    </Show>
  );
}
