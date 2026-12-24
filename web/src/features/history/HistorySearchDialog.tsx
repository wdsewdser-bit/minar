import { createSignal, For, onCleanup, onMount, Show } from "solid-js";
import { Dialog } from "../../components/Dialog.tsx";
import { Icon } from "../../components/Icon.tsx";
import { errorText } from "../../lib/errors.ts";
import { formatTime } from "../../lib/format/time.ts";
import type { HarnessRpcClient } from "../../rpc/client.ts";
import type { TextChunk } from "../../rpc/methods.ts";
import type { HistorySearchHit } from "../../rpc/wire.ts";
import {
  type HistoryTarget,
  historyHitText,
  historyQuery,
  readHistoryAnchor,
  readHistoryText,
  type ScopedHit,
  searchHistoryBatch,
} from "./searchQuery.ts";
import "./history-search.css";

const roleLabel = (hit: HistorySearchHit) => (hit.role === "user" ? "你" : "助手");

function HitSnippet(props: { hit: HistorySearchHit }) {
  const parts = () => historyHitText(props.hit);
  return (
    <span class="history-snippet">
      {parts()[0]}
      <Show when={parts()[1]}>
        <mark>{parts()[1]}</mark>
      </Show>
      {parts()[2]}
    </span>
  );
}

export function HistorySearchDialog(props: {
  sessionId: string;
  sessions?: HistoryTarget[];
  client: Pick<HarnessRpcClient, "call">;
  onJump: (hit: HistorySearchHit) => boolean;
  onClose: () => void;
}) {
  const [input, setInput] = createSignal("");
  const [query, setQuery] = createSignal("");
  const [hits, setHits] = createSignal<ScopedHit[]>([]);
  const [cross, setCross] = createSignal(false);
  const [remaining, setRemaining] = createSignal<HistoryTarget[]>([]);
  const [failed, setFailed] = createSignal<HistoryTarget[]>([]);
  const [skipped, setSkipped] = createSignal(0);
  const [busy, setBusy] = createSignal(false);
  const [err, setErr] = createSignal("");
  const [anchor, setAnchor] = createSignal<ScopedHit>();
  const [body, setBody] = createSignal<TextChunk>();
  const [bodyBusy, setBodyBusy] = createSignal(false);
  const [bodyError, setBodyError] = createSignal("");
  let queryGeneration = 0,
    bodyGeneration = 0,
    composing = false;
  onCleanup(() => {
    queryGeneration++;
    bodyGeneration++;
  });

  const resetSearch = () => {
    queryGeneration++;
    setBusy(false);
    setQuery("");
    setHits([]);
    setRemaining([]);
    setFailed([]);
    setSkipped(0);
    setErr("");
  };
  const search = async (text: string, more?: HistoryTarget[]) => {
    if (more && busy()) return;
    if (!more) {
      resetSearch();
      setQuery(text);
    }
    const generation = ++queryGeneration;
    const sessions = props.sessions ?? [];
    const here = sessions.find((s) => s.session_id === props.sessionId) ?? {
      session_id: props.sessionId,
      title: "当前会话",
    };
    const targets = more ?? (cross() ? [here, ...sessions.filter((s) => s.session_id !== here.session_id)] : [here]);
    setBusy(true);
    setErr("");
    try {
      const page = await searchHistoryBatch(props.client, text, targets, () => generation === queryGeneration);
      if (!page || generation !== queryGeneration) return;
      setHits((old) => [...old, ...page.hits]);
      setRemaining(page.remaining);
      setFailed((old) => [...old, ...page.failed]);
      setSkipped((old) => old + page.skipped);
    } catch (error) {
      if (generation === queryGeneration) setErr(errorText(error));
    } finally {
      if (generation === queryGeneration) setBusy(false);
    }
  };

  const read = async (hit: ScopedHit, nextOffset?: number) => {
    const generation = ++bodyGeneration;
    if (nextOffset === undefined) {
      setAnchor(hit);
      setBody(undefined);
    }
    setBodyBusy(true);
    setBodyError("");
    try {
      const page =
        nextOffset === undefined
          ? await readHistoryAnchor(props.client, hit.target.session_id, hit)
          : await readHistoryText(props.client, hit.target.session_id, hit, nextOffset);
      if (generation !== bodyGeneration) return;
      setBody((old) => (nextOffset === undefined ? page : { ...page, text: (old?.text ?? "") + page.text }));
    } catch (error) {
      if (generation === bodyGeneration) setBodyError(errorText(error));
    } finally {
      if (generation === bodyGeneration) setBodyBusy(false);
    }
  };

  const viewHit = (hit: ScopedHit) => {
    if (hit.target.session_id !== props.sessionId || hit.archived || !props.onJump(hit)) void read(hit);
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
  onMount(() => queueMicrotask(() => searchInput?.focus({ preventScroll: true })));

  return (
    <Dialog
      title={anchor() ? "历史消息 · 只读" : cross() ? "跨会话搜索" : "搜索当前会话"}
      wide
      onClose={props.onClose}
      footer={
        <button type="button" class="btn-secondary" onClick={props.onClose}>
          关闭
        </button>
      }
    >
      <Show
        when={anchor()}
        fallback={
          <div class="history-search">
            <form
              class="history-search-form"
              onSubmit={(e) => {
                e.preventDefault();
                if (composing) return;
                const text = historyQuery(input());
                if (text && (!busy() || text !== query())) void search(text);
              }}
            >
              <input
                ref={searchInput}
                type="search"
                aria-label="搜索会话正文"
                placeholder="关键词，支持中文"
                value={input()}
                onInput={(e) => {
                  setInput(e.currentTarget.value);
                  if (query() && input().trim() !== query()) resetSearch();
                }}
                onCompositionStart={() => {
                  composing = true;
                }}
                onCompositionEnd={() => {
                  composing = false;
                }}
              />
              <button
                type="submit"
                class="btn-primary"
                disabled={!historyQuery(input()) || (busy() && input().trim() === query())}
              >
                搜索
              </button>
            </form>
            <Show when={(props.sessions?.length ?? 0) > 1}>
              <label>
                <input
                  type="checkbox"
                  checked={cross()}
                  onChange={(e) => {
                    setCross(e.currentTarget.checked);
                    resetSearch();
                    searchInput?.focus();
                  }}
                />{" "}
                跨会话（已加载目录中的 {props.sessions?.length} 个会话，含归档）
              </label>
            </Show>
            <p class="muted">
              输入 2–128 个字符，区分大小写。
              {cross() ? "按目录分批查找，其他会话的结果只读。" : "仅搜索本会话保留的对话正文。"}
            </p>
            <Show when={busy()}>
              <p role="status">正在搜索…</p>
            </Show>
            <Show when={err()}>
              <p class="warn-text" role="alert">
                {err()}
              </p>
            </Show>
            <Show when={!busy() && !err() && query() && hits().length === 0 && !remaining().length && !failed().length}>
              <p role="status">没有找到匹配的消息。</p>
            </Show>
            <Show when={failed().length}>
              <p class="warn-text" role="status">
                {failed().length} 个会话搜索失败，结果不完整，请重新搜索。
              </p>
            </Show>
            <Show when={skipped() > 0}>
              <p class="muted">有 {skipped()} 条消息正文未能纳入搜索。</p>
            </Show>
            <div class="history-search-results">
              <For each={hits()}>
                {(hit) => (
                  <button class="btn-secondary history-hit" type="button" onClick={() => viewHit(hit)}>
                    <span class="history-hit-meta">
                      {cross() && (hit.target.title || "未命名会话") + " · "}
                      {roleLabel(hit)} · {formatTime(hit.at_ms)}
                      <Show when={hit.archived}> · 曾折叠或回退</Show>
                    </span>
                    <HitSnippet hit={hit} />
                  </button>
                )}
              </For>
              <Show when={remaining().length}>
                <button
                  class="btn-secondary"
                  type="button"
                  disabled={busy()}
                  onClick={() => void search(query(), remaining())}
                >
                  {cross()
                    ? `继续查找（还有 ${remaining().length} 个会话未查完）`
                    : hits().length
                      ? "查看更早的结果"
                      : "本批无匹配，继续搜索"}
                </button>
              </Show>
            </div>
          </div>
        }
      >
        {(hit) => (
          <>
            <button type="button" class="btn-link history-back" onClick={backToResults}>
              <Icon name="back" size={14} />
              返回搜索结果
            </button>
            <p class="muted">
              {cross() && (hit().target.title || "未命名会话") + " · "}
              {roleLabel(hit())} · {formatTime(hit().at_ms)} · #{hit().seq}
              <Show when={hit().archived}> · 曾折叠或回退，不会恢复到模型上下文</Show>
            </p>
            <HitSnippet hit={hit()} />
            <Show when={body()}>{(page) => <pre class="history-body">{page().text}</pre>}</Show>
            <Show when={bodyBusy()}>
              <p role="status">正在读取历史消息…</p>
            </Show>
            <Show when={bodyError()}>
              <p class="warn-text" role="alert">
                {bodyError()}
              </p>
              <button
                class="btn-secondary"
                type="button"
                onClick={() => void read(hit(), body()?.next_offset ?? undefined)}
              >
                重试
              </button>
            </Show>
            <Show when={!bodyBusy() && !bodyError() && body()?.next_offset != null}>
              <button class="btn-secondary" type="button" onClick={() => void read(hit(), body()!.next_offset!)}>
                接着读正文
              </button>
            </Show>
          </>
        )}
      </Show>
    </Dialog>
  );
}
