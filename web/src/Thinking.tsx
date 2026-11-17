import { Show } from "solid-js";
import { isFoldOpen, setFoldOpen } from "./uiCore.ts";

/** 首个非空行作为折叠摘要 / First non-empty line as the collapsed preview. */
function preview(text: string, live?: boolean): string {
  const lines = text.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
  const line = (live ? lines.at(-1) : lines[0]) ?? "";
  return line.length > 80 ? line.slice(0, 80) + "…" : line;
}

/**
 * 思考默认折叠成一行；流式时摘要显示最新一行 / Thinking collapses to one line by default;
 * while streaming the summary shows the latest line. 未返回正文时只报 token 数或原因，不编造内容。
 */
export function Thinking(props: { reasoning?: string; tokens?: number; backend?: string; model?: string; live?: boolean; foldId?: string }) {
  const claude = () => props.backend === "claude-bridge" || /^(claude-|haiku$|sonnet$|opus$)/.test(props.model ?? "");
  const key = () => props.foldId ?? "";
  return (
    <Show
      when={props.reasoning}
      fallback={
        <Show when={(props.tokens ?? 0) > 0} fallback={<Show when={claude()}><p class="fold-line muted">此回合供应商未返回思考正文</p></Show>}>
          <p class="fold-line muted">已思考 {props.tokens} tokens</p>
        </Show>
      }
    >
      <details class="fold thinking-fold" open={key() ? isFoldOpen(key()) : false} onToggle={(e) => { if (key()) setFoldOpen(key(), e.currentTarget.open); }}>
        <summary>
          <span class="chev" aria-hidden="true" />
          <span class="k">思考过程</span>
          <span class="s">{props.live ? "进行中 · " : ""}{preview(props.reasoning ?? "", props.live)}</span>
          <Show when={(props.tokens ?? 0) > 0}><span class="t">{props.tokens} tok</span></Show>
        </summary>
        <pre class="fold-body">{props.reasoning}</pre>
      </details>
    </Show>
  );
}
