import { createMemo, For, Show } from "solid-js";
import { t } from "../../i18n/translate.ts";
import { isFoldOpen, setFoldOpen } from "../../lib/foldState.ts";
import { previewCount, segmentText, type TextBlock } from "./ledgerView.ts";

function Block(props: { block: TextBlock }) {
  return (
    <Show
      when={props.block.kind === "decision"}
      fallback={
        <p>
          <Show when={props.block.label}>
            <b class="lg-label">{props.block.label}</b>
          </Show>
          {props.block.text}
        </p>
      }
    >
      <p class="lg-decision">
        <b>{t("Decision")}</b>
        {props.block.text}
      </p>
    </Show>
  );
}

/** Segmented long text, clipped after about `limit` characters. */
export function LongText(props: { text: string; foldId: string; limit?: number }) {
  const blocks = createMemo(() => segmentText(props.text));
  const preview = () => previewCount(blocks(), props.limit ?? 220);
  const clipped = () => preview() < blocks().length;
  const expanded = () => isFoldOpen(props.foldId);
  return (
    <div class="lg-text">
      <For each={expanded() || !clipped() ? blocks() : blocks().slice(0, preview())}>
        {(block) => <Block block={block} />}
      </For>
      <Show when={clipped()}>
        <button
          type="button"
          class="lg-more"
          aria-expanded={expanded()}
          onClick={() => setFoldOpen(props.foldId, !expanded())}
        >
          {expanded() ? t("Hide") : t("Show all ({n} characters)", { n: props.text.length })}
        </button>
      </Show>
    </div>
  );
}
