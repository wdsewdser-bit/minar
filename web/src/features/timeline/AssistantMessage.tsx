import { Show } from "solid-js";
import { Fold } from "../../components/Fold.tsx";
import { Icon } from "../../components/Icon.tsx";
import { Markdown } from "../../components/Markdown.tsx";
import { rich, t } from "../../i18n/translate.ts";
import { roleLabel } from "../../lib/labels.ts";
import type { TimelineMessage } from "../../types.ts";
import { modelMismatch } from "../providers/providerStatus.ts";
import type { MessageCommands } from "./commands.ts";
import { PinnedMark } from "./MessageActions.tsx";
import { MessageTime } from "./MessageTime.tsx";
import { squashInfo, squashLabel } from "./squash.ts";
import { Thinking, thinkingFoldId } from "./Thinking.tsx";

/** The body of an answer. With `footer` the parts of the turn carry the text, and this only says what they cannot. */
export function AssistantMessage(props: {
  msg: TimelineMessage;
  footer?: boolean;
  pinned: boolean;
  thinkingScroll: Map<string, number>;
  onLoadReasoning: MessageCommands["onLoadReasoning"];
}) {
  const m = () => props.msg;
  return (
    <>
      <Show
        when={!props.footer}
        fallback={
          <Show when={!m().reasoning}>
            <Thinking
              tokens={m().rawThinkingTokens}
              backend={m().backend}
              model={m().actualModel}
              status={m().thinkingStatus ?? "unknown"}
            />
          </Show>
        }
      >
        <div class="msg-meta">
          <span class="role" classList={{ "sr-only": (m().role ?? "assistant") === "assistant" }}>
            {roleLabel(m().role)}
          </span>
          <Show when={m().actualModel}>
            <span class="muted" title={t("Model that answered")}>
              {m().actualModel}
            </span>
          </Show>
          <MessageTime at={m().at_ms} />
          <Show when={props.pinned}>
            <PinnedMark />
          </Show>
        </div>
        <Thinking
          reasoning={m().reasoning}
          deferred={m().reasoningDeferred}
          onLoadFull={props.onLoadReasoning ? () => props.onLoadReasoning!(m()) : undefined}
          tokens={m().rawThinkingTokens}
          backend={m().backend}
          model={m().actualModel}
          status={m().thinkingStatus}
          foldId={thinkingFoldId(m().message_id)}
          scrollPositions={props.thinkingScroll}
        />
      </Show>
      <Show when={modelMismatch(m().selectedModel, m().actualModel)}>
        <div class="inline-alert" role="alert">
          <Icon name="alert" size={15} />
          <div>
            {rich("Another model than the chosen one answered: {chosen} → {actual}", {
              chosen: m().selectedModel,
              actual: m().actualModel,
            })}
          </div>
        </div>
      </Show>
      <Show when={!props.footer}>
        <Show
          when={squashInfo(m())}
          fallback={
            <div class="msg-body">
              <Markdown text={m().text} />
            </div>
          }
        >
          {(info) => (
            <Fold
              class="fold act squash-summary"
              id={`msg:${m().message_id}`}
              summary={
                <>
                  <span class="act-dot is-done" aria-hidden="true" />
                  <span class="chev" aria-hidden="true" />
                  <span class="k">{squashLabel(info())}</span>
                </>
              }
            >
              <pre class="fold-body">{m().text}</pre>
            </Fold>
          )}
        </Show>
      </Show>
    </>
  );
}
