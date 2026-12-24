import { Show } from "solid-js";
import { Icon } from "../../components/Icon.tsx";
import type { MessageReader } from "./createMessageReader.ts";
import { HitSnippet, HitSource } from "./HistoryHit.tsx";
import type { ScopedHit } from "./searchQuery.ts";

/** One old message for reading only: it is in another session, or no longer in this conversation. */
export function HistoryMessage(props: { hit: ScopedHit; reader: MessageReader; withSession: boolean }) {
  return (
    <>
      <button type="button" class="btn-link history-back" onClick={() => props.reader.close()}>
        <Icon name="back" size={14} />
        返回搜索结果
      </button>
      <p class="muted">
        <HitSource hit={props.hit} withSession={props.withSession} /> · #{props.hit.seq}
        <Show when={props.hit.archived}> · 曾折叠或回退，不会恢复到模型上下文</Show>
      </p>
      <HitSnippet hit={props.hit} />
      <Show when={props.reader.body()}>{(page) => <pre class="history-body">{page().text}</pre>}</Show>
      <Show when={props.reader.busy()}>
        <p role="status">正在读取历史消息…</p>
      </Show>
      <Show when={props.reader.error()}>
        <p class="warn-text" role="alert">
          {props.reader.error()}
        </p>
        <button class="btn-secondary" type="button" onClick={() => void props.reader.readOn()}>
          重试
        </button>
      </Show>
      <Show when={!props.reader.busy() && !props.reader.error() && props.reader.body()?.next_offset != null}>
        <button class="btn-secondary" type="button" onClick={() => void props.reader.readOn()}>
          接着读正文
        </button>
      </Show>
    </>
  );
}
