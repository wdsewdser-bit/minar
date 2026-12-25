import { Markdown } from "../../components/Markdown.tsx";
import { t } from "../../i18n/translate.ts";
import { roleLabel } from "../../lib/labels.ts";
import type { LiveBlock } from "../../types.ts";
import { Thinking, thinkingFoldId } from "./Thinking.tsx";

/** A message that streams in and has no durable part yet. */
export function LiveMessage(props: { id: string; block: LiveBlock; thinkingScroll: Map<string, number> }) {
  return (
    <article
      data-message-id={props.id}
      class={`msg msg-${props.block.role === "user" ? "user" : "assistant"} live`}
      title={t("Streamed block, rev {rev}", { rev: props.block.rev })}
    >
      <span class="sr-only">{t("{role}:", { role: roleLabel(props.block.role) })}</span>
      <Thinking
        reasoning={props.block.reasoning}
        live
        tokens={props.block.thinking_tokens}
        foldId={thinkingFoldId(props.id)}
        scrollPositions={props.thinkingScroll}
      />
      <div class="msg-body">
        <Markdown text={props.block.text} streaming />
      </div>
    </article>
  );
}
