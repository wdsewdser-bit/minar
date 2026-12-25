import { createEffect, createMemo, createSignal, Index, Show, untrack } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import type { ThinkingStatus } from "../../types.ts";
import { thinkingBlocks, thinkingPreview } from "./thinkingText.ts";

interface ThinkingTextProps {
  reasoning?: string;
  deferred?: boolean;
  onLoadFull?: () => Promise<{ ok: boolean }>;
  foldId?: string;
  scrollPositions?: Map<string, number>;
  layoutOrder?: readonly string[];
}

/** One line that opens to the whole text. While the text streams in, the line shows the newest part. */
export function Thinking(
  props: ThinkingTextProps & {
    tokens?: number;
    backend?: string;
    model?: string;
    live?: boolean;
    status?: ThinkingStatus;
  },
) {
  const claude = () => props.backend === "claude-bridge" || /^(claude-|haiku$|sonnet$|opus$)/.test(props.model ?? "");
  // Without a text the line says only what the server knows: nothing when it is unknown.
  const settled = () => {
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
  /** The model thinks and none of its text has come: the growing count shows that it works. */
  const counting = () => !!props.live && !props.reasoning && (props.tokens ?? 0) > 0;
  return (
    <Show when={props.reasoning || props.deferred || counting()} fallback={props.live ? null : settled()}>
      <Fold
        class={`fold act thinking-fold${props.live ? " is-running" : ""}`}
        id={props.foldId}
        summary={
          <>
            <span class={`act-dot ${props.live ? "is-running" : "is-done"}`} aria-hidden="true" />
            <span class="k">思考</span>
            <span class="s">
              {props.live ? "进行中 · " : ""}
              {counting()
                ? `约 ${props.tokens!.toLocaleString("en-US")} tokens`
                : thinkingPreview(props.reasoning ?? "", props.live)}
            </span>
            <Show when={!counting() && (props.tokens ?? 0) > 0}>
              <span class="t">{props.tokens} tok</span>
            </Show>
            <span class="chev" aria-hidden="true" />
          </>
        }
      >
        <ThinkingText {...props} />
      </Fold>
    </Show>
  );
}

function ThinkingText(props: ThinkingTextProps) {
  const key = () => props.foldId ?? "";
  const blocks = createMemo(() => thinkingBlocks(props.reasoning ?? ""));
  const [loadFailed, setLoadFailed] = createSignal(false);
  const loadFull = async () => {
    setLoadFailed(false);
    const { ok } = await props.onLoadFull!();
    setLoadFailed(!ok);
  };
  // A memo changes only when the need for the text appears, so an update of the props does not ask again.
  const needsFull = createMemo(() => !!props.deferred && !!props.onLoadFull);
  createEffect(() => {
    if (needsFull()) void untrack(loadFull);
  });
  let pendingTop: number | undefined;
  let restoredTop = 0;
  const restoreScroll = (pre: HTMLPreElement) => {
    const positions = props.scrollPositions;
    if (!positions) return;
    pendingTop = positions.get(key());
    let layoutOrder = props.layoutOrder;
    createEffect(() => {
      const order = props.layoutOrder;
      // Moving a keyed node during reconciliation can still zero its DOM scrollTop.
      if (order !== layoutOrder && pendingTop === undefined) {
        const savedTop = positions.get(key());
        if (savedTop !== undefined && pre.scrollTop === 0) pendingTop = savedTop;
      }
      layoutOrder = order;
      if (pendingTop === undefined || !props.reasoning) return;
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
  return (
    <pre class="fold-body thinking-body" ref={restoreScroll} onScroll={(e) => saveScroll(e.currentTarget)}>
      {/* By position, so a growing text keeps the nodes it already has. */}
      <Index each={blocks()}>
        {(block) => (
          <Show when={block().kind === "heading"} fallback={<span class="thinking-p">{block().text}</span>}>
            <strong class="thinking-h">{block().text}</strong>
          </Show>
        )}
      </Index>
      <Show when={!props.reasoning && !props.deferred}>
        <span class="thinking-note">这一段思考的文字还没有返回。</span>
      </Show>
      <Show when={props.deferred}>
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
  );
}

export const thinkingFoldId = (messageId: string) => `think:${messageId}`;
