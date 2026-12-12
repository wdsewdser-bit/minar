import { For, Show, createSignal, onCleanup } from "solid-js";
import { Dialog, Icon } from "./ui.tsx";
import { formatMessageTime } from "./messageTime.ts";
import type { HarnessRpcClient } from "./rpcCore.ts";
import {
  historyHitText, historyQuery, readHistoryAnchor, readHistoryText, searchSessionHistory,
  type HistorySearchHit, type HistoryTextPage,
} from "./historySearchCore.ts";
import "./history-search.css";

const roleLabel = (hit: HistorySearchHit) => hit.role === "user" ? "你" : "助手";
const errorLabel = (err: unknown) => err instanceof Error ? err.message : String(err);

function HitSnippet(props: { hit: HistorySearchHit }) {
  const parts = () => historyHitText(props.hit);
  return <span class="history-snippet">{parts()[0]}<Show when={parts()[1]}><mark>{parts()[1]}</mark></Show>{parts()[2]}</span>;
}

export function HistorySearchDialog(props: {
  sessionId: string;
  client: Pick<HarnessRpcClient, "call">;
  onJump: (hit: HistorySearchHit) => boolean;
  onClose: () => void;
}) {
  const [input, setInput] = createSignal("");
  const [query, setQuery] = createSignal("");
  const [hits, setHits] = createSignal<HistorySearchHit[]>([]);
  const [cursor, setCursor] = createSignal<string | null>(null);
  const [skipped, setSkipped] = createSignal(0);
  const [busy, setBusy] = createSignal(false);
  const [err, setErr] = createSignal("");
  const [anchor, setAnchor] = createSignal<HistorySearchHit>();
  const [body, setBody] = createSignal<HistoryTextPage>();
  const [bodyBusy, setBodyBusy] = createSignal(false);
  const [bodyError, setBodyError] = createSignal("");
  let queryGeneration = 0, bodyGeneration = 0, composing = false;
  onCleanup(() => { queryGeneration++; bodyGeneration++; });

  const search = async (text: string, more?: string) => {
    if (more && busy()) return;
    const generation = ++queryGeneration;
    if (!more) { setQuery(text); setHits([]); setCursor(null); setSkipped(0); }
    setBusy(true);
    setErr("");
    try {
      const page = await searchSessionHistory(props.client, props.sessionId, text, more);
      if (generation !== queryGeneration) return;
      if (more && page.next_cursor === more) throw new Error("搜索游标没有前进，请重新搜索。");
      setHits(old => more ? [...old, ...page.hits] : page.hits);
      setCursor(page.next_cursor);
      setSkipped(old => old + page.skipped_messages);
    } catch (error) {
      if (generation === queryGeneration) setErr(errorLabel(error));
    } finally {
      if (generation === queryGeneration) setBusy(false);
    }
  };

  const read = async (hit: HistorySearchHit, nextOffset?: number) => {
    const generation = ++bodyGeneration;
    if (nextOffset === undefined) { setAnchor(hit); setBody(undefined); }
    setBodyBusy(true);
    setBodyError("");
    try {
      const page = nextOffset === undefined
        ? await readHistoryAnchor(props.client, props.sessionId, hit)
        : await readHistoryText(props.client, props.sessionId, hit, nextOffset);
      if (generation !== bodyGeneration) return;
      setBody(old => nextOffset === undefined ? page : { ...page, text: (old?.text ?? "") + page.text });
    } catch (error) {
      if (generation === bodyGeneration) setBodyError(errorLabel(error));
    } finally {
      if (generation === bodyGeneration) setBodyBusy(false);
    }
  };

  const viewHit = (hit: HistorySearchHit) => {
    if (hit.archived || !props.onJump(hit)) void read(hit);
  };
  const backToResults = () => {
    bodyGeneration++;
    setAnchor(undefined);
    setBody(undefined);
    setBodyError("");
    setBodyBusy(false);
    queueMicrotask(() => searchInput?.focus({ preventScroll: true }));
  };
  let searchInput: HTMLInputElement | undefined;

  return (
    <Dialog title={anchor() ? "历史消息 · 只读" : "搜索当前会话"} wide onClose={props.onClose}
      footer={<button type="button" class="btn-secondary" onClick={props.onClose}>关闭</button>}>
      <Show when={anchor()} fallback={
        <div class="history-search">
          <form class="history-search-form" onSubmit={e => {
            e.preventDefault();
            if (composing) return;
            const text = historyQuery(input());
            if (text && (!busy() || text !== query())) void search(text);
          }}>
            <input ref={searchInput} type="search" aria-label="搜索会话正文" placeholder="关键词，支持中文"
              value={input()} onInput={e => setInput(e.currentTarget.value)}
              onCompositionStart={() => { composing = true; }} onCompositionEnd={() => { composing = false; }} />
            <button type="submit" class="btn-primary" disabled={!historyQuery(input()) || (busy() && input().trim() === query())}>搜索</button>
          </form>
          <p class="muted">搜索本会话保留的对话正文。输入 2–128 个字符，区分大小写。</p>
          <Show when={busy()}><p role="status">正在搜索…</p></Show>
          <Show when={err()}><p class="warn-text" role="alert">{err()}</p></Show>
          <Show when={!busy() && !err() && query() && hits().length === 0 && !cursor()}><p role="status">没有找到匹配的消息。</p></Show>
          <Show when={skipped() > 0}><p class="muted">有 {skipped()} 条消息正文未能纳入搜索。</p></Show>
          <div class="history-search-results">
            <For each={hits()}>{hit =>
              <button class="btn-secondary history-hit" type="button" onClick={() => viewHit(hit)}>
                <span class="history-hit-meta">{roleLabel(hit)} · {formatMessageTime(hit.at_ms)}
                  <Show when={hit.archived}> · 曾折叠或回退</Show>
                </span>
                <HitSnippet hit={hit} />
              </button>
            }</For>
            <Show when={cursor()}>{more =>
              <button class="btn-secondary" type="button" disabled={busy()}
                onClick={() => void search(query(), more())}>
                {hits().length ? "查看更早的结果" : "本页无匹配，继续搜索"}
              </button>
            }</Show>
          </div>
        </div>
      }>{(hit) => <>
        <button type="button" class="btn-link history-back" onClick={backToResults}><Icon name="back" size={14} />返回搜索结果</button>
        <p class="muted">{roleLabel(hit())} · {formatMessageTime(hit().at_ms)} · #{hit().seq}
          <Show when={hit().archived}> · 曾折叠或回退，不会恢复到模型上下文</Show>
        </p>
        <HitSnippet hit={hit()} />
        <Show when={body()}>{page => <pre class="history-body">{page().text}</pre>}</Show>
        <Show when={bodyBusy()}><p role="status">正在读取历史消息…</p></Show>
        <Show when={bodyError()}><p class="warn-text" role="alert">{bodyError()}</p>
          <button class="btn-secondary" type="button" onClick={() => void read(hit(), body()?.next_offset ?? undefined)}>重试</button>
        </Show>
        <Show when={!bodyBusy() && !bodyError() && body()?.next_offset != null}>
          <button class="btn-secondary" type="button" onClick={() => void read(hit(), body()!.next_offset!)}>接着读正文</button>
        </Show>
      </>}</Show>
    </Dialog>
  );
}
